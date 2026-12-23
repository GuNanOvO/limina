use super::*;

use crate::bulk::ClipboardGateState;
use limina_ipc::{BoundedLine, MAX_CONTROL_LINE_BYTES, read_bounded_line};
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
    let current = rx.borrow_and_update().clone();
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

pub(super) async fn clipboard_subscription(
    mut connection: ControlConnection,
    clipboard_tx: broadcast::Sender<limina_proto::ClipboardMessage>,
    mut gate: tokio::sync::watch::Receiver<ClipboardGateState>,
    bulk: Arc<crate::bulk::BulkCoordinator>,
    shutdown: Arc<std::sync::atomic::AtomicBool>,
) -> io::Result<()> {
    let mut rx = clipboard_tx.subscribe();
    let mut bulk_rx = bulk.subscribe();
    connection
        .write_json_line(&Reply::ok("clipboard subscribed", None))
        .await?;
    let (mut reader, mut write) = connection.into_split();
    let mut pending_offers: std::collections::HashSet<[u8; 16]> = std::collections::HashSet::new();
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
                            // Drop every event already queued before the gate
                            // closed, then tell the bridge to abandon pending
                            // transfers.
                            while rx.try_recv().is_ok() {}
                            while bulk_rx.try_recv().is_ok() {}
                            let pending: Vec<[u8; 16]> = pending_offers.drain().collect();
                            for transfer_id in pending {
                                write
                                    .write_json_line(&ClipboardEvent::Legacy {
                                        message: limina_proto::ClipboardMessage::Cancel {
                                            transfer_id,
                                            reason: "clipboard gate closed".to_owned(),
                                        },
                                    })
                                    .await?;
                            }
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
            event = rx.recv() => {
                let gate_open = gate.borrow().open;
                match event {
                    Ok(message) if gate_open => {
                        match &message {
                            limina_proto::ClipboardMessage::Offer(offer) => {
                                if pending_offers.len() < 64 {
                                    pending_offers.insert(offer.transfer_id);
                                }
                            }
                            limina_proto::ClipboardMessage::Complete { transfer_id }
                            | limina_proto::ClipboardMessage::Cancel { transfer_id, .. } => {
                                pending_offers.remove(transfer_id);
                            }
                            limina_proto::ClipboardMessage::Chunk(_) => {}
                        }
                        write
                            .write_json_line(&ClipboardEvent::Legacy { message })
                            .await?;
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
    use super::{clipboard_subscription, read_discarded_line};
    use crate::bulk::ClipboardGateState;
    use limina_proto::{ClipboardMessage, ClipboardOffer, PeerId};
    use std::sync::Arc;
    use std::time::Duration;
    use tokio::io::{AsyncWriteExt, BufReader};

    #[tokio::test]
    async fn clipboard_subscription_purges_queued_complete_on_gate_close() {
        let dir = tempfile::tempdir().expect("tempdir");
        let socket = crate::control::test_control_path(dir.path());
        let mut listener = crate::control::bind_test_control(&socket)
            .await
            .expect("bind control");
        let client = crate::control::connect_test_control(&socket)
            .await
            .expect("connect control");
        let connection = listener.accept().await.expect("accept control");
        let (tx, _rx) = tokio::sync::broadcast::channel::<ClipboardMessage>(16);
        let (gate_tx, gate_rx) = tokio::sync::watch::channel(ClipboardGateState::opened());
        let bulk = Arc::new(crate::bulk::BulkCoordinator::new(None));
        let task = tokio::spawn(clipboard_subscription(
            connection,
            tx.clone(),
            gate_rx,
            bulk,
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
        ));
        let mut client = client;
        let mut ack = String::new();
        assert!(client.read_line(&mut ack).await.expect("read ack") > 0);
        assert!(ack.contains("clipboard subscribed"));
        let id = [0x5a; 16];
        tx.send(ClipboardMessage::Offer(ClipboardOffer {
            transfer_id: id,
            origin: PeerId([2; 16]),
            kind: limina_proto::ClipboardKind::Text,
            mime: "text/plain".to_owned(),
            mimes: vec!["text/plain".to_owned()],
            total: 4,
            sha256: [3; 32],
            files: Vec::new(),
        }))
        .expect("broadcast offer");
        let mut line = String::new();
        assert!(client.read_line(&mut line).await.expect("offer line") > 0);
        let offer: limina_ipc::ClipboardEvent =
            serde_json::from_str(line.trim()).expect("offer json");
        assert!(matches!(
            offer,
            limina_ipc::ClipboardEvent::Legacy {
                message: ClipboardMessage::Offer(_)
            }
        ));

        // Queue a Complete that would apply the payload, then close the gate
        // before the subscription writes it. The biased gate branch must
        // drain the queue and emit Cancel for the pending transfer.
        tx.send(ClipboardMessage::Complete { transfer_id: id })
            .expect("broadcast complete");
        gate_tx.send_modify(ClipboardGateState::close);
        let mut line = String::new();
        tokio::time::timeout(Duration::from_secs(1), client.read_line(&mut line))
            .await
            .expect("cancel timeout")
            .expect("cancel line");
        let event: limina_ipc::ClipboardEvent =
            serde_json::from_str(line.trim()).expect("event json");
        assert!(
            matches!(
                event,
                limina_ipc::ClipboardEvent::Legacy {
                    message: ClipboardMessage::Cancel { transfer_id, .. }
                } if transfer_id == id
            ),
            "expected Cancel after gate close"
        );
        task.abort();
    }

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
        let (tx, _rx) = tokio::sync::broadcast::channel::<ClipboardMessage>(16);
        let (_gate_tx, gate_rx) = tokio::sync::watch::channel(ClipboardGateState::opened());
        let bulk = Arc::new(crate::bulk::BulkCoordinator::new(None));
        let task = tokio::spawn(clipboard_subscription(
            connection,
            tx,
            gate_rx,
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
                ..
            } if transfer_id == [0x11; 16] && offer_id == [0x33; 16]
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
        let (tx, _rx) = tokio::sync::broadcast::channel::<ClipboardMessage>(16);
        let (_gate_tx, gate_rx) = tokio::sync::watch::channel(ClipboardGateState::opened());
        let bulk = Arc::new(crate::bulk::BulkCoordinator::new(None));
        let shutdown = Arc::new(AtomicBool::new(false));
        let task = tokio::spawn(clipboard_subscription(
            connection,
            tx,
            gate_rx,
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
}
