//! Node-side mDNS responder and advertisement loop.

use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use limina_discovery::mdns::{
    self, MAX_PACKET_BYTES, MAX_RECV_BYTES, MDNS_ADDR_V4, MdnsError, ResponseLimiter, ResponseQueue,
};
use limina_discovery::{Announcement, InterfaceFilter};

const CHECK_INTERVAL: Duration = Duration::from_secs(1);
const PERIODIC_ADVERTISEMENT_TICKS: u64 = 10;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct QueryResponse {
    pub(crate) packet: Vec<u8>,
    pub(crate) target: SocketAddr,
    pub(crate) legacy: bool,
}

#[derive(Debug, Default)]
struct AddressCache {
    announcement: Option<Announcement>,
    addresses: Vec<IpAddr>,
}

impl AddressCache {
    fn refresh(&mut self, current: &Announcement, resolve: &mut impl FnMut() -> Vec<IpAddr>) {
        self.addresses = resolve();
        self.announcement = Some(current.clone());
    }

    fn ensure(&mut self, current: &Announcement, resolve: &mut impl FnMut() -> Vec<IpAddr>) {
        if self.announcement.as_ref() != Some(current) {
            self.refresh(current, resolve);
        }
    }
}

pub(crate) async fn start_responders(shared: Arc<Mutex<Announcement>>, shutdown: Arc<AtomicBool>) {
    spawn(
        shared.clone(),
        InterfaceFilter::from_env(),
        shutdown.clone(),
    );
    match limina_discovery::bind(limina_discovery::DISCOVERY_PORT).await {
        Ok(socket) => {
            let shutdown = shutdown.clone();
            tokio::spawn(async move {
                if let Err(err) = mdns::serve_broadcast_dynamic(socket, shared, shutdown).await {
                    tracing::warn!(
                        target: "limina_node::runtime",
                        %err,
                        "discovery responder failed"
                    );
                }
            });
        }
        Err(err) => {
            tracing::warn!(
                target: "limina_node::runtime",
                %err,
                "discovery port unavailable"
            )
        }
    }
}

pub(crate) fn spawn(
    shared: Arc<Mutex<Announcement>>,
    filter: InterfaceFilter,
    shutdown: Arc<AtomicBool>,
) {
    tokio::spawn(async move {
        serve(shared, filter, shutdown).await;
    });
}

async fn serve(
    shared: Arc<Mutex<Announcement>>,
    filter: InterfaceFilter,
    shutdown: Arc<AtomicBool>,
) {
    let sockets = match mdns::bind_v4(&filter).await {
        Ok(sockets) => sockets,
        Err(err) => {
            tracing::warn!(
                target: "limina_node::runtime",
                %err,
                "mDNS discovery disabled: no matching interface or bind failed"
            );
            return;
        }
    };
    let started = tokio::time::Instant::now();
    let mut queue = ResponseQueue::new();
    let mut buffer = vec![0u8; MAX_RECV_BYTES];
    let mut processor = QueryProcessor::new(
        shared.clone(),
        || mdns::local_addresses(&filter),
        mdns::build_advertisement,
    );
    let mut check = tokio::time::interval(CHECK_INTERVAL);
    check.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut last_announced: Option<Announcement> = None;
    let mut ticks_since_announce = 0u64;
    loop {
        if shutdown.load(Ordering::Acquire) {
            break;
        }
        let next_due = queue.next_due();
        tokio::select! {
            received = sockets.recv_from(&mut buffer) => {
                let (len, source, interface) = match received {
                    Ok(received) => received,
                    Err(err) if is_transient_recv_error(&err) => continue,
                    Err(_) => break,
                };
                if len > MAX_PACKET_BYTES {
                    continue;
                }
                let packet = buffer.get(..len).unwrap_or(&[]);
                let Some(response) = processor.handle(packet, source, started.elapsed()) else {
                    continue;
                };
                let due = tokio::time::Instant::now() + mdns::response_jitter();
                let _ = queue.push(response.packet, response.target, interface, due);
            }
            _ = check.tick() => {
                ticks_since_announce = ticks_since_announce.saturating_add(1);
                let Some(current) = snapshot(&shared) else {
                    continue;
                };
                processor.refresh(&current);
                if !should_announce(last_announced.as_ref(), &current, ticks_since_announce) {
                    continue;
                }
                let Some(packet) = processor.build_packet(&current) else {
                    continue;
                };
                let _ = sockets.send_multicast(&packet).await;
                last_announced = Some(current);
                ticks_since_announce = 0;
            }
            _ = mdns::wait_until_due(next_due) => {
                let now = tokio::time::Instant::now();
                while let Some(pending) = queue.pop_due(now) {
                    let _ = sockets
                        .send_to(pending.interface, &pending.packet, pending.target)
                        .await;
                }
            }
        }
    }
}

