//! Shared placeholder implementation for platforms whose native backend has
//! not landed yet. It implements the public traits so platform modules can
//! compile and UI code can present a concrete "unsupported" error.

use std::io;

use limina_proto::InputEvent as WireEvent;

use crate::{DeviceInfo, HeldInput, InputBackend, InputCapture, InputInjector};

pub(crate) fn unsupported(platform: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        format!("{platform} input backend is not implemented yet"),
    )
}

pub struct Capture;

impl InputCapture for Capture {
    async fn next_event(&mut self) -> Option<WireEvent> {
        None
    }

    fn take_events(&mut self) -> Option<tokio::sync::mpsc::Receiver<WireEvent>> {
        None
    }

    fn is_paused(&self) -> bool {
        true
    }

    async fn pause(&mut self) -> io::Result<()> {
        Err(unsupported("native"))
    }

    async fn resume(&mut self) -> io::Result<()> {
        Err(unsupported("native"))
    }

    fn stop(&mut self) {}

    async fn stop_and_drain(&mut self) {}
}

#[derive(Debug, Default)]
pub struct Injector {
    held: HeldInput,
}

impl InputInjector for Injector {
    fn apply(&mut self, _events: &[WireEvent]) -> io::Result<()> {
        Err(unsupported("native"))
    }

    fn release_all(&mut self) -> io::Result<()> {
        Ok(())
    }

    fn held(&self) -> &HeldInput {
        &self.held
    }
}

/// Placeholder backend shared by the Windows and macOS skeletons.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Backend;

impl InputBackend for Backend {
    type Capture = Capture;
    type Injector = Injector;
    type Prepared = ();

    fn discover(&self) -> io::Result<Vec<DeviceInfo>> {
        Err(unsupported("native"))
    }

    fn prepare(&self, _devices: &[DeviceInfo]) -> io::Result<Self::Prepared> {
        Err(unsupported("native"))
    }

    async fn start_prepared(&self, _prepared: Self::Prepared) -> io::Result<Self::Capture> {
        Err(unsupported("native"))
    }

    fn injector(&self) -> io::Result<Self::Injector> {
        Err(unsupported("native"))
    }
}
