//! Deterministic weak-network model checks for transport timing math.
//!
//! These tests exercise the same coalescing, RTT, and edge-state algorithms
//! used by the runtime with synthetic high-rate and impaired-link traces.
//! They run in software and are not a physical-network or hardware acceptance
//! claim.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use limina_config::{Identity, PeerRecord, PeerStore};
use limina_input::coalesce::PointerCoalescer;
use limina_mesh::{MeshEvent, MeshHandle, MeshMessage, start as start_mesh};
use limina_node::edge_push::EdgePush;
use limina_node::input_state::{RttEstimator, entry_motion_arms};
use limina_proto::wire as lw;
use limina_proto::{ClipboardChunk, ClipboardMessage, InputBatch, InputEvent, Side};
use tokio::sync::mpsc;

fn motion_frame(dx: i32) -> Vec<InputEvent> {
    vec![
        InputEvent {
            kind: 2,
            code: 0,
            value: dx,
        },
        InputEvent {
            kind: 0,
            code: 0,
            value: 0,
        },
    ]
}

fn percentile(values: &mut [f64], percentile: usize) -> f64 {
    assert!(!values.is_empty());
    values.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let index = (values.len() - 1) * percentile / 100;
    values[index]
}

fn simulate_pointer_stream(rate_hz: u32, rttvar_ms: f64, loss_rate: f64) -> (usize, i64, Vec<f64>) {
    let origin = Instant::now();
    let mut coalescer = PointerCoalescer::at(origin);
    coalescer.set_link_stats(rttvar_ms, loss_rate);
    let mut frames = 0usize;
    let mut total = 0i64;
    let mut first_event: Option<Instant> = None;
    let mut latencies = Vec::new();
    for index in 0..rate_hz {
        let now = origin + Duration::from_secs_f64(f64::from(index) / f64::from(rate_hz));
        if coalescer.deadline().is_none() {
            first_event.get_or_insert(now);
        }
        coalescer.push(&motion_frame(1), now);
        if let Some(events) = coalescer.due(now) {
            frames += 1;
            total += i64::from(events[0].value);
            if let Some(start) = first_event.take() {
                latencies.push(now.saturating_duration_since(start).as_secs_f64() * 1000.0);
            }
            first_event = None;
        }
    }
    let mut end = origin + Duration::from_secs_f64(f64::from(rate_hz + 8) / f64::from(rate_hz));
    for _ in 0..1000 {
        if !coalescer.has_pending() {
            break;
        }
        end += Duration::from_millis(1);
        if let Some(events) = coalescer.due(end) {
            frames += 1;
            total += i64::from(events[0].value);
            if let Some(start) = first_event.take() {
                latencies.push(end.saturating_duration_since(start).as_secs_f64() * 1000.0);
            }
        }
    }
    (frames, total, latencies)
}

#[test]
fn wired_8000hz_and_degraded_link_metrics() {
    let (wired_frames, wired_total, mut wired_latencies) = simulate_pointer_stream(8000, 0.0, 0.0);
    let wired_p50 = percentile(&mut wired_latencies, 50);
    let wired_p99 = percentile(&mut wired_latencies, 99);
    println!(
        "wired 8kHz: frames={wired_frames} pps total={wired_total} p50={wired_p50:.2}ms p99={wired_p99:.2}ms"
    );
    assert_eq!(wired_total, 8000, "coalescing must preserve total motion");
    assert!((950..=1001).contains(&wired_frames));
    assert!(wired_p99 <= 8.0);

    let (degraded_frames, degraded_total, mut degraded_latencies) =
        simulate_pointer_stream(8000, 40.0, 0.03);
    let degraded_p50 = percentile(&mut degraded_latencies, 50);
    let degraded_p99 = percentile(&mut degraded_latencies, 99);
    println!(
        "degraded 8kHz: frames={degraded_frames}pps total={degraded_total} p50={degraded_p50:.2}ms p99={degraded_p99:.2}ms"
    );
    assert_eq!(degraded_total, 8000);
    assert!(
        (125..=260).contains(&degraded_frames),
        "degraded link should pace near 125-250 Hz, got {degraded_frames}"
    );
    assert!(
        degraded_frames < wired_frames,
        "higher jitter/loss must lower the packet rate"
    );
}

