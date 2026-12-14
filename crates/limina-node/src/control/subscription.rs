use super::*;

pub(super) async fn clipboard_subscription(
    mut connection: ControlConnection,
    clipboard_tx: broadcast::Sender<limina_proto::ClipboardMessage>,
) -> io::Result<()> {
    connection
        .write_json_line(&Reply::ok("clipboard subscribed", None))
        .await?;
    let (mut reader, mut write) = connection.into_split();
    let mut rx = clipboard_tx.subscribe();
    let mut discard = String::new();
    loop {
        tokio::select! {
            event = rx.recv() => {
                match event {
                    Ok(message) => {
                        write
                            .write_json_line(&ClipboardEvent { message })
                            .await?;
                    }
                    Err(broadcast::error::RecvError::Lagged(skipped)) => {
                        tracing::warn!(skipped, "clipboard subscriber lagged");
                    }
                    Err(broadcast::error::RecvError::Closed) => return Ok(()),
                }
            }
            line = reader.read_line(&mut discard) => {
                // Subscription connections are push-only after the ack; drain
                // any stale command and exit on EOF.
                if line? == 0 {
                    return Ok(());
                }
            }
        }
    }
}
