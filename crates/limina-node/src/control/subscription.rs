use super::*;

use crate::bulk::ClipboardGateState;
use limina_ipc::{BoundedLine, ClipboardEvent, MAX_CONTROL_LINE_BYTES, read_bounded_line};
use tokio::io::AsyncBufRead;

pub(super) async fn read_discarded_line<R>(
    reader: &mut R,
    discard: &mut String,
) -> io::Result<usize>
where
    R: AsyncBufRead + Unpin,
{
    discard.clear();
    match read_bounded_line(reader, discard, MAX_CONTROL_LINE_BYTES).await? {
        BoundedLine::Eof => Ok(0),
        BoundedLine::Line(bytes) => Ok(bytes),
        BoundedLine::TooLarge => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "control line too large",
        )),
    }
}

pub(super) async fn status_subscription(
    mut connection: ControlConnection,
    status: Arc<StatusFeed>,
) -> io::Result<()> {
    let mut rx = status.subscribe();
    let current = status.snapshot();
    connection
        .write_json_line(&Reply::ok("status subscribed", Some(current)))
        .await?;
    let (mut reader, mut write) = connection.into_split();
    let mut discard = String::new();
    loop {
        tokio::select! {
            changed = rx.changed() => {
                match changed {
                    Ok(()) => {
                        let snapshot = rx.borrow_and_update().clone();
                        write.write_json_line(&snapshot).await?;
                    }
                    Err(_) => return Ok(()),
                }
            }
            line = read_discarded_line(&mut reader, &mut discard) => {
                if line? == 0 {
                    return Ok(());
                }
            }
        }
    }
}

pub(super) async fn direct_file_subscription(
    mut connection: ControlConnection,
    reply: Reply,
    mut events: mpsc::Receiver<DirectFileEvent>,
    _guard: crate::direct_send::SenderSubscriptionGuard,
    shutdown: Arc<std::sync::atomic::AtomicBool>,
) -> io::Result<()> {
    connection.write_json_line(&reply).await?;
    let (mut reader, mut write) = connection.into_split();
    let mut discard = String::new();
    let mut shutdown_tick = tokio::time::interval(Duration::from_millis(50));
    shutdown_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            biased;
            event = events.recv() => match event {
                Some(event) => write.write_json_line(&event).await?,
                None => return Ok(()),
            },
            _ = shutdown_tick.tick() => {
                if shutdown.load(std::sync::atomic::Ordering::Acquire) {
                    let _ = write.write_json_line(&DirectFileEvent::Shutdown).await;
                    return Ok(());
                }
            }
            line = read_discarded_line(&mut reader, &mut discard) => {
                if line? == 0 {
                    return Ok(());
                }
            }
        }
    }
}

fn receive_event_offer_id(event: &DirectFileReceiveEvent) -> Option<[u8; 16]> {
    match event {
        DirectFileReceiveEvent::Offer { offer } => Some(offer.offer_id),
        DirectFileReceiveEvent::DownloadGranted { offer } => Some(offer.offer_id),
        DirectFileReceiveEvent::Revoke { offer_id } => Some(*offer_id),
        DirectFileReceiveEvent::Shutdown => None,
    }
}

pub(super) async fn direct_file_receive_subscription(
    mut connection: ControlConnection,
    reply: Reply,
    mut events: broadcast::Receiver<DirectFileReceiveEvent>,
    replay: Vec<DirectFileReceiveEvent>,
    shutdown: Arc<std::sync::atomic::AtomicBool>,
) -> io::Result<()> {
    connection.write_json_line(&reply).await?;
    for event in &replay {
        connection.write_json_line(event).await?;
    }
    let (mut reader, mut write) = connection.into_split();
    let mut replayed = replay;
    let mut discard = String::new();
    let mut shutdown_tick = tokio::time::interval(Duration::from_millis(50));
    shutdown_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            biased;
            event = events.recv() => match event {
                Ok(event) => {
                    if let Some(index) = replayed.iter().position(|seen| seen == &event) {
                        replayed.remove(index);
                    } else {
                        write.write_json_line(&event).await?;
                    }
                    if let Some(offer_id) = receive_event_offer_id(&event) {
                        replayed.retain(|seen| {
                            receive_event_offer_id(seen) != Some(offer_id)
                        });
                    }
                }
                Err(broadcast::error::RecvError::Lagged(skipped)) => {
                    tracing::warn!(skipped, "direct file receive subscriber lagged");
                }
                Err(broadcast::error::RecvError::Closed) => return Ok(()),
            },
            _ = shutdown_tick.tick() => {
                if shutdown.load(std::sync::atomic::Ordering::Acquire) {
                    let _ = write.write_json_line(&DirectFileReceiveEvent::Shutdown).await;
                    return Ok(());
                }
            }
            line = read_discarded_line(&mut reader, &mut discard) => {
                if line? == 0 {
                    return Ok(());
                }
            }
        }
    }
}

