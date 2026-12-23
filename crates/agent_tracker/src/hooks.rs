//! Exact agent state, reported by Claude Code's own hooks.
//!
//! Watching a PTY can tell you that an agent is quiet. It cannot tell you
//! *why*: an agent waiting on a permission prompt and an agent thinking
//! through a long tool call look identical from outside. Claude Code already
//! knows the difference and will say so — its hooks fire on exactly the
//! transitions that matter — so the accurate half of this feature is opt-in
//! configuration rather than cleverness.
//!
//! # How the report gets here
//!
//! Each hook is `cat >> <data dir>/agent-events.json`. No helper binary, no
//! socket, nothing to keep running: Claude Code writes the event's JSON to the
//! hook's stdin, and the hook appends it to a file Bench reads on its sweep.
//! Every event carries `session_id`, `cwd` and `hook_event_name`, which is all
//! the state model needs, and a `Notification` says what the agent is asking.
//! Everything else the worktree panel shows comes from the session's transcript
//! instead, which is written whether or not an organization allows user
//! hooks; see [`crate::activity`].
//!
//! Two consequences of that choice, both deliberate:
//!
//! - The file is a *stream of JSON values*, not lines — read with
//!   [`serde_json::Deserializer::into_iter`], because a hook's payload is not
//!   promised to be one line.
//! - Two agents can append at once. Each event is far below `PIPE_BUF`, so an
//!   append is atomic in practice; a torn record would cost one status update
//!   and heal on the next event.
//!
//! # The future MCP work
//!
//! When Bench grows an MCP server for LSP diagnostics, this module is where it
//! lands: the same settings file that carries `hooks` carries `mcpServers`, so
//! installing the server is another key in [`install`]'s merge, and every
//! Claude session started afterwards picks it up with no per-project setup.
//! Nothing about that is implemented here yet — this note exists so that the
//! writer is found rather than rebuilt.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Instant;

use anyhow::Result;
use serde::Deserialize;

use gpui::SharedString;

use crate::AgentState;

pub use claude_files::Appended;
pub(crate) use claude_files::{read_settings, shell_quote, write_settings};

/// Where the hooks append, and where [`read_appended`] reads from.
pub fn events_path() -> PathBuf {
    claude_files::Paths::for_this_machine().events
}

/// Claude Code's own settings file, the one `~/.claude/settings.json` that
/// applies to every project.
pub fn claude_settings_path() -> PathBuf {
    claude_files::Paths::for_this_machine().claude_settings
}

/// What each hook event Bench asks for means about the agent; see
/// [`claude_files::HOOK_EVENTS`].
///
/// `PreToolUse` and `PostToolUse` are there as a heartbeat rather than for
/// their own sake: a long turn is otherwise silent between the prompt and the
/// stop, and the heartbeat is what holds the stay-awake assertion through it.
const EVENTS: &[(&str, AgentState)] = &[
    ("SessionStart", AgentState::Idle),
    ("UserPromptSubmit", AgentState::Working),
    ("PreToolUse", AgentState::Working),
    ("PostToolUse", AgentState::Working),
    ("Notification", AgentState::NeedsInput),
    ("Stop", AgentState::Idle),
];

/// Reads whatever the hooks have appended past `offset`, truncating the file
/// first if it has outgrown `max_bytes`.
///
/// A free function, and the only part of this module that touches the disk, so
/// that a caller can keep it on a background thread: this runs on every sweep
/// and the main thread has frames to draw.
pub fn read_appended(offset: u64, max_bytes: u64) -> Appended {
    claude_files::read_appended(&events_path(), offset, max_bytes)
}

/// Reports read out of the events file, by session.
#[derive(Default)]
pub struct HookReports {
    sessions: HashMap<String, Report>,
    /// How far into the file the last sweep read. The file is appended to by
    /// other processes, so this is the only bookmark there is.
    offset: u64,
}

