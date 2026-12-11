
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HelperAction {
    Keep,
    Start(u32),
    Restart(u32),
    Stop,
}

pub fn reconcile(
    current: Option<u32>,
    alive: bool,
    active: Option<u32>,
    force: bool,
) -> HelperAction {
    match (current, active) {
        (None, None) => HelperAction::Stop,
        (None, Some(session)) => HelperAction::Start(session),
        (Some(_), None) => HelperAction::Stop,
        (Some(current), Some(session)) if !alive || current != session || force => {
            HelperAction::Restart(session)
        }
        (Some(_), Some(_)) => HelperAction::Keep,
    }
}

#[cfg(test)]
mod tests {
    use super::{HelperAction, reconcile};

    #[test]
    fn helper_crash_and_session_switch_restart_or_stop() {
        assert_eq!(
            reconcile(None, false, Some(2), false),
            HelperAction::Start(2)
        );
        assert_eq!(reconcile(Some(2), true, Some(2), false), HelperAction::Keep);
        assert_eq!(
            reconcile(Some(2), false, Some(2), false),
            HelperAction::Restart(2)
        );
        assert_eq!(
            reconcile(Some(2), true, Some(3), false),
            HelperAction::Restart(3)
        );
        assert_eq!(
            reconcile(Some(2), true, Some(2), true),
            HelperAction::Restart(2)
        );
        assert_eq!(reconcile(Some(2), true, None, false), HelperAction::Stop);
    }
}