#[test]
fn rtt_estimator_adapts_ack_timeout_for_wired_and_flaky_wireless() {
    let mut wired = RttEstimator::default();
    for _ in 0..20 {
        wired.sample(2.0);
    }
    assert_eq!(wired.ack_timeout_ms(50.0, 450, 3_000), 450);

    let mut wireless = RttEstimator::default();
    let mut seed = 0x1234_5678u32;
    for index in 0..40 {
        seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        let jitter = f64::from((seed >> 16) % 241) - 120.0;
        let loss_spike = if index % 13 == 12 { 300.0 } else { 0.0 };
        wireless.sample(300.0 + jitter + loss_spike);
    }
    let timeout = wireless.ack_timeout_ms(50.0, 450, 3_000);
    println!(
        "wireless srtt={:.1}ms rttvar={:.1}ms adaptive_ack={timeout}ms",
        wireless.srtt_ms().unwrap_or(0.0),
        wireless.rttvar_ms().unwrap_or(0.0)
    );
    assert!(timeout > 450, "jitter must raise the ACK timeout");
    assert!(timeout <= 3_000);
}

#[test]
fn hot_path_pointer_pipeline_benchmark_1000_and_8000hz() {
    for rate in [1000u32, 8000u32] {
        let started = Instant::now();
        let (frames, total, mut latencies) = simulate_pointer_stream(rate, 0.0, 0.0);
        let elapsed = started.elapsed();
        let p50 = percentile(&mut latencies, 50);
        let p99 = percentile(&mut latencies, 99);
        let per_frame_us = elapsed.as_secs_f64() * 1_000_000.0 / f64::from(rate);
        println!(
            "hot path {rate} Hz: frames={frames} total={total} p50={p50:.2}ms p99={p99:.2}ms cpu={per_frame_us:.2}us/frame"
        );
        assert_eq!(total, i64::from(rate), "coalescing preserves motion");
        if rate == 8000 {
            assert!((950..=1001).contains(&frames), "8000 Hz frames={frames}");
            assert!(p99 <= 8.0, "8000 Hz p99={p99}ms");
        } else {
            assert!((900..=1000).contains(&frames), "1000 Hz frames={frames}");
            assert!(p99 <= 8.0, "1000 Hz p99={p99}ms");
        }
        assert!(
            per_frame_us < 500.0,
            "hot path regressed: {per_frame_us}us/frame"
        );
    }
}

fn reserve_udp_addr() -> SocketAddr {
    let socket = std::net::UdpSocket::bind("127.0.0.1:0").expect("reserve udp");
    socket.local_addr().expect("udp addr")
}

async fn spawn_udp_lossy_proxy(
    target: SocketAddr,
    drop_numerator: u64,
    drop_denominator: u64,
) -> (SocketAddr, Arc<AtomicU64>, tokio::task::JoinHandle<()>) {
    let socket = tokio::net::UdpSocket::bind("127.0.0.1:0")
        .await
        .expect("bind udp proxy");
    let address = socket.local_addr().expect("proxy addr");
    let drops = Arc::new(AtomicU64::new(0));
    let drops_task = drops.clone();
    let task = tokio::spawn(async move {
        let mut buffer = [0u8; 4096];
        let mut client_addr = None;
        let mut client_received = 0u64;
        let mut server_received = 0u64;
        loop {
            let Ok((len, from)) = socket.recv_from(&mut buffer).await else {
                break;
            };
            if from == target {
                let Some(client) = client_addr else {
                    continue;
                };
                let index = server_received;
                server_received = server_received.wrapping_add(1);
                if index % drop_denominator < drop_numerator {
                    drops_task.fetch_add(1, Ordering::Relaxed);
                    continue;
                }
                let _ = socket.send_to(&buffer[..len], client).await;
                continue;
            }
            client_addr = Some(from);
            let index = client_received;
            client_received = client_received.wrapping_add(1);
            if index % drop_denominator < drop_numerator {
                drops_task.fetch_add(1, Ordering::Relaxed);
                continue;
            }
            let _ = socket.send_to(&buffer[..len], target).await;
        }
    });
    (address, drops, task)
}

