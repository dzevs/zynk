pub mod frame;
pub mod request_id;

pub const MAX_REQUEST_BYTES: usize = 1024 * 1024;
pub const MAX_REPLY_BYTES: usize = 8 * 1024 * 1024;
pub const TARGET_SLOT_LIMIT: std::time::Duration = std::time::Duration::from_secs(5);