pub(crate) fn snapshot(shared: &Arc<Mutex<Announcement>>) -> Option<Announcement> {
    shared.lock().ok().map(|announcement| announcement.clone())
}

struct QueryProcessor<R, B> {
    limiter: ResponseLimiter,
    cache: AddressCache,
    shared: Arc<Mutex<Announcement>>,
    resolve: R,
    build: B,
}

impl<R, B> QueryProcessor<R, B>
where
    R: FnMut() -> Vec<IpAddr>,
    B: FnMut(&Announcement, &[IpAddr]) -> Result<Vec<u8>, MdnsError>,
{
    fn new(shared: Arc<Mutex<Announcement>>, resolve: R, build: B) -> Self {
        Self {
            limiter: ResponseLimiter::new(),
            cache: AddressCache::default(),
            shared,
            resolve,
            build,
        }
    }

    fn handle(
        &mut self,
        packet: &[u8],
        source: SocketAddr,
        started: Duration,
    ) -> Option<QueryResponse> {
        if packet.len() > MAX_PACKET_BYTES {
            return None;
        }
        let message = mdns::decode_message(packet).ok()?;
        if !mdns::is_query_message(&message) || !mdns::query_may_match_service(&message) {
            return None;
        }
        let legacy = mdns::query_requests_unicast(&message, source);
        if !self.limiter.allow(started, source.ip(), legacy) {
            return None;
        }
        let current = snapshot(&self.shared)?;
        if !mdns::query_matches_service(&message, &current) {
            return None;
        }
        self.cache.ensure(&current, &mut self.resolve);
        let payload = (self.build)(&current, &self.cache.addresses).ok()?;
        let target = if legacy { source } else { MDNS_ADDR_V4 };
        Some(QueryResponse {
            packet: payload,
            target,
            legacy,
        })
    }

    fn refresh(&mut self, current: &Announcement) {
        self.cache.refresh(current, &mut self.resolve);
    }

    fn build_packet(&mut self, current: &Announcement) -> Option<Vec<u8>> {
        (self.build)(current, &self.cache.addresses).ok()
    }
}

#[cfg(test)]
pub(crate) fn response_for_query(
    packet: &[u8],
    source: SocketAddr,
    announcement: &Announcement,
    addresses: &[IpAddr],
) -> Option<QueryResponse> {
    if packet.len() > MAX_PACKET_BYTES {
        return None;
    }
    let message = mdns::decode_message(packet).ok()?;
    if !mdns::is_query_message(&message)
        || !mdns::query_may_match_service(&message)
        || !mdns::query_matches_service(&message, announcement)
    {
        return None;
    }
    let payload = mdns::build_advertisement(announcement, addresses).ok()?;
    let legacy = mdns::query_requests_unicast(&message, source);
    let target = if legacy { source } else { MDNS_ADDR_V4 };
    Some(QueryResponse {
        packet: payload,
        target,
        legacy,
    })
}

pub(crate) fn should_announce(
    last: Option<&Announcement>,
    current: &Announcement,
    ticks_since_announce: u64,
) -> bool {
    last != Some(current) || ticks_since_announce >= PERIODIC_ADVERTISEMENT_TICKS
}

fn is_transient_recv_error(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::Interrupted
    )
}