async fn start_raw_mesh(
    dir: &std::path::Path,
    name: &str,
    listen: SocketAddr,
    advertise_port: Option<u16>,
    peers: Vec<PeerRecord>,
    events: mpsc::Sender<MeshEvent>,
) -> MeshHandle {
    let identity = Arc::new(Identity::load_or_create(dir).expect("identity"));
    let store = Arc::new(Mutex::new(
        PeerStore::load(dir.join("peers.toml")).expect("peer store"),
    ));
    {
        let mut guard = store.lock().expect("peer store");
        for record in peers {
            guard.upsert(record).expect("store peer");
        }
    }
    start_mesh(
        identity,
        name.to_owned(),
        "net".to_owned(),
        store,
        listen,
        advertise_port,
        events,
    )
    .await
    .expect("mesh starts")
}

#[derive(Default)]
struct KeyReplay {
    applied: Vec<u64>,
    sent_at: HashMap<u64, Instant>,
    latencies: Vec<f64>,
    key_down: bool,
    downs: usize,
    ups: usize,
    reordered: bool,
}

impl KeyReplay {
    fn handle_ready(&mut self, buffer: &mut lw::DiscreteReorderBuffer) {
        buffer.drain_ready(|seq, events| {
            assert_eq!(seq, self.applied.len() as u64 + 1, "strict order");
            self.applied.push(seq);
            for event in events {
                if event.kind == 1 {
                    if event.value == 1 {
                        assert!(!self.key_down, "duplicate key down");
                        self.key_down = true;
                        self.downs = self.downs.saturating_add(1);
                    } else {
                        assert!(self.key_down, "release without press");
                        self.key_down = false;
                        self.ups = self.ups.saturating_add(1);
                    }
                }
            }
            if let Some(sent) = self.sent_at.remove(&seq) {
                self.latencies.push(sent.elapsed().as_secs_f64() * 1000.0);
            }
            true
        });
    }
}

async fn wait_peer_connected(events: &mut mpsc::Receiver<MeshEvent>, peer: limina_proto::PeerId) {
    let connected = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            match events.recv().await {
                Some(MeshEvent::Connected { peer: got, .. }) if got == peer => return true,
                Some(_) => {}
                None => return false,
            }
        }
    })
    .await
    .expect("mesh peer connection timed out");
    assert!(connected, "mesh events closed during handshake");
}

