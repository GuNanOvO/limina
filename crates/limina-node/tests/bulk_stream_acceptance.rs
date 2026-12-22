//! Loopback and deterministic simulation checks for bulk-stream isolation and
//! weak-network input behavior. These are software simulations, not physical
//! three-machine hardware acceptance.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use limina_config::{Identity, PeerRecord, PeerStore};
use limina_mesh::{BulkStream, MeshEvent, MeshHandle, MeshMessage, start as start_mesh};
use limina_proto::InputEvent;
use limina_proto::wire as lw;
use tokio::sync::mpsc;

fn reserve_udp() -> SocketAddr {
    let socket = std::net::UdpSocket::bind("127.0.0.1:0").expect("reserve udp");
    socket.local_addr().expect("udp address")
}

struct MeshNode {
    handle: MeshHandle,
    events: mpsc::Receiver<MeshEvent>,
    _dir: tempfile::TempDir,
}

async fn start_nodes(count: usize) -> Vec<MeshNode> {
    let mut dirs = Vec::new();
    let mut certs = Vec::new();
    let mut peers = Vec::new();
    let mut addrs = Vec::new();
    for _ in 0..count {
        let dir = tempfile::tempdir().expect("node dir");
        let identity = Identity::load_or_create(dir.path()).expect("identity");
        peers.push(identity.peer_id());
        certs.push(identity.tls().cert_der().to_vec());
        addrs.push(reserve_udp());
        dirs.push(dir);
    }
    let mut nodes = Vec::new();
    for index in 0..count {
        let dir = dirs.remove(0);
        let store = Arc::new(Mutex::new(
            PeerStore::load(dir.path().join("peers.toml")).expect("peer store"),
        ));
        {
            let mut guard = store.lock().expect("store");
            for other in 0..count {
                if other == index {
                    continue;
                }
                let address = addrs.get(other).expect("addr");
                let record = PeerRecord::new_with_cert(
                    *peers.get(other).expect("peer"),
                    "node",
                    certs.get(other).expect("cert").clone(),
                )
                .expect("record")
                .with_address(address.to_string())
                .expect("address")
                .with_network("net")
                .expect("network");
                guard.upsert(record).expect("upsert peer");
            }
        }
        let (tx, events) = mpsc::channel(4096);
        let identity = Arc::new(Identity::load_or_create(dir.path()).expect("identity"));
        let address = *addrs.get(index).expect("addr");
        let handle = start_mesh(
            identity,
            format!("node-{index}"),
            "net".to_owned(),
            store,
            address,
            Some(address.port()),
            tx,
        )
        .await
        .expect("mesh start");
        nodes.push(MeshNode {
            handle,
            events,
            _dir: dir,
        });
    }
    nodes
}

async fn wait_connected(
    events: &mut mpsc::Receiver<MeshEvent>,
    peer: limina_proto::PeerId,
) -> bool {
    let deadline = tokio::time::sleep(Duration::from_secs(10));
    tokio::pin!(deadline);
    loop {
        tokio::select! {
            _ = &mut deadline => return false,
            event = events.recv() => match event {
                Some(MeshEvent::Connected { peer: got, .. }) if got == peer => return true,
                Some(_) => {}
                None => return false,
            },
        }
    }
}

