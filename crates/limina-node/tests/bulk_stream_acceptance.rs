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
async fn lane4_file_range_stream_does_not_block_priority_input_on_loopback() {
    lane4_file_range_concurrent_input(64 * 1024 * 1024).await;
}

#[tokio::test]
#[ignore = "500 MiB loopback soak; run with --ignored"]
async fn lane4_bulk_stream_500_mib_does_not_block_priority_input() {
    lane4_file_range_concurrent_input(500 * 1024 * 1024).await;
}

async fn lane4_file_range_concurrent_input(total_bytes: usize) {
    const CHUNK_BYTES: usize = 64 * 1024;
    assert_eq!(total_bytes % CHUNK_BYTES, 0, "chunk-aligned test payload");
    let chunks = total_bytes / CHUNK_BYTES;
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
    let (_peer, incoming_offer, _incoming_meta, b_stream) =
        wait_incoming_bulk(&mut b_events, 4).await;
    assert_eq!(incoming_offer, offer_id);
    let block = vec![0x5a; CHUNK_BYTES];
    let mut hasher = lw::StreamHasher::new(total_bytes as u64);
    for _ in 0..chunks {
        hasher.update(&block).expect("hash source");
    }
    let digest = hasher.finalize();
    let writer = tokio::spawn(async move {
        let reply = lw::encode_bulk_reply(
            &lw::BulkFetchReply::Ok {
                total_bytes: total_bytes as u64,
            },
            &header,
        )
        .expect("bulk reply");
        b_stream.write_all(&reply).await.expect("reply write");
        for index in 0..chunks {
            let final_chunk = index + 1 == chunks;
            let chunk = lw::FileRangeChunk::from_data(
                &block,
                final_chunk,
                final_chunk.then_some(digest),
                false,
            )
            .expect("file range chunk");
            let frame = lw::encode_file_range_chunk(&chunk).expect("encode chunk");
            b_stream.write_all(&frame).await.expect("chunk write");
        }
        b_stream.finish_send().await.expect("finish bulk");
        b_stream
    });
    let reader = tokio::spawn(async move {
        let mut length = [0u8; 2];
        a_stream
            .read_exact(&mut length)
            .await
            .expect("reply length");
        let reply_len = usize::from(u16::from_be_bytes(length));
        let mut reply_frame = vec![0u8; 2 + reply_len];
        let prefix = reply_frame.get_mut(..2).expect("reply prefix");
        prefix.copy_from_slice(&length);
        let body = reply_frame.get_mut(2..).expect("reply body");
        a_stream.read_exact(body).await.expect("reply body");
        let (reply, rest) =
            lw::decode_bulk_reply(&reply_frame, &header).expect("decode bulk reply");
        assert!(rest.is_empty(), "reply frame trailing bytes");
        let reply_total = if let lw::BulkFetchReply::Ok { total_bytes } = reply {
            total_bytes
        } else {
            0
        };
        assert_ne!(reply_total, 0, "expected BulkFetchReply::Ok");
        assert_eq!(reply_total, total_bytes as u64);
        let mut hasher = lw::StreamHasher::new(reply_total);
        let mut received = 0usize;
        let mut chunks_read = 0usize;
        loop {
            let mut head = [0u8; 9];
            a_stream.read_exact(&mut head).await.expect("chunk head");
            let payload_len =
                usize::try_from(u32::from_be_bytes([head[0], head[1], head[2], head[3]]))
                    .expect("payload length");
            let flags = head[4];
            let final_chunk = flags & 0x02 != 0;
            let extra = if final_chunk { 32 } else { 0 };
            let mut frame = vec![0u8; 9 + payload_len + extra];
            let frame_head = frame.get_mut(..9).expect("chunk frame head");
            frame_head.copy_from_slice(&head);
            let frame_body = frame.get_mut(9..).expect("chunk frame body");
            a_stream.read_exact(frame_body).await.expect("chunk body");
            let chunk = lw::decode_file_range_chunk(&frame).expect("decode file range chunk");
            assert!(!chunk.compressed, "test uses uncompressed chunks");
            assert_eq!(chunk.uncompressed_len as usize, CHUNK_BYTES);
            hasher.update(&chunk.payload).expect("hash received chunk");
            received = received.saturating_add(chunk.uncompressed_len as usize);
            chunks_read = chunks_read.saturating_add(1);
            if final_chunk {
                assert_eq!(chunk.digest, Some(digest), "final chunk digest");
                break;
            }
        }
        assert_eq!(received, reply_total as usize, "file range length");
        assert_eq!(chunks_read, chunks, "file range chunk count");
        (received, chunks_read)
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
    let (received, chunks_read) = reader.await.expect("reader");
    drop(writer);
    assert_eq!(received, total_bytes, "lane 4 transfer truncated");
    assert_eq!(chunks_read, chunks, "lane 4 chunk count");
    assert_eq!(keys, 100, "priority input lost during bulk transfer");
    latencies.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let p99 = latencies
        .get((latencies.len().saturating_sub(1)) * 99 / 100)
        .copied()
        .unwrap_or(0.0);
    assert!(p99 < 500.0, "input latency under bulk load p99={p99}ms");
    println!(
        "lane4 FileRange loopback concurrent: transferred={}MiB chunks={chunks_read} keys={} p99={p99:.2}ms",
        total_bytes / (1024 * 1024),
        keys
    );
}
