use crate::core::protocol::Method;
mod client;
#[cfg(test)]
pub(crate) use client::fixture_exchange_frame;
pub mod execution;
mod grammar;
pub mod integrations;
pub mod pane;

#[derive(Clone, Debug, serde::Serialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum Action {
    Help,
    SendHelp,
    Version,
    SkillGuide,
    Integration { command: integrations::Action },
    Pane { command: pane::PaneCommand },
    Wait { command: pane::WaitCommand },
    DefaultConfig,
    ConfigCheck,
    Completion { shell: String },
    ServerRun { instance: Option<String> },
    Rpc { method: Method, json: bool },
}

#[derive(Debug)]
pub enum UsageError {
    Syntax(String),
    QueryFilter(String),
    LexicalFilter(crate::store::retrieval::LexicalFilterError),
    QueryEmpty(String),
}

pub fn parse(args: &[String]) -> Result<Action, UsageError> {
    grammar::parse(args)
}

#[cfg(test)]
mod tests;