pub(super) async fn clipboard_subscription(
    mut connection: ControlConnection,
    mut gate: tokio::sync::watch::Receiver<ClipboardGateState>,
    clipboard_events: tokio::sync::broadcast::Sender<ClipboardEvent>,
    bulk: Arc<crate::bulk::BulkCoordinator>,
    shutdown: Arc<std::sync::atomic::AtomicBool>,
) -> io::Result<()> {
    let mut bulk_rx = bulk.subscribe();
    let mut event_rx = clipboard_events.subscribe();
    connection
        .write_json_line(&Reply::ok("clipboard subscribed", None))
        .await?;
    let (mut reader, mut write) = connection.into_split();
    let mut discard = String::new();
    let mut shutdown_tick = tokio::time::interval(Duration::from_millis(50));
    shutdown_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            biased;
            changed = gate.changed() => {
                match changed {
                    Ok(()) => {
                        let state = *gate.borrow();
                        if !state.open {
                            while bulk_rx.try_recv().is_ok() {}
                            bulk.abort_all(limina_mesh::CLOSE_GATE_CLOSED);
                        }
                    }
                    Err(_) => return Ok(()),
                }
            }
            _ = shutdown_tick.tick() => {
                if shutdown.load(std::sync::atomic::Ordering::Acquire) {
                    let _ = write.write_json_line(&ClipboardEvent::Shutdown).await;
                    return Ok(());
                }
            }
            notice = bulk_rx.recv() => {
                let gate_open = gate.borrow().open;
                match notice {
                    Ok(notice) if gate_open => {
                        write
                            .write_json_line(&ClipboardEvent::BulkServeRequest {
                                transfer_id: notice.transfer_id,
                                peer_id: notice.peer_id,
                                offer_id: notice.offer_id,
                                lane: notice.lane,
                                meta_cbor: notice.meta_cbor,
                                lz4_allowed: notice.lz4_allowed,
                            })
                            .await?;
                    }
                    Err(broadcast::error::RecvError::Lagged(skipped)) => {
                        tracing::warn!(skipped, "bulk serve subscriber lagged");
                    }
                    Err(broadcast::error::RecvError::Closed) => return Ok(()),
                    Ok(_) => {}
                }
            }
            event = event_rx.recv() => {
                let gate_open = gate.borrow().open;
                match event {
                    Ok(event) if gate_open => {
                        write.write_json_line(&event).await?;
                    }
                    Err(broadcast::error::RecvError::Lagged(skipped)) => {
                        tracing::warn!(skipped, "clipboard subscriber lagged");
                    }
                    Err(broadcast::error::RecvError::Closed) => return Ok(()),
                    Ok(_) => {}
                }
            }
            line = read_discarded_line(&mut reader, &mut discard) => {
                // Subscription connections are push-only after the ack; drain
                // any stale command and exit on EOF.
                if line? == 0 {
                    return Ok(());
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        clipboard_subscription, direct_file_receive_subscription, direct_file_subscription,
        read_discarded_line,
    };
    use crate::bulk::ClipboardGateState;
    use limina_proto::PeerId;
    use std::sync::Arc;
    use std::time::Duration;
    use tokio::io::{AsyncWriteExt, BufReader};

    #[tokio::test]
    async fn discarded_subscription_lines_clear_the_previous_buffer() {
        let (mut writer, reader) = tokio::io::duplex(64);
        writer
            .write_all(b"first-stale-line\nsecond-line\n")
            .await
            .expect("write subscription input");
        drop(writer);
        let mut reader = BufReader::new(reader);
        let mut discard = "already huge stale command data".to_owned();

        assert_eq!(
            read_discarded_line(&mut reader, &mut discard)
                .await
                .expect("first line"),
            17
        );
        assert_eq!(discard, "first-stale-line\n");
        assert_eq!(
            read_discarded_line(&mut reader, &mut discard)
                .await
                .expect("second line"),
            12
        );
        assert_eq!(discard, "second-line\n");
    }

    #[tokio::test]
    async fn clipboard_subscription_forwards_bulk_serve_requests() {
        use limina_ipc::ClipboardEvent;
        let dir = tempfile::tempdir().expect("tempdir");
        let socket = crate::control::test_control_path(dir.path());
        let mut listener = crate::control::bind_test_control(&socket)
            .await
            .expect("bind control");
        let client = crate::control::connect_test_control(&socket)
            .await
            .expect("connect control");
        let connection = listener.accept().await.expect("accept control");
        let (_gate_tx, gate_rx) = tokio::sync::watch::channel(ClipboardGateState::opened());
        let bulk = Arc::new(crate::bulk::BulkCoordinator::new(None));
        let (clipboard_events, _) = tokio::sync::broadcast::channel(8);
        let task = tokio::spawn(clipboard_subscription(
            connection,
            gate_rx,
            clipboard_events,
            bulk.clone(),
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
        ));
        let mut client = client;
        let mut ack = String::new();
        assert!(client.read_line(&mut ack).await.expect("read ack") > 0);
        bulk.publish_test_notice(crate::bulk::BulkServeNotice {
            transfer_id: [0x11; 16],
            peer_id: PeerId([0x22; 16]),
            offer_id: [0x33; 16],
            lane: 4,
            meta_cbor: vec![0xaa, 0xbb],
            lz4_allowed: true,
        });
        let mut line = String::new();
        assert!(client.read_line(&mut line).await.expect("event line") > 0);
        let event: ClipboardEvent = serde_json::from_str(line.trim()).expect("event json");
        assert!(matches!(
            event,
            ClipboardEvent::BulkServeRequest {
                transfer_id,
                offer_id,
                lane: 4,
                lz4_allowed,
                ..
            } if transfer_id == [0x11; 16] && offer_id == [0x33; 16] && lz4_allowed
        ));
        task.abort();
    }

    #[tokio::test]
    async fn clipboard_subscription_emits_shutdown_event() {
        use limina_ipc::ClipboardEvent;
        use std::sync::atomic::{AtomicBool, Ordering};
        let dir = tempfile::tempdir().expect("tempdir");
        let socket = crate::control::test_control_path(dir.path());
        let mut listener = crate::control::bind_test_control(&socket)
            .await
            .expect("bind control");
        let client = crate::control::connect_test_control(&socket)
            .await
            .expect("connect control");
        let connection = listener.accept().await.expect("accept control");
        let (_gate_tx, gate_rx) = tokio::sync::watch::channel(ClipboardGateState::opened());
        let bulk = Arc::new(crate::bulk::BulkCoordinator::new(None));
        let shutdown = Arc::new(AtomicBool::new(false));
        let (clipboard_events, _) = tokio::sync::broadcast::channel(8);
        let task = tokio::spawn(clipboard_subscription(
            connection,
            gate_rx,
            clipboard_events,
            bulk,
            shutdown.clone(),
        ));
        let mut client = client;
        let mut ack = String::new();
        assert!(client.read_line(&mut ack).await.expect("read ack") > 0);
        shutdown.store(true, Ordering::Release);
        let mut line = String::new();
        tokio::time::timeout(Duration::from_secs(2), client.read_line(&mut line))
            .await
            .expect("shutdown event timeout")
            .expect("shutdown line");
        let event: ClipboardEvent = serde_json::from_str(line.trim()).expect("event json");
        assert_eq!(event, ClipboardEvent::Shutdown);
        task.await
            .expect("subscription task")
            .expect("subscription result");
    }

    async fn connected_control() -> (
        tempfile::TempDir,
        limina_ipc::ControlClient,
        limina_ipc::ControlConnection,
    ) {
        let dir = tempfile::tempdir().expect("tempdir");
        let socket = crate::control::test_control_path(dir.path());
        let mut listener = crate::control::bind_test_control(&socket)
            .await
            .expect("bind control");
        let client = crate::control::connect_test_control(&socket)
            .await
            .expect("connect control");
        let connection = listener.accept().await.expect("accept control");
        (dir, client, connection)
    }

    #[tokio::test]
    async fn direct_file_subscription_streams_decision_and_cleans_up_on_eof() {
        use limina_ipc::DirectFileEvent;
        use limina_proto::FileOfferSummary;

        let (_dir, mut client, connection) = connected_control().await;
        let local = PeerId([0x11; 16]);
        let peer = PeerId([0x22; 16]);
        let offer_id = [0x33; 16];
        let status = Arc::new(crate::status_feed::StatusFeed::new(
            limina_ipc::Status::default(),
        ));
        let bulk = Arc::new(crate::bulk::BulkCoordinator::new(None));
        let direct = crate::direct_send::DirectSendCoordinator::new(local, None, status, bulk);
        let (events_tx, events_rx) = tokio::sync::mpsc::channel(4);
        direct
            .start_sender(
                peer,
                offer_id,
                FileOfferSummary {
                    entries: 1,
                    total_bytes: 5,
                    skipped_symlinks: 0,
                    preview_names: Vec::new(),
                },
                events_tx,
            )
            .await
            .expect("start sender");
        let guard = direct.sender_guard(offer_id);
        let shutdown = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let task = tokio::spawn(direct_file_subscription(
            connection,
            limina_ipc::Reply::ok("direct file offer subscribed", None),
            events_rx,
            guard,
            shutdown,
        ));
        let mut ack = String::new();
        assert!(client.read_line(&mut ack).await.expect("read ack") > 0);
        let ack: limina_ipc::Reply = serde_json::from_str(ack.trim()).expect("ack json");
        assert!(ack.ok);
        direct
            .handle_decision(
                peer,
                limina_proto::DirectFileDecision {
                    offer_id,
                    accepted: true,
                    reason: None,
                },
            )
            .await;
        let mut line = String::new();
        assert!(
            tokio::time::timeout(Duration::from_secs(2), client.read_line(&mut line))
                .await
                .expect("decision line timeout")
                .expect("decision line")
                > 0
        );
        let event: DirectFileEvent = serde_json::from_str(line.trim()).expect("decision json");
        assert!(matches!(
            event,
            DirectFileEvent::Decision {
                offer_id: got,
                accepted: true,
                ..
            } if got == offer_id
        ));
        assert!(direct.is_outgoing_target(peer, offer_id));
        drop(client);
        task.await
            .expect("subscription task")
            .expect("subscription result");
        assert!(
            !direct.is_outgoing_target(peer, offer_id),
            "EOF must drop the sender guard and unregister the offer"
        );
    }

    #[tokio::test]
    async fn direct_file_receive_subscription_streams_offer_and_revoke() {
        use limina_ipc::DirectFileReceiveEvent;
        use limina_proto::{DirectFileOffer, FileOfferSummary};

        let (_dir, mut client, connection) = connected_control().await;
        let local = PeerId([0x11; 16]);
        let peer = PeerId([0x22; 16]);
        let offer_id = [0x44; 16];
        let status = Arc::new(crate::status_feed::StatusFeed::new(
            limina_ipc::Status::default(),
        ));
        let bulk = Arc::new(crate::bulk::BulkCoordinator::new(None));
        let direct = crate::direct_send::DirectSendCoordinator::new(local, None, status, bulk);
        let events = direct.subscribe_receive();
        let shutdown = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let task = tokio::spawn(direct_file_receive_subscription(
            connection,
            limina_ipc::Reply::ok("direct file receive subscribed", None),
            events,
            Vec::new(),
            shutdown,
        ));
        let mut ack = String::new();
        assert!(client.read_line(&mut ack).await.expect("read ack") > 0);
        let ack: limina_ipc::Reply = serde_json::from_str(ack.trim()).expect("ack json");
        assert!(ack.ok);
        direct
            .handle_offer(
                peer,
                DirectFileOffer {
                    offer_id,
                    origin: peer,
                    file_summary: FileOfferSummary {
                        entries: 1,
                        total_bytes: 7,
                        skipped_symlinks: 0,
                        preview_names: vec!["a.bin".to_owned()],
                    },
                },
                "desk".to_owned(),
                true,
                false,
            )
            .await;
        let mut line = String::new();
        assert!(client.read_line(&mut line).await.expect("offer line") > 0);
        let event: DirectFileReceiveEvent = serde_json::from_str(line.trim()).expect("offer json");
        assert!(matches!(
            event,
            DirectFileReceiveEvent::Offer { offer } if offer.offer_id == offer_id
        ));
        direct
            .respond_offer(offer_id, false, Some("declined".to_owned()), true)
            .await
            .expect("decline direct offer");
        line.clear();
        assert!(
            tokio::time::timeout(Duration::from_secs(2), client.read_line(&mut line))
                .await
                .expect("revoke line timeout")
                .expect("revoke line")
                > 0
        );
        let event: DirectFileReceiveEvent = serde_json::from_str(line.trim()).expect("revoke json");
        assert!(matches!(
            event,
            DirectFileReceiveEvent::Revoke { offer_id: got } if got == offer_id
        ));
        drop(client);
        task.await
            .expect("subscription task")
            .expect("subscription result");
    }

    #[tokio::test]
    async fn direct_file_receive_subscription_writes_replay_before_live_events() {
        use limina_ipc::{DirectFileReceiveEvent, PendingDirectOffer};

        let (_dir, mut client, connection) = connected_control().await;
        let offer = PendingDirectOffer {
            offer_id: [0x45; 16],
            peer_id: PeerId([0x22; 16]),
            peer_name: "desk".to_owned(),
            entries: 1,
            total_bytes: 5,
            skipped_symlinks: 0,
            names: vec!["a.bin".to_owned()],
        };
        let replay = vec![
            DirectFileReceiveEvent::Offer {
                offer: offer.clone(),
            },
            DirectFileReceiveEvent::DownloadGranted {
                offer: offer.clone(),
            },
        ];
        let (events_tx, events) = tokio::sync::broadcast::channel(4);
        let shutdown = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let task = tokio::spawn(direct_file_receive_subscription(
            connection,
            limina_ipc::Reply::ok("direct file receive subscribed", None),
            events,
            replay,
            shutdown,
        ));
        let mut line = String::new();
        assert!(client.read_line(&mut line).await.expect("ack") > 0);
        let ack: limina_ipc::Reply = serde_json::from_str(line.trim()).expect("ack json");
        assert!(ack.ok);
        line.clear();
        assert!(client.read_line(&mut line).await.expect("replay offer") > 0);
        let event: DirectFileReceiveEvent =
            serde_json::from_str(line.trim()).expect("replay offer json");
        assert!(matches!(
            event,
            DirectFileReceiveEvent::Offer { offer: got } if got.offer_id == offer.offer_id
        ));
        line.clear();
        assert!(client.read_line(&mut line).await.expect("replay grant") > 0);
        let event: DirectFileReceiveEvent =
            serde_json::from_str(line.trim()).expect("replay grant json");
        assert!(matches!(
            event,
            DirectFileReceiveEvent::DownloadGranted { offer: got }
                if got.offer_id == offer.offer_id
        ));
        events_tx
            .send(DirectFileReceiveEvent::Revoke {
                offer_id: offer.offer_id,
            })
            .expect("broadcast revoke");
        line.clear();
        assert!(client.read_line(&mut line).await.expect("live revoke") > 0);
        let event: DirectFileReceiveEvent =
            serde_json::from_str(line.trim()).expect("live revoke json");
        assert!(matches!(
            event,
            DirectFileReceiveEvent::Revoke { offer_id } if offer_id == offer.offer_id
        ));
        events_tx
            .send(DirectFileReceiveEvent::Offer {
                offer: offer.clone(),
            })
            .expect("broadcast replacement offer");
        line.clear();
        assert!(
            tokio::time::timeout(Duration::from_secs(2), client.read_line(&mut line))
                .await
                .expect("replacement offer timeout")
                .expect("replacement offer line")
                > 0
        );
        let event: DirectFileReceiveEvent =
            serde_json::from_str(line.trim()).expect("replacement offer json");
        assert!(
            matches!(
                event,
                DirectFileReceiveEvent::Offer { offer: got } if got.offer_id == offer.offer_id
            ),
            "stale replay must not swallow a new offer with the same id and summary"
        );
        drop(client);
        task.await
            .expect("subscription task")
            .expect("subscription result");
    }
}
