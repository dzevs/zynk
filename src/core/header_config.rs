//! Carried owner-authored message header options.
use serde::{Deserialize, Serialize};

/// Feature #107 (IM3, Q1/Q4): default content-width cap for the agent-visible message
/// header box (columns). The header truncates fields to fit within this cap.
pub const DEFAULT_HEADER_MAX_WIDTH: usize = 100;

/// Lower bound used by retained baseline layout characterization tests.
pub const MIN_HEADER_MAX_WIDTH: usize = 24;

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct HeaderConfig {
    pub style: HeaderStyle,
    pub fields: Vec<HeaderField>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HeaderStyle {
    #[default]
    Full,
    Compact,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HeaderField {
    To,
    Cwd,
    Type,
    Id,
    Conversation,
    Trace,
    Reply,
    Note,
}

/// Internal layout controls for the carried box renderer, not user config.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HeaderOptions {
    pub verbose: bool,
    pub max_width: usize,
}

impl Default for HeaderConfig {
    fn default() -> Self {
        Self {
            style: HeaderStyle::Full,
            fields: vec![
                HeaderField::To,
                HeaderField::Cwd,
                HeaderField::Type,
                HeaderField::Id,
                HeaderField::Conversation,
                HeaderField::Trace,
            ],
        }
    }
}