pub struct Report {
    pub cwd: PathBuf,
    pub state: AgentState,
    pub at: Instant,
    /// What the agent asked, while this report is the one that says it is
    /// waiting on you.
    pub question: Option<SharedString>,
}

impl HookReports {
    /// Where the next read should start.
    pub fn offset(&self) -> u64 {
        self.offset
    }

    /// Takes in what [`read_appended`] found. Returns whether anything changed,
    /// so a caller can skip a redraw.
    pub fn ingest(&mut self, appended: Appended, now: Instant) -> bool {
        let (text, offset) = match appended {
            Appended::Nothing => return false,
            Appended::Restarted => {
                self.offset = 0;
                return false;
            }
            Appended::Events { text, offset } => (text, offset),
        };
        self.offset = offset;

        let mut changed = false;
        for event in serde_json::Deserializer::from_str(&text).into_iter::<HookEvent>() {
            let Ok(event) = event else {
                // A torn or unknown record. The next one re-states the
                // session's status, so there is nothing to recover.
                continue;
            };
            let Some(state) = state_of(&event.hook_event_name) else {
                continue;
            };
            changed = true;
            let question = (state == AgentState::NeedsInput)
                .then(|| event.message.map(SharedString::from))
                .flatten();
            self.sessions.insert(
                event.session_id,
                Report {
                    cwd: PathBuf::from(event.cwd),
                    state,
                    at: now,
                    question,
                },
            );
        }
        changed
    }

    /// The freshest report for a directory, which is how a report finds the
    /// terminal it belongs to: one worktree is one checkout, and an agent's
    /// `cwd` is inside the worktree it was started in.
    pub fn for_directory(&self, directory: &Path) -> Option<&Report> {
        self.sessions
            .values()
            .filter(|report| directory.starts_with(&report.cwd) || report.cwd.starts_with(directory))
            .max_by_key(|report| report.at)
    }

    /// The session with the freshest report for a directory, by id; see
    /// [`Self::for_directory`].
    pub fn session_for_directory(&self, directory: &Path) -> Option<&str> {
        self.sessions
            .iter()
            .filter(|(_, report)| {
                directory.starts_with(&report.cwd) || report.cwd.starts_with(directory)
            })
            .max_by_key(|(_, report)| report.at)
            .map(|(session_id, _)| session_id.as_str())
    }

    pub fn report(&self, session_id: &str) -> Option<&Report> {
        self.sessions.get(session_id)
    }

    pub fn is_empty(&self) -> bool {
        self.sessions.is_empty()
    }

    /// Drops reports too old to mean anything. An idle report is kept however
    /// old it is, because it is the one report that stays true until the next;
    /// there is one per session, so they do not add up to much.
    pub fn prune(&mut self, now: Instant, keep: std::time::Duration) {
        self.sessions.retain(|_, report| {
            report.state == AgentState::Idle || now.duration_since(report.at) < keep
        });

    }
}

fn state_of(event: &str) -> Option<AgentState> {
    EVENTS
        .iter()
        .find(|(name, _)| *name == event)
        .map(|(_, state)| *state)
}

/// The fields of a hook payload that Bench reads. Claude Code sends a good
/// deal more, and sends more over time, so everything else is ignored. Only
/// the first three are in every event; `message` is a `Notification`'s.
#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
struct HookEvent {
    session_id: String,
    cwd: String,
    hook_event_name: String,
    #[serde(default)]
    message: Option<String>,
}

/// Whether Bench's hooks are already in Claude Code's settings.
pub fn installed() -> bool {
    claude_files::hooks_installed(&claude_settings_path(), &events_path())
}

/// Adds Bench's hooks to `~/.claude/settings.json`, leaving everything else in
/// it alone; see [`claude_files::install_hooks`].
pub fn install() -> Result<PathBuf> {
    let path = claude_settings_path();
    claude_files::install_hooks(&path, &events_path())?;
    Ok(path)
}

