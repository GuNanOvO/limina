//! Windows helper entrypoint. The session backend lives in `windows.rs`.

pub(crate) fn run() -> Result<(), Box<dyn std::error::Error>> {
    crate::windows::run()
}
