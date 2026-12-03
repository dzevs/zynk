//! Shared wire protocol and presentation encoding code.

pub(crate) mod render_ansi;
mod version;
mod wire;

pub use wire::*;
