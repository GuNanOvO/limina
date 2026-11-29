use limina_core::{Role, SessionState};

#[tokio::main]
async fn main() -> limina_core::Result<()> {
    tracing::info!("liminad starting (skeleton)");
    let state = SessionState::new(Role::Controlling);
    tracing::debug!(?state, "initial session state");
    Ok(())
}
