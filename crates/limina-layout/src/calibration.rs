//! Physical seam calibration.
//!
//! Wire types live in `limina-proto` because topology snapshots carry them.
//! This module is the layout-side entry point for the pure geometry API.
pub use limina_proto::{
    CalibrationError, GeometryFingerprint, OutputFingerprint, SeamCalibration, SeamEnd, SeamKey,
};
