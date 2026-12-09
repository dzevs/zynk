#![cfg_attr(
    not(test),
    deny(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        clippy::unreachable
    )
)]

pub mod adapters;
pub mod authority;
pub mod bridge;
pub mod cli;
pub mod core;
pub mod service;
pub mod store;

#[cfg(test)]
mod test_support;
