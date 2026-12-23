//! Shared helpers for the native media tools.

pub use hestia_webtransport::native::connect_paired as connect;

pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;
