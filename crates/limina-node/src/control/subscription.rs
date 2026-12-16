use super::*;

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
    let current = status.snapshot();
    connection
        .write_json_line(&Reply::ok("status subscribed", Some(current)))
        .await?;
    let (mut reader, mut write) = connection.into_split();
    let _ = rx.borrow_and_update();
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
    use super::read_discarded_line;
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
}
