//! A session-scope event stream supplies invalidations, never authority.
use super::super::RexAdapter;
use crate::core::message::SendError;
use serde_json::Value;
use std::{io, process::Stdio, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, BufReader},
    process::{Child, ChildStdin, ChildStdout, Command},
    time::{timeout, Instant},
};

// Rex API31's maximum event size plus the line terminator.
const LINE_LIMIT: u64 = 1024 * 1024 + 1;
const STOP_LIMIT: Duration = Duration::from_secs(1);

#[cfg(test)]
mod tests;

// The daemon owns the only write end of the reader group's lifeline.
// Rex supervises separately grouped SSH processes with its own lifeline.
// On EOF, TERM lets Rex reap. The sentinel forces the reader group to
// exit even if the daemon died or Rex ignores TERM.
pub(in crate::adapters::rex) const GUARD: &str = r#"
stopping=
trap 'stopping=yes' TERM
exec 3<&0
(
    trap '' TERM
    IFS= read -r unused <&3 || :
    kill -TERM 0
    /bin/sleep 0.2
    kill -KILL 0
) >/dev/null 2>&1 &
exec 0</dev/null 3<&-
"$@" &
reader=$!
wait "$reader"
if [ -n "$stopping" ]; then wait "$reader"; fi
# Rex can exit with a descendant still holding the stream open.
kill -KILL 0
"#;

pub(crate) struct Events {
    guard: Child,
    lifeline: Option<ChildStdin>,
    reader: BufReader<ChildStdout>,
    line: Vec<u8>,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Event {
    Unrelated,
    Gap,
    Carrier {
        session: String,
        block: Option<String>,
    },
}

impl Event {
    fn parse(line: &[u8]) -> Option<Self> {
        let event: Value = serde_json::from_slice(line).ok()?;
        let payload = &event["payload"];
        let (session, block) = match event["type"].as_str()? {
            "session_destroyed" => (payload["session_id"].as_str()?, None),
            "session_event" => {
                let kind = payload["event"]["type"].as_str()?;
                if !matches!(kind, "block_closed" | "block_owner_changed") {
                    return Some(Self::Unrelated);
                }
                (
                    payload["session_id"].as_str()?,
                    Some(payload["event"]["payload"]["block_id"].as_str()?),
                )
            }
            "event_dropped" => match payload["session_id"].as_str() {
                Some(session) => (session, payload["block_id"].as_str()),
                None => return Some(Self::Gap),
            },
            _ => return Some(Self::Unrelated),
        };
        Some(Self::Carrier {
            session: session.into(),
            block: block.map(str::to_owned),
        })
    }
}

impl Events {
    pub(in crate::adapters::rex) fn spawn(mut command: Command) -> io::Result<Self> {
        let mut guard = command
            .process_group(0)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(false)
            .spawn()?;
        let lifeline = guard.stdin.take();
        let reader = BufReader::new(
            guard
                .stdout
                .take()
                .ok_or_else(|| io::Error::other("event pipe unavailable"))?,
        );
        Ok(Self {
            guard,
            lifeline,
            reader,
            line: Vec::new(),
        })
    }

    pub(crate) async fn next(&mut self) -> io::Result<Event> {
        self.line.clear();
        let count = (&mut self.reader)
            .take(LINE_LIMIT + 1)
            .read_until(b'\n', &mut self.line)
            .await?;
        if count == 0 {
            return Err(io::Error::from(io::ErrorKind::UnexpectedEof));
        }
        if count as u64 > LINE_LIMIT || self.line.last() != Some(&b'\n') {
            return Err(io::Error::other("incomplete or oversized Rex event"));
        }
        Event::parse(&self.line).ok_or_else(|| io::Error::other("unrecognized Rex event envelope"))
    }

    pub(crate) async fn stop(mut self) {
        drop(self.lifeline.take());
        if timeout(STOP_LIMIT, self.guard.wait()).await.is_err() {
            // The group leader is our unreaped child, so its PID cannot
            // have been recycled. Never signal a group after reaping it.
            if let Some(pid) = self.guard.id() {
                unsafe { libc::kill(-(pid as libc::pid_t), libc::SIGKILL) };
            }
            let _ = timeout(STOP_LIMIT, self.guard.wait()).await;
        }
    }
}

impl RexAdapter {
    pub(crate) async fn link_events(
        &self,
        label: Option<&str>,
        deadline: Instant,
    ) -> Result<Events, SendError> {
        let cli = self.cli(deadline).await?;
        let registered = match label {
            Some(label) => Some(cli.registry(deadline).await?.exact(label)?),
            None => None,
        };
        cli.events(registered.as_ref())
            .map_err(|_| super::uncertain("cannot start the Rex session event reader"))
    }
}
