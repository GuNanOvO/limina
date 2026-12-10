//! Headless backend: wait for SIGTERM/Ctrl-C without opening D-Bus or X11.

pub async fn run() -> std::io::Result<()> {
    crate::shutdown_signal().await
}
