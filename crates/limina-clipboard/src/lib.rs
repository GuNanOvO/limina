//! Shared clipboard classification, fingerprint, focus, IPC, and filesystem helpers.

#![deny(
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::string_slice,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_possible_wrap,
    clippy::wildcard_enum_match_arm,
    clippy::multiple_unsafe_ops_per_block,
    clippy::allow_attributes,
    clippy::allow_attributes_without_reason
)]

pub mod cache;
pub mod direct_export;
pub mod direct_file;
pub mod file_transfer;
pub mod formats;
pub mod fs_safe;
pub mod ipc_client;
pub mod loop_guard;
pub mod pending;
pub mod policy;
pub mod sync_engine;