/// Takes Bench's hooks back out, leaving every other hook where it was.
pub fn uninstall() -> Result<()> {
    claude_files::uninstall_hooks(&claude_settings_path(), &events_path())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_reported_event_maps_to_a_state() {
        assert_eq!(state_of("Notification"), Some(AgentState::NeedsInput));
        assert_eq!(state_of("Stop"), Some(AgentState::Idle));
        assert_eq!(state_of("UserPromptSubmit"), Some(AgentState::Working));
        assert_eq!(
            state_of("PreCompact"),
            None,
            "an event Bench did not ask for says nothing about the agent"
        );
    }

    /// The events file is appended to by several agents and is not promised to
    /// be one JSON value per line, so it is read as a stream of values.
    #[test]
    fn a_stream_of_values_is_read_whatever_the_whitespace() {
        let mut reports = HookReports::default();
        let text = r#"
            {"session_id":"a","cwd":"/repo/fix","hook_event_name":"Notification"}
            {"session_id":"b","cwd":"/repo/main",
             "hook_event_name":"UserPromptSubmit"}{"session_id":"a","cwd":"/repo/fix","hook_event_name":"Stop"}
        "#;

        let changed = reports.ingest(
            Appended::Events {
                text: text.to_owned(),
                offset: text.len() as u64,
            },
            Instant::now(),
        );

        assert!(changed);
        assert_eq!(reports.offset(), text.len() as u64);
        assert_eq!(
            reports.for_directory(Path::new("/repo/fix")).map(|r| r.state),
            Some(AgentState::Idle),
            "the last word about a session wins"
        );
        assert_eq!(
            reports
                .for_directory(Path::new("/repo/main"))
                .map(|r| r.state),
            Some(AgentState::Working)
        );
        assert!(reports.for_directory(Path::new("/elsewhere")).is_none());
    }

    /// A notification says what the agent is asking, and the next event, which
    /// means it has carried on, takes the question away.
    #[test]
    fn a_question_lasts_until_the_agent_carries_on() {
        fn take(reports: &mut HookReports, text: &str) {
            reports.ingest(
                Appended::Events {
                    text: text.to_owned(),
                    offset: 0,
                },
                Instant::now(),
            );
        }
        let mut reports = HookReports::default();
        take(
            &mut reports,
            r#"{"session_id":"a","cwd":"/repo/fix","hook_event_name":"Notification","message":"Claude needs your permission to use Bash"}"#,
        );
        let question = |reports: &HookReports| {
            reports
                .report("a")
                .and_then(|report| report.question.clone())
        };
        assert_eq!(
            question(&reports).as_deref(),
            Some("Claude needs your permission to use Bash")
        );
        assert_eq!(
            reports.session_for_directory(Path::new("/repo/fix")),
            Some("a")
        );

        take(
            &mut reports,
            r#"{"session_id":"a","cwd":"/repo/fix","hook_event_name":"PreToolUse"}"#,
        );
        assert_eq!(question(&reports), None);
    }

    /// A truncated file is read from the top again rather than from the middle
    /// of a value.
    #[test]
    fn a_restart_moves_the_bookmark_back() {
        let mut reports = HookReports::default();
        reports.ingest(
            Appended::Events {
                text: r#"{"session_id":"a","cwd":"/repo","hook_event_name":"Stop"}"#.to_owned(),
                offset: 4096,
            },
            Instant::now(),
        );
        assert_eq!(reports.offset(), 4096);

        reports.ingest(Appended::Restarted, Instant::now());

        assert_eq!(reports.offset(), 0);
        assert!(
            reports.for_directory(Path::new("/repo")).is_some(),
            "what was already reported is still known"
        );
    }

    #[test]
    fn every_event_bench_asks_for_has_a_state() {
        for event in claude_files::HOOK_EVENTS {
            assert!(state_of(event).is_some(), "{event} has no state");
        }
        assert_eq!(EVENTS.len(), claude_files::HOOK_EVENTS.len());
    }
}
