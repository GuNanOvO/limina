use limina_core::SessionState;

#[tokio::main]
async fn main() -> limina_core::Result<()> {
    tracing::info!("liminad starting (skeleton)");
    let state = SessionState::new();
    tracing::debug!(?state, "initial session state");
    Ok(())
}