#[tokio::test]
async fn clean_loopback_three_node_1000hz_pointer_rate_stays_in_range() {
    let mut nodes = start_nodes(3).await;
    let a_peer = nodes.first().expect("a").handle.local();
    let c_peer = nodes.get(2).expect("c").handle.local();
    {
        let (a, c) = nodes.split_at_mut(2);
        let a_node = a.first_mut().expect("a");
        let c_node = c.first_mut().expect("c");
        assert!(wait_connected(&mut a_node.events, c_peer).await);
        assert!(wait_connected(&mut c_node.events, a_peer).await);
    }
    let a_mesh = nodes.first().expect("a").handle.clone();
    let mut c_events = nodes.pop().expect("c").events;
    let started = Instant::now();
    for seq in 1..=1000u64 {
        a_mesh
            .send_pointer(
                c_peer,
                limina_proto::InputBatch {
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
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    let drain = tokio::time::timeout(Duration::from_millis(500), async {
        let mut frames = 0usize;
        while let Ok(Some(event)) =
            tokio::time::timeout(Duration::from_millis(50), c_events.recv()).await
        {
            if matches!(event, MeshEvent::Pointer { .. }) {
                frames = frames.saturating_add(1);
            }
        }
        frames
    })
    .await
    .unwrap_or(0);
    let elapsed = started.elapsed();
    let sent = 1000usize;
    let frames = drain;
    assert!(
        (500..=1000).contains(&frames),
        "1000 Hz loopback pointer frames out of range: frames={frames}, elapsed={elapsed:?}"
    );
    println!(
        "clean 3-node loopback pointer: sent={sent} frames={frames} elapsed={:.2}s",
        elapsed.as_secs_f64()
    );
}

#[test]
fn weak_network_three_percent_loss_with_tail_has_low_p99_and_no_key_loss() {
    const EVENTS: u64 = 400;
    let epoch = 7u64;
    let mut seed = 0x5eed_1234u32;
    let mut next_random = || {
        seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        seed >> 8
    };
    #[derive(Clone)]
    enum Delivery {
        Lane1(u64, Vec<InputEvent>),
        Tail(lw::DiscreteTailEntry),
    }
    let mut arrivals: Vec<(f64, Delivery)> = Vec::new();
    let mut tail = lw::UnackedDiscreteTail::new();
    let mut dropped = 0usize;
    for seq in 1..=EVENTS {
        let event = InputEvent {
            kind: 1,
            code: 30,
            value: if seq % 2 == 1 { 1 } else { 0 },
        };
        let events = vec![event, lw::SYN_REPORT_EVENT];
        assert!(tail.push_if_eligible(seq, &events));
        let send_ms = seq as f64 * 10.0;
        let jitter = f64::from(next_random() % 21);
        if next_random() % 100 < 3 {
            dropped = dropped.saturating_add(1);
            let tail_delay = 6.0 + f64::from(next_random() % 21);
            arrivals.push((
                send_ms + tail_delay,
                Delivery::Tail(lw::DiscreteTailEntry {
                    discrete_seq: seq,
                    event,
                }),
            ));
        } else {
            arrivals.push((send_ms + jitter, Delivery::Lane1(seq, events.clone())));
        }
        // Reordered duplicate injection should be ignored by the receiver.
        if seq % 13 == 0 {
            arrivals.push((
                send_ms + 15.0 + f64::from(next_random() % 20),
                Delivery::Lane1(seq, events),
            ));
        }
    }
    assert!((5..=20).contains(&dropped), "3% loss count={dropped}");
    arrivals.sort_by(|left, right| {
        left.0
            .partial_cmp(&right.0)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    let mut reordered = false;
    let mut buffer = lw::DiscreteReorderBuffer::new();
    buffer.start_epoch(epoch);
    let mut applied = Vec::new();
    let mut latencies = Vec::new();
    let mut key_down = false;
    let mut downs = 0usize;
    let mut ups = 0usize;
    for (arrival_ms, delivery) in arrivals {
        match delivery {
            Delivery::Lane1(seq, events) => {
                if buffer.next_expected() > seq {
                    // Duplicate after application: must not reapply.
                    assert_eq!(
                        buffer.receive_lane1(epoch, seq, events).expect("lane1"),
                        lw::DiscreteReceive::Duplicate
                    );
                    continue;
                }
                let expected = buffer.next_expected();
                if seq != expected {
                    reordered = true;
                }
                let _ = buffer
                    .receive_lane1(epoch, seq, events)
                    .expect("lane1 receive");
            }
            Delivery::Tail(entry) => {
                let _ = buffer.receive_tail(epoch, &[entry]).expect("tail receive");
            }
        }
        let applied_now = buffer.drain_ready(|seq, events| {
            assert_eq!(seq, applied.len() as u64 + 1, "strict order");
            applied.push(seq);
            for event in events {
                if event.kind == 1 {
                    if event.value == 1 {
                        assert!(!key_down, "duplicate key down");
                        key_down = true;
                        downs = downs.saturating_add(1);
                    } else {
                        assert!(key_down, "release without press");
                        key_down = false;
                        ups = ups.saturating_add(1);
                    }
                }
            }
            let sent_ms = seq as f64 * 10.0;
            latencies.push((arrival_ms - sent_ms).max(0.0));
            true
        });
        if applied_now.is_empty() {
            continue;
        }
    }
    assert_eq!(applied.len() as u64, EVENTS, "no lost key frames");
    assert_eq!(downs, 200);
    assert_eq!(ups, 200);
    assert!(!key_down, "stuck key after final release");
    assert!(reordered, "jitter must exercise reorder buffering");
    latencies.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let index = (latencies.len().saturating_sub(1)) * 99 / 100;
    let p99 = latencies.get(index).copied().unwrap_or(0.0);
    assert!(p99 < 35.0, "tail-protected key p99={p99}ms");
    println!(
        "weak-network 3% loss + 20ms jitter: events={} lost_lane1={} p99={p99:.2}ms downs={downs} ups={ups}",
        applied.len(),
        dropped
    );
}

async fn wait_incoming_bulk(
    events: &mut mpsc::Receiver<MeshEvent>,
    lane: u8,
) -> (limina_proto::PeerId, [u8; 16], Vec<u8>, BulkStream) {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            match events.recv().await.expect("mesh events closed") {
                MeshEvent::IncomingBulk {
                    peer,
                    lane: got,
                    offer_id,
                    meta,
                    stream,
                    ..
                } if got == lane => {
                    return (peer, offer_id, meta, stream);
                }
                _ => {}
            }
        }
    })
    .await
    .expect("incoming bulk timed out")
}

#[tokio::test]
async fn lane4_bulk_stream_does_not_block_priority_input_on_loopback() {
    lane4_concurrent_input(64 * 1024 * 1024).await;
}

#[tokio::test]
#[ignore = "500 MiB loopback soak; run with --ignored"]
async fn lane4_bulk_stream_500_mib_does_not_block_priority_input() {
    lane4_concurrent_input(500 * 1024 * 1024).await;
}

async fn lane4_concurrent_input(total_bytes: usize) {
    let mut nodes = start_nodes(2).await;
    let a_peer = nodes.first().expect("a").handle.local();
    let b_peer = nodes.get(1).expect("b").handle.local();
    {
        let (a, b) = nodes.split_at_mut(1);
        let a_node = a.first_mut().expect("a");
        let b_node = b.first_mut().expect("b");
        assert!(wait_connected(&mut a_node.events, b_peer).await);
        assert!(wait_connected(&mut b_node.events, a_peer).await);
    }
    let a_mesh = nodes.first().expect("a").handle.clone();
    let mut b_events = nodes.pop().expect("b").events;
    let offer_id = [0xa1; 16];
    let header = lw::BulkFetchHeader {
        offer_id,
        mode: lw::BulkFetchMode::FileRange {
            file_index: 0,
            start_offset: 0,
        },
    };
    let meta = header.encode_meta().expect("meta");
    let a_stream = a_mesh
        .open_bulk_stream(b_peer, 4, meta)
        .await
        .expect("open lane 4");
    let (_peer, _offer, _meta, b_stream) = wait_incoming_bulk(&mut b_events, 4).await;
    let writer = tokio::spawn(async move {
        let block = vec![0x5a; 64 * 1024];
        let chunks = total_bytes / block.len();
        for _ in 0..chunks {
            a_stream.write_all(&block).await.expect("bulk write");
        }
        a_stream.finish_send().await.expect("finish bulk");
        a_stream
    });
    let reader = tokio::spawn(async move {
        let mut buffer = vec![0u8; 64 * 1024];
        let mut received = 0usize;
        while let Some(read) = b_stream.read(&mut buffer).await.expect("bulk read") {
            received = received.saturating_add(read);
            if received >= total_bytes {
                break;
            }
        }
        received
    });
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
                        epoch: 11,
                        seq,
                        events: vec![
                            InputEvent {
                                kind: 1,
                                code: 30,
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
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    });
    let mut keys = 0usize;
    let mut latencies = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(30);
    while keys < 100 {
        let remaining = deadline.saturating_duration_since(Instant::now());
        match tokio::time::timeout(remaining, b_events.recv()).await {
            Ok(Some(MeshEvent::Message {
                message: MeshMessage::Input { seq, events, .. },
                ..
            })) if (1..=100).contains(&seq) => {
                for event in events {
                    if event.kind == 1 && event.code == 30 {
                        keys = keys.saturating_add(1);
                    }
                }
                if let Some(sent) = sent_at.lock().expect("sent map").remove(&seq) {
                    latencies.push(sent.elapsed().as_millis() as f64);
                }
            }
            Ok(Some(_)) => {}
            Ok(None) => break,
            Err(_) => break,
        }
    }
    sender.await.expect("sender");
    let writer = writer.await.expect("writer");
    let received = reader.await.expect("reader");
    drop(writer);
    assert_eq!(received, total_bytes, "lane 4 transfer truncated");
    assert_eq!(keys, 100, "priority input lost during bulk transfer");
    latencies.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let p99 = latencies
        .get((latencies.len().saturating_sub(1)) * 99 / 100)
        .copied()
        .unwrap_or(0.0);
    assert!(p99 < 500.0, "input latency under bulk load p99={p99}ms");
    println!(
        "lane4 loopback concurrent: transferred={}MiB keys={} p99={p99:.2}ms",
        total_bytes / (1024 * 1024),
        keys
    );
}