#[cfg(test)]
mod tests {
    #![expect(
        clippy::indexing_slicing,
        reason = "unit tests inspect fixed fixture positions"
    )]

    use super::*;
    use limina_discovery::mdns::{DnsMessage, RecordData};
    use limina_proto::PeerId;
    use std::cell::Cell;
    use std::net::Ipv4Addr;
    use std::rc::Rc;

    const PEER: PeerId = PeerId([0xab; 16]);
    const NETWORK_ID: &str = "0123456789abcdef0123456789abcdef";
    const SESSION_ID: &str = "0123456789abcdef0123456789abcdef";

    fn shared_announcement() -> Arc<Mutex<Announcement>> {
        Arc::new(Mutex::new(
            Announcement::node(PEER, "Desk", 29381)
                .with_pair_port(29382)
                .with_network(Some(NETWORK_ID), Some("home")),
        ))
    }

    fn test_addresses() -> Vec<IpAddr> {
        vec![IpAddr::V4(Ipv4Addr::new(192, 0, 2, 10))]
    }

    fn txt_entries(packet: &[u8]) -> Vec<String> {
        let message = mdns::decode_message(packet).expect("response decodes");
        message
            .answers
            .iter()
            .find_map(|record| match &record.data {
                RecordData::Txt(entries) => Some(entries.clone()),
                RecordData::A(_)
                | RecordData::Aaaa(_)
                | RecordData::Ptr(_)
                | RecordData::Srv { .. }
                | RecordData::Other { .. } => None,
            })
            .expect("TXT record")
    }

    #[test]
    fn query_response_uses_latest_snapshot_and_unicast_rules() {
        let shared = shared_announcement();
        let query = mdns::build_query().expect("query");
        let source = SocketAddr::from(([192, 0, 2, 10], mdns::MDNS_PORT));
        let current = snapshot(&shared).expect("snapshot");
        let response = response_for_query(&query, source, &current, &test_addresses())
            .expect("matching response");
        assert_eq!(response.target, MDNS_ADDR_V4);
        assert!(!response.legacy);
        let entries = txt_entries(&response.packet);
        assert!(entries.iter().any(|entry| entry == "name=Desk"));
        assert!(entries.iter().any(|entry| entry == "net=01234567"));
        let parsed = mdns::parse_instances(&response.packet).expect("parse response");
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].announcement.port, 29381);
        assert_eq!(parsed[0].announcement.pair_port, 29382);
        assert_eq!(parsed[0].announcement.name, "Desk");

        {
            let mut guard = shared.lock().expect("announcement mutex");
            guard.name = "Desk renamed".to_owned();
            guard.pair_port = 29385;
            guard.network_id = Some("fedcba9876543210fedcba9876543210".to_owned());
        }
        let current = snapshot(&shared).expect("updated snapshot");
        let response = response_for_query(&query, source, &current, &test_addresses())
            .expect("updated response");
        let entries = txt_entries(&response.packet);
        assert!(entries.iter().any(|entry| entry == "name=Desk renamed"));
        assert!(entries.iter().any(|entry| entry == "pair_port=29385"));
        assert!(entries.iter().any(|entry| entry == "net=fedcba98"));

        let legacy_source = SocketAddr::from(([192, 0, 2, 10], 41000));
        let response = response_for_query(&query, legacy_source, &current, &test_addresses())
            .expect("legacy unicast response");
        assert_eq!(response.target, legacy_source);
        assert!(response.legacy);

        let mut qu_message = mdns::decode_message(&query).expect("query decode");
        qu_message.questions[0].qclass |= 0x8000;
        let qu_query = mdns::encode_message(&qu_message).expect("qu query");
        let response = response_for_query(&qu_query, source, &current, &test_addresses())
            .expect("qu response");
        assert_eq!(response.target, source);
        assert!(response.legacy);
    }

    #[test]
    fn pairing_psid_is_only_advertised_while_active() {
        let shared = shared_announcement();
        let query = mdns::build_query().expect("query");
        let source = SocketAddr::from(([192, 0, 2, 10], mdns::MDNS_PORT));
        let current = snapshot(&shared).expect("inactive snapshot");
        let response = response_for_query(&query, source, &current, &test_addresses())
            .expect("inactive response");
        let entries = txt_entries(&response.packet);
        assert!(entries.iter().any(|entry| entry == "pairing=0"));
        assert!(!entries.iter().any(|entry| entry.starts_with("psid=")));
        let parsed = mdns::parse_instances(&response.packet).expect("parse inactive");
        assert!(!parsed[0].announcement.pairing_active);
        assert_eq!(parsed[0].announcement.pairing_session_id, None);

        {
            let mut guard = shared.lock().expect("announcement mutex");
            guard.pairing_session_id = Some(SESSION_ID.to_owned());
        }
        let stale = snapshot(&shared).expect("stale snapshot");
        assert!(response_for_query(&query, source, &stale, &test_addresses()).is_none());

        {
            let mut guard = shared.lock().expect("announcement mutex");
            guard.pairing_active = true;
            guard.pairing_session_id = Some(SESSION_ID.to_owned());
        }
        let current = snapshot(&shared).expect("active snapshot");
        let response = response_for_query(&query, source, &current, &test_addresses())
            .expect("active response");
        let entries = txt_entries(&response.packet);
        assert!(entries.iter().any(|entry| entry == "pairing=1"));
        let expected_psid = format!("psid={SESSION_ID}");
        assert!(entries.iter().any(|entry| entry == &expected_psid));
        let parsed = mdns::parse_instances(&response.packet).expect("parse active");
        assert!(parsed[0].announcement.pairing_active);
        assert_eq!(
            parsed[0].announcement.pairing_session_id.as_deref(),
            Some(SESSION_ID)
        );

        {
            let mut guard = shared.lock().expect("announcement mutex");
            guard.pairing_active = false;
            guard.pairing_session_id = None;
        }
        let current = snapshot(&shared).expect("cleared snapshot");
        let response = response_for_query(&query, source, &current, &test_addresses())
            .expect("cleared response");
        let entries = txt_entries(&response.packet);
        assert!(entries.iter().any(|entry| entry == "pairing=0"));
        assert!(!entries.iter().any(|entry| entry.starts_with("psid=")));
        let parsed = mdns::parse_instances(&response.packet).expect("parse cleared");
        assert_eq!(parsed[0].announcement.pairing_session_id, None);
    }

    #[test]
    fn query_processing_rate_limits_before_resolution_and_build() {
        let shared = shared_announcement();
        let query = mdns::build_query().expect("query");
        let source = SocketAddr::from(([192, 0, 2, 10], mdns::MDNS_PORT));
        let unrelated = mdns::encode_message_uncompressed(&DnsMessage {
            id: 0,
            flags: 0,
            questions: vec![mdns::DnsQuestion {
                name: "_other._tcp.local.".to_owned(),
                qtype: mdns::RecordType::Ptr,
                qclass: 1,
            }],
            answers: Vec::new(),
            authorities: Vec::new(),
            additionals: Vec::new(),
        })
        .expect("unrelated query");
        let printer_query = mdns::encode_message_uncompressed(&DnsMessage {
            id: 0,
            flags: 0,
            questions: vec![mdns::DnsQuestion {
                name: "printer.local.".to_owned(),
                qtype: mdns::RecordType::A,
                qclass: 1,
            }],
            answers: Vec::new(),
            authorities: Vec::new(),
            additionals: Vec::new(),
        })
        .expect("unrelated host query");
        let current = snapshot(&shared).expect("snapshot");
        let response_packet = response_for_query(&query, source, &current, &test_addresses())
            .expect("response packet")
            .packet;

        let blocked_resolve = Rc::new(Cell::new(0usize));
        let blocked_resolve_counter = Rc::clone(&blocked_resolve);
        let blocked_build = Rc::new(Cell::new(0usize));
        let blocked_build_counter = Rc::clone(&blocked_build);
        let oversized = vec![0u8; MAX_PACKET_BYTES + 1];
        let mut blocked = QueryProcessor::new(
            shared.clone(),
            move || {
                blocked_resolve_counter.set(blocked_resolve_counter.get() + 1);
                test_addresses()
            },
            move |announcement, addresses| {
                blocked_build_counter.set(blocked_build_counter.get() + 1);
                mdns::build_advertisement(announcement, addresses)
            },
        );
        for packet in [
            &[0u8, 1, 2][..],
            &oversized[..],
            &unrelated[..],
            &response_packet[..],
        ] {
            assert!(blocked.handle(packet, source, Duration::ZERO).is_none());
        }
        assert_eq!(blocked_resolve.get(), 0);
        assert_eq!(blocked_build.get(), 0);

        let limited_resolve = Rc::new(Cell::new(0usize));
        let limited_resolve_counter = Rc::clone(&limited_resolve);
        let limited_build = Rc::new(Cell::new(0usize));
        let limited_build_counter = Rc::clone(&limited_build);
        let mut limited = QueryProcessor::new(
            shared.clone(),
            move || {
                limited_resolve_counter.set(limited_resolve_counter.get() + 1);
                test_addresses()
            },
            move |announcement, addresses| {
                limited_build_counter.set(limited_build_counter.get() + 1);
                mdns::build_advertisement(announcement, addresses)
            },
        );
        for _ in 0..4 {
            assert!(limited.limiter.allow(Duration::ZERO, source.ip(), false));
        }
        assert!(limited.handle(&query, source, Duration::ZERO).is_none());
        assert_eq!(limited_resolve.get(), 0);
        assert_eq!(limited_build.get(), 0);

        let resolve_calls = Rc::new(Cell::new(0usize));
        let resolve_counter = Rc::clone(&resolve_calls);
        let build_calls = Rc::new(Cell::new(0usize));
        let build_counter = Rc::clone(&build_calls);
        let mut allowed = QueryProcessor::new(
            shared.clone(),
            move || {
                resolve_counter.set(resolve_counter.get() + 1);
                test_addresses()
            },
            move |announcement, addresses| {
                build_counter.set(build_counter.get() + 1);
                mdns::build_advertisement(announcement, addresses)
            },
        );
        for _ in 0..8 {
            assert!(
                allowed
                    .handle(&printer_query, source, Duration::ZERO)
                    .is_none()
            );
        }
        assert_eq!(resolve_calls.get(), 0);
        assert_eq!(build_calls.get(), 0);
        assert!(allowed.handle(&query, source, Duration::ZERO).is_some());
        assert_eq!(resolve_calls.get(), 1);
        assert_eq!(build_calls.get(), 1);
        assert!(allowed.handle(&query, source, Duration::ZERO).is_some());
        assert_eq!(resolve_calls.get(), 1);
        assert_eq!(build_calls.get(), 2);
        {
            let mut guard = shared.lock().expect("announcement mutex");
            guard.name = "Renamed".to_owned();
        }
        assert!(allowed.handle(&query, source, Duration::ZERO).is_some());
        assert_eq!(resolve_calls.get(), 2);
        assert_eq!(build_calls.get(), 3);
        assert!(allowed.handle(&query, source, Duration::ZERO).is_some());
        assert_eq!(resolve_calls.get(), 2);
        assert_eq!(build_calls.get(), 4);
        assert!(allowed.handle(&query, source, Duration::ZERO).is_none());
        assert_eq!(resolve_calls.get(), 2);
        assert_eq!(build_calls.get(), 4);
    }

    #[test]
    fn malformed_oversized_and_unrelated_queries_are_ignored() {
        let shared = shared_announcement();
        let current = snapshot(&shared).expect("snapshot");
        let source = SocketAddr::from(([192, 0, 2, 10], mdns::MDNS_PORT));
        assert!(response_for_query(&[0, 1, 2], source, &current, &test_addresses()).is_none());
        let oversized = vec![0u8; MAX_PACKET_BYTES + 1];
        assert!(response_for_query(&oversized, source, &current, &test_addresses()).is_none());
        let unrelated = DnsMessage {
            id: 0,
            flags: 0,
            questions: vec![mdns::DnsQuestion {
                name: "_other._tcp.local.".to_owned(),
                qtype: mdns::RecordType::Ptr,
                qclass: 1,
            }],
            answers: Vec::new(),
            authorities: Vec::new(),
            additionals: Vec::new(),
        };
        let unrelated = mdns::encode_message_uncompressed(&unrelated).expect("unrelated query");
        assert!(response_for_query(&unrelated, source, &current, &test_addresses()).is_none());

        let query = mdns::build_query().expect("query");
        let response =
            response_for_query(&query, source, &current, &test_addresses()).expect("response");
        assert!(
            response_for_query(&response.packet, source, &current, &test_addresses()).is_none()
        );
    }

    #[test]
    fn periodic_advertisement_tracks_changes_and_interval() {
        let shared = shared_announcement();
        let current = snapshot(&shared).expect("snapshot");
        assert!(should_announce(None, &current, 1));
        assert!(!should_announce(Some(&current), &current, 1));
        assert!(!should_announce(
            Some(&current),
            &current,
            PERIODIC_ADVERTISEMENT_TICKS - 1
        ));
        assert!(should_announce(
            Some(&current),
            &current,
            PERIODIC_ADVERTISEMENT_TICKS
        ));
        let mut changed = current.clone();
        changed.name = "Changed".to_owned();
        assert!(should_announce(Some(&current), &changed, 1));
    }
}