#[tokio::test]
async fn weak_network_three_percent_loss_with_tail_uses_mesh_session() {
    const EVENTS: u64 = 400;
    const EPOCH: u64 = 7;
    let a_dir = tempfile::tempdir().expect("a dir");
    let b_dir = tempfile::tempdir().expect("b dir");
    let a_identity = Identity::load_or_create(a_dir.path()).expect("a identity");
    let b_identity = Identity::load_or_create(b_dir.path()).expect("b identity");
    let a_peer = a_identity.peer_id();
    let b_peer = b_identity.peer_id();
    let b_udp_addr = reserve_udp_addr();
    let (proxy_udp_addr, udp_drops, proxy_task) = spawn_udp_lossy_proxy(b_udp_addr, 3, 100).await;
    let (b_tx, mut b_events) = mpsc::channel(4096);
    let a_record =
        PeerRecord::new_with_cert(a_peer, "node-a", a_identity.tls().cert_der().to_vec())
            .expect("a record")
            .with_network("net")
            .expect("net");
    let _b_mesh = start_raw_mesh(
        b_dir.path(),
        "node-b",
        b_udp_addr,
        Some(b_udp_addr.port()),
        vec![a_record],
        b_tx,
    )
    .await;
    let (a_tx, mut a_events) = mpsc::channel(256);
    let b_record =
        PeerRecord::new_with_cert(b_peer, "node-b", b_identity.tls().cert_der().to_vec())
            .expect("b record")
            .with_address(proxy_udp_addr.to_string())
            .expect("proxy address")
            .with_network("net")
            .expect("net");
    let a_mesh = start_raw_mesh(
        a_dir.path(),
        "node-a",
        reserve_udp_addr(),
        None,
        vec![b_record],
        a_tx,
    )
    .await;
    wait_peer_connected(&mut a_events, b_peer).await;
    wait_peer_connected(&mut b_events, a_peer).await;

    let sent_at = Arc::new(Mutex::new(HashMap::<u64, Instant>::new()));
    let sender_mesh = a_mesh.clone();
    let sender_times = sent_at.clone();
    let sender = tokio::spawn(async move {
        for seq in 1..=EVENTS {
            let event = InputEvent {
                kind: 1,
                code: 30,
                value: if seq % 2 == 1 { 1 } else { 0 },
            };
            sender_times
                .lock()
                .expect("sent map")
                .insert(seq, Instant::now());
            sender_mesh
                .send(
                    b_peer,
                    MeshMessage::Input {
                        source: limina_node::hex(&a_peer.0),
                        epoch: EPOCH,
                        seq,
                        events: vec![event, lw::SYN_REPORT_EVENT],
                    },
                )
                .await;
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    });
    let mut buffer = lw::DiscreteReorderBuffer::new();
    buffer.start_epoch(EPOCH);
    let mut replay = KeyReplay::default();
    let mut tail_entries = 0usize;
    let mut lane1_frames = 0usize;
    let deadline = Instant::now() + Duration::from_secs(20);
    while replay.applied.len() < EVENTS as usize {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let event = tokio::time::timeout(remaining, b_events.recv())
            .await
            .unwrap_or_else(|_| {
                panic!(
                    "session weak-network timeout: applied={} tails={} lane1={} drops={}",
                    replay.applied.len(),
                    tail_entries,
                    lane1_frames,
                    udp_drops.load(Ordering::Relaxed)
                )
            });
        match event {
            Some(MeshEvent::Message {
                message: MeshMessage::Input { seq, events, .. },
                ..
            }) if (1..=EVENTS).contains(&seq) => {
                if buffer.next_expected() != seq {
                    replay.reordered = true;
                }
                let _ = buffer
                    .receive_lane1(EPOCH, seq, events)
                    .expect("lane1 receive");
                lane1_frames = lane1_frames.saturating_add(1);
            }
            Some(MeshEvent::InputTail { epoch, entries, .. }) if epoch == EPOCH => {
                tail_entries = tail_entries.saturating_add(entries.len());
                let _ = buffer.receive_tail(EPOCH, &entries).expect("tail receive");
            }
            Some(_) => continue,
            None => panic!("b mesh events closed"),
        }
        replay.sent_at = sent_at.lock().expect("sent map").clone();
        replay.handle_ready(&mut buffer);
    }
    sender.await.expect("sender task");
    proxy_task.abort();
    assert_eq!(replay.applied.len() as u64, EVENTS, "no lost key frames");
    assert_eq!(replay.downs, 200);
    assert_eq!(replay.ups, 200);
    assert!(!replay.key_down, "stuck key after final release");
    assert!(
        udp_drops.load(Ordering::Relaxed) > 0,
        "3% loss proxy must drop packets"
    );
    assert!(
        tail_entries > 0,
        "session must deliver redundant tail entries"
    );
    assert!(
        replay.reordered,
        "lossy session should exercise reorder buffering"
    );
    replay
        .latencies
        .sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let index = (replay.latencies.len().saturating_sub(1)) * 99 / 100;
    let p99 = replay.latencies.get(index).copied().unwrap_or(0.0);
    assert!(p99 < 500.0, "session tail-protected key p99={p99}ms");
    println!(
        "weak-network session 3% loss + tail: events={} lane1={} tail_entries={} drops={} p99={p99:.2}ms downs={} ups={}",
        replay.applied.len(),
        lane1_frames,
        tail_entries,
        udp_drops.load(Ordering::Relaxed),
        replay.downs,
        replay.ups
    );
}

#[tokio::test]
async fn loopback_damaged_network_preserves_wheel_and_key_latency() {
    let a_dir = tempfile::tempdir().expect("a dir");
    let b_dir = tempfile::tempdir().expect("b dir");
    let a_identity = Identity::load_or_create(a_dir.path()).expect("a identity");
    let b_identity = Identity::load_or_create(b_dir.path()).expect("b identity");
    let a_peer = a_identity.peer_id();
    let b_peer = b_identity.peer_id();
    let b_cert = b_identity.tls().cert_der().to_vec();

    let b_udp_addr = reserve_udp_addr();
    let (proxy_udp_addr, udp_drops, proxy_task) = spawn_udp_lossy_proxy(b_udp_addr, 3, 20).await;

    let (b_tx, mut b_events) = mpsc::channel(4096);
    let b_peer_record = |identity: &Identity| {
        PeerRecord::new_with_cert(a_peer, "node-a", identity.tls().cert_der().to_vec())
            .expect("a record")
            .with_network("net")
            .expect("net")
    };
    let _b_mesh = start_raw_mesh(
        b_dir.path(),
        "node-b",
        b_udp_addr,
        Some(b_udp_addr.port()),
        vec![b_peer_record(&a_identity)],
        b_tx,
    )
    .await;
    let (a_tx, mut a_events) = mpsc::channel(256);
    let b_record = PeerRecord::new_with_cert(b_peer, "node-b", b_cert)
        .expect("b record")
        .with_address(proxy_udp_addr.to_string())
        .expect("proxy address")
        .with_network("net")
        .expect("net");
    let a_mesh = start_raw_mesh(
        a_dir.path(),
        "node-a",
        reserve_udp_addr(),
        None,
        vec![b_record],
        a_tx,
    )
    .await;
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            match a_events.recv().await {
                Some(MeshEvent::Connected { peer, .. }) if peer == b_peer => return,
                Some(_) => {}
                None => panic!("a mesh events closed"),
            }
        }
    })
    .await
    .expect("damaged loopback connection");
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            match b_events.recv().await {
                Some(MeshEvent::Connected { peer, .. }) if peer == a_peer => return,
                Some(_) => {}
                None => panic!("b mesh events closed"),
            }
        }
    })
    .await
    .expect("b sees damaged connection");

    for seq in 1..=80u64 {
        a_mesh
            .send_pointer(
                b_peer,
                InputBatch {
                    epoch: 7,
                    seq,
                    events: vec![
                        InputEvent {
                            kind: 2,
                            code: 0,
                            value: 1,
                        },
                        InputEvent {
                            kind: 0,
                            code: 0,
                            value: 0,
                        },
                    ],
                },
            )
            .await;
        tokio::time::sleep(Duration::from_millis(3)).await;
    }
    let drain_until = Instant::now() + Duration::from_millis(300);
    let mut pointer_batches = 0usize;
    let mut observed_loss = false;
    while Instant::now() < drain_until {
        let remaining = drain_until.saturating_duration_since(Instant::now());
        match tokio::time::timeout(remaining, b_events.recv()).await {
            Ok(Some(MeshEvent::Pointer { .. })) => pointer_batches += 1,
            Ok(Some(MeshEvent::Rtt { loss_hint, .. })) if loss_hint > 0.0 => {
                observed_loss = true;
            }
            Ok(Some(_)) | Err(_) => {}
            Ok(None) => panic!("b mesh events closed"),
        }
    }
    assert!(
        udp_drops.load(Ordering::Relaxed) > 0,
        "damage proxy must drop burst pointer packets"
    );
    assert!(
        pointer_batches > 0 && pointer_batches < 80,
        "expected some Lane 0 pointer batches delivered/dropped, got {pointer_batches}"
    );

    let transfer_id = [0x33; 16];
    for index in 0..512u32 {
        a_mesh
            .send(
                b_peer,
                MeshMessage::Clipboard {
                    message: ClipboardMessage::Chunk(ClipboardChunk {
                        transfer_id,
                        offset: index * 4096,
                        data: vec![0x5a; 4096],
                    }),
                },
            )
            .await;
    }
    let sent_at = Arc::new(Mutex::new(HashMap::<u64, Instant>::new()));
    let sender_mesh = a_mesh.clone();
    let sender_times = sent_at.clone();
    let sender = tokio::spawn(async move {
        for index in 0..100u64 {
            let seq = index + 1;
            sender_times
                .lock()
                .expect("sent map")
                .insert(seq, Instant::now());
            sender_mesh
                .send(
                    b_peer,
                    MeshMessage::Input {
                        source: limina_node::hex(&a_peer.0),
                        epoch: 9,
                        seq,
                        events: vec![
                            InputEvent {
                                kind: 2,
                                code: 8,
                                value: 1,
                            },
                            InputEvent {
                                kind: 1,
                                code: 30,
                                value: if index % 2 == 0 { 1 } else { 0 },
                            },
                            InputEvent {
                                kind: 0,
                                code: 0,
                                value: 0,
                            },
                        ],
                    },
                )
                .await;
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    });
    let mut wheels = 0i32;
    let mut keys = 0usize;
    let mut chunks = 0usize;
    let mut latencies = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(20);
    while wheels < 100 || chunks < 512 || keys < 100 {
        let remaining = deadline.saturating_duration_since(Instant::now());
        match tokio::time::timeout(remaining, b_events.recv()).await {
            Ok(Some(MeshEvent::Message { message, .. })) => match message {
                MeshMessage::Input { seq, events, .. } if (1..=100).contains(&seq) => {
                    for event in events {
                        if event.kind == 2 && event.code == 8 {
                            wheels += event.value;
                        }
                        if event.kind == 1 && event.code == 30 {
                            keys += 1;
                        }
                    }
                    if let Some(sent) = sent_at.lock().expect("sent map").remove(&seq) {
                        latencies.push(sent.elapsed().as_secs_f64() * 1000.0);
                    }
                }
                MeshMessage::Clipboard {
                    message: ClipboardMessage::Chunk(_),
                } => chunks += 1,
                _ => {}
            },
            Ok(Some(MeshEvent::Rtt { loss_hint, .. })) => {
                if loss_hint > 0.0 {
                    observed_loss = true;
                }
            }
            Ok(Some(_)) => {}
            Err(_) => panic!(
                "damaged loopback timed out: wheels={wheels} keys={keys} chunks={chunks} p99={:?}",
                latencies.last()
            ),
            Ok(None) => panic!("b mesh events closed"),
        }
    }
    sender.await.expect("sender task");
    assert_eq!(wheels, 100, "100 wheel notches must arrive reliably");
    assert_eq!(keys, 100, "key events must arrive reliably");
    assert_eq!(chunks, 512, "full 2 MiB clipboard transfer must complete");
    latencies.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let p50 = latencies[latencies.len() / 2];
    let p99 = latencies[(latencies.len() * 99 / 100).min(latencies.len() - 1)];
    println!(
        "damaged loopback: keys={keys} wheels={wheels} chunks={chunks} p50={p50:.2}ms p99={p99:.2}ms"
    );
    assert!(p99 < 500.0, "control lane p99 latency too high: {p99}ms");
    if !observed_loss {
        let wait_until = Instant::now() + Duration::from_secs(3);
        while !observed_loss && Instant::now() < wait_until {
            let remaining = wait_until.saturating_duration_since(Instant::now());
            if let Ok(Some(MeshEvent::Rtt { loss_hint, .. })) =
                tokio::time::timeout(remaining, b_events.recv()).await
                && loss_hint > 0.0
            {
                observed_loss = true;
            }
        }
    }
    assert!(
        observed_loss,
        "UDP sequence gaps must surface a positive RTT loss hint"
    );
    proxy_task.abort();
}

#[test]
fn edge_kinematics_tolerates_sensor_jitter_without_false_crossing() {
    let now = Instant::now();
    let mut push = EdgePush::begin(Side::Right, 120, 0, now);
    for _ in 0..30 {
        push.motion(2, 0, now);
    }
    assert!(!push.withdrew());
    push.motion(-1, 0, now);
    push.motion(-2, 0, now);
    assert!(!push.withdrew(), "micro jitter must not reset the push");
    for _ in 0..32 {
        push.motion(2, 0, now);
    }
    assert!(push.crossed());
    assert!(push.accumulated_px() >= 120);

    let inward = InputEvent {
        kind: 2,
        code: 0,
        value: 5,
    };
    assert!(
        !entry_motion_arms(Side::Left, &[inward]),
        "5 px into the screen must not arm the return edge"
    );
}
