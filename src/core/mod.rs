pub mod config;
pub mod embedding;
pub mod endpoint;
pub mod frame;
pub mod header;
pub mod header_config;
pub mod message;
pub(crate) mod peer_fields;
pub(crate) mod presentation;
pub mod protocol;
pub mod request_id;
pub mod selector;
pub mod submission;

pub const MAX_REQUEST_BYTES: usize = 1024 * 1024;
pub const MAX_REPLY_BYTES: usize = 8 * 1024 * 1024;
pub const TARGET_SLOT_LIMIT: std::time::Duration = std::time::Duration::from_secs(5);

pub(crate) const CALL_LIMIT: std::time::Duration = std::time::Duration::from_secs(35);
