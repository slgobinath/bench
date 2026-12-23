//! Which agents are running in Bench's terminals, and what each of them is
//! doing.
//!
//! Bench's premise is that the agents are *outside* the editor: they run in
//! terminals, one per worktree, and the editor is the bench they sit on. That
//! leaves the window unable to answer the questions you actually have — is it
//! still working, has it stopped to ask me something, can I close the lid —
//! unless something watches them. This is that something.
//!
//! # Two sources, deliberately
//!
//! **Every terminal is watched** for a foreground process whose name is one of
//! [`AgentSettings::commands`]. That is free, needs no setup, and is exact
//! about *presence*: one `claude` in a pane is one agent. What it cannot be
//! exact about is state — an agent waiting on a permission prompt and an agent
//! thinking through a long tool call are both just a quiet PTY — so the
//! heuristic reads output and the terminal bell and settles for a good guess.
//!
//! **Claude Code's hooks** say it outright, and Bench installs them on request;
//! see [`hooks`]. A report from a hook outranks the heuristic for as long as it
//! is fresh. Nothing depends on the hooks being installed: without them the
//! panel is a little coarser, and that is all.
//!
//! # What it drives
//!
//! - The worktree panel's per-row count and status dot.
//! - The worktree panel, which also shows what phase of the work each agent is
//!   in, read from its transcript; see [`activity`].
//! - A system notification when an agent stops to ask, or finishes.
//! - The stay-awake assertion, so a long run does not end in a sleeping Mac;
//!   see [`awake`].

pub mod activity;
pub mod awake;
pub mod claude_model;
pub mod claude_setup;
pub mod claude_usage;
pub mod hooks;
mod keep_awake_button;
mod ports_button;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context as _, Result};
use gpui::{
    App, AppContext as _, Context, Entity, EntityId, EventEmitter, Global,
    SharedString, Subscription, SystemNotification, Task, WeakEntity,
};
use remote::{RemoteClient, RemoteConnectionIdentity};
use rpc::{
    AnyProtoClient,
    proto::{self, REMOTE_SERVER_PROJECT_ID},
};
use settings::Settings as _;
use terminal::Terminal;
use workspace::MultiWorkspace;

pub use activity::{
    Activity, FeedEntry, Phase, PhaseSource, PhaseSpan, Subagent, Todo, TodoStatus,
    TranscriptStats,
};
pub use claude_model::{ClaudeModel, ModelFamily, pasted_image_path};
pub use ports_button::PortsButton;
pub use terminal::ListeningPort;
pub use claude_usage::{ClaudeUsage, ClaudeUsageButton, HostUsage};
pub use keep_awake_button::{
    InstallClaudeHooks, KeepAwakeButton, ToggleKeepAwake, agent_state_color,
};

/// Which terminal processes count as agents, and what Bench does while one of
/// them is working. See the `agents` section of the settings file.
#[derive(Clone, Debug, PartialEq, settings::RegisterSetting)]
pub struct AgentSettings {
    /// The command names that count as an agent. A list rather than a constant
    /// so that a second agent CLI is a settings line, not a release.
    pub commands: Vec<SharedString>,
    pub notify: bool,
    pub keep_awake: bool,
    /// The user's own phases for skills, by name; see [`activity::skill_phase`].
    pub skill_phases: HashMap<String, Phase>,
    /// How many agents may run at once before another agent's request to
    /// start one is refused.
    pub max_running_agents: usize,
}

impl AgentSettings {
    /// Whether a foreground process name is one of the agents Bench tracks.
    pub fn is_agent(&self, command: &str) -> bool {
        self.commands.iter().any(|agent| agent == command)
    }
}

impl settings::Settings for AgentSettings {
    fn from_settings(content: &settings::SettingsContent) -> Self {
        let agents = content.agents.clone().unwrap_or_default();
        Self {
            commands: agents
                .commands
                .unwrap_or_default()
                .into_iter()
                .map(SharedString::from)
                .collect(),
            notify: agents.notify.unwrap_or(true),
            keep_awake: agents.keep_awake.unwrap_or(true),
            skill_phases: agents
                .skill_phases
                .unwrap_or_default()
                .into_iter()
                .map(|(skill, phase)| (skill, Phase::from(phase)))
                .collect(),
            max_running_agents: agents.max_running_agents.unwrap_or(8),
        }
    }
}

/// Ports are looked for on every this-many sweeps, since it walks the process
/// table and, when something is running, asks `lsof`.
const PORT_SCAN_EVERY: u32 = 3;

/// How often the terminals are swept. Fast enough that a state change is seen
/// before you look, slow enough to be nothing: the work is reading a cached
/// process name per terminal and, at most, the tail of one small file.
const SWEEP: Duration = Duration::from_secs(1);

/// How long after its last output an agent is still called working.
///
/// Generous, because output during a tool call comes in bursts with real gaps
/// between them — and because being wrong in this direction reads as "still
/// going" for a moment too long, while being wrong the other way announces
/// that an agent has finished when it has not.
const WORKING_FOR: Duration = Duration::from_secs(4);

/// How long the heuristic must have called an agent working before its going
/// quiet is announced as a finished turn.
///
/// An idle Claude Code repaints when the window loses focus or its status line
/// refreshes, which the heuristic sees as [`WORKING_FOR`] of work followed by
/// idleness. The "done" banner is only shown while Bench is in the background,
/// which is exactly when those repaints happen, so without this every switch
/// away from Bench announced the same finished turn again. A real turn keeps
/// the spinner drawing, so it passes this easily.
const MIN_HEURISTIC_TURN: Duration = Duration::from_secs(15);

/// How long a hook's report of work, or of a question, outranks the heuristic.
/// Past this, the turn is assumed to have ended without saying so — an
/// interrupt, a crash, hooks removed — and the PTY goes back to being the
/// source of truth.
///
/// A report that the agent is idle does not run out: see [`is_trusted`].
const REPORT_TRUSTED_FOR: Duration = Duration::from_secs(300);

/// How large the hook events file may grow before it is truncated, and how
/// long a report is kept in memory.
const EVENTS_MAX_BYTES: u64 = 1 << 20;
const REPORTS_KEPT_FOR: Duration = Duration::from_secs(3600);

/// How much of a transcript on a remote host one request reads, and how many
/// requests one read of it makes at most, so that the first read of a long
/// session catches up over a few sweeps rather than in one large message.
const REMOTE_TRANSCRIPT_CHUNK: u64 = 4 << 20;
const REMOTE_TRANSCRIPT_CHUNKS: usize = 4;

/// What an agent is doing.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum AgentState {
    /// Alive, with nothing to do: sitting at its prompt, waiting for you to
    /// think of something.
    Idle,
    /// Producing output, or inside a turn a hook told us about.
    Working,
    /// Stopped to ask: a permission prompt, a question, a choice. The one
    /// state that is worth interrupting someone over.
    NeedsInput,
}

/// The agents of one worktree, counted by what they are doing.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AgentSummary {
    pub idle: usize,
    pub working: usize,
    pub needs_input: usize,
}

impl AgentSummary {
    pub fn total(&self) -> usize {
        self.idle + self.working + self.needs_input
    }

    pub fn is_empty(&self) -> bool {
        self.total() == 0
    }

    /// The one state a single dot can show: whatever wants you most.
    pub fn state(&self) -> Option<AgentState> {
        if self.needs_input > 0 {
            Some(AgentState::NeedsInput)
        } else if self.working > 0 {
            Some(AgentState::Working)
        } else if self.idle > 0 {
            Some(AgentState::Idle)
        } else {
            None
        }
    }

    fn count(&mut self, state: AgentState) {
        match state {
            AgentState::Idle => self.idle += 1,
            AgentState::Working => self.working += 1,
            AgentState::NeedsInput => self.needs_input += 1,
        }
    }
}

/// One terminal, and the agent in it if there is one.
struct Watched {
    terminal: WeakEntity<Terminal>,
    /// The agent's command name, absent while the pane is running something
    /// else — a shell, a build, nothing at all.
    command: Option<SharedString>,
    directory: Option<PathBuf>,
    /// The agent's process, which names its own transcript; see
    /// [`claude_model`]. On the remote host, for a remote terminal.
    process_id: Option<u32>,
    /// The remote host the terminal's shell runs on, once the project it
    /// belongs to has been found. Its agent's hooks and transcript are on
    /// that host, not here.
    host: Option<RemoteConnectionIdentity>,
    remote: bool,
    state: AgentState,
    /// When this terminal last produced output, which is the whole of the
    /// heuristic's evidence for "working".
    last_output: Instant,
    /// A bell since the last sweep. Claude Code rings it when it wants you,
    /// and so does every other well-behaved program, which is why it only
    /// counts while an agent is the foreground process.
    bell: bool,
    /// Whether this terminal has ever had an agent in it. Keeps a notification
    /// from firing for the shell prompt an agent leaves behind when it exits.
    had_agent: bool,
    /// When the current stint of work began, while the agent is working.
    working_since: Option<Instant>,
    /// What the newest Claude Code transcript in this terminal's directory
    /// says about the model; see [`claude_model`].
    model: Option<claude_model::Probe>,
    /// What the same transcript says the session has used.
    transcript: Option<activity::TranscriptProgress>,
    /// The command in the foreground when it is neither an agent nor the
    /// shell at its prompt: a dev server, a build, a test run.
    running: Option<SharedString>,
}

/// What the sweep looks up the model of one terminal's agent from.
struct ModelRequest {
    terminal: EntityId,
    directory: PathBuf,
    process_id: Option<u32>,
    previous: Option<claude_model::Probe>,
    transcript: Option<activity::TranscriptProgress>,
}

/// What the background half of a sweep read from one agent's transcript.
type TranscriptRead = (Option<claude_model::Probe>, Option<activity::TranscriptProgress>);

/// Looks up an agent's model and reads on in its transcript. Blocking.
fn read_transcript(
    directory: &Path,
    process_id: Option<u32>,
    previous: Option<&claude_model::Probe>,
    transcript: Option<activity::TranscriptProgress>,
    skill_phases: &HashMap<String, Phase>,
) -> TranscriptRead {
    let probe = claude_model::probe(directory, process_id, previous);
    let transcript = probe.as_ref().and_then(|probe| {
        activity::advance_transcript(probe.path(), transcript, skill_phases)
    });
    (probe, transcript)
}

/// Whether two reads of a transcript found anything different.
fn transcript_moved(
    before: Option<&activity::TranscriptProgress>,
    after: Option<&activity::TranscriptProgress>,
) -> bool {
    match (before, after) {
        (Some(before), Some(after)) => !before.same_as(after),
        (None, None) => false,
        _ => true,
    }
}

/// An agent in a terminal-host session that no `Terminal` in this process is
/// attached to. After a restart that is every agent outside the workspaces
/// Bench reopened, which keep running in the daemon the whole time.
#[derive(Clone)]
struct Detached {
    session_id: String,
    directory: PathBuf,
    state: AgentState,
    model: Option<claude_model::Probe>,
    transcript: Option<activity::TranscriptProgress>,
}

/// A non-agent process running in a daemon session nothing is attached to.
#[derive(Clone, PartialEq)]
struct DetachedProcess {
    session_id: String,
    directory: PathBuf,
    command: SharedString,
}

/// What the background half of a sweep found in the daemon's unattached
/// sessions.
#[derive(Default)]
struct DetachedSessions {
    agents: Vec<DetachedFound>,
    processes: Vec<DetachedProcess>,
    /// Every unattached session's shell and where it is, for the port scan:
    /// a server can be left running behind an idle prompt.
    shells: Vec<(u32, PathBuf)>,
}

/// What the background half of a sweep found for one detached session.
struct DetachedFound {
    session_id: String,
    directory: PathBuf,
    model: Option<claude_model::Probe>,
    transcript: Option<activity::TranscriptProgress>,
}

/// What Bench reads from one remote host about the agents running there:
/// what the hooks there report, and the transcripts there.
struct HostAgents {
    name: SharedString,
    client: Entity<RemoteClient>,
    reports: hooks::HookReports,
    /// The read of the host's events file and transcripts in flight.
    reading: Option<Task<()>>,
}

/// One remote agent whose transcript a read of its host reads on in.
struct RemoteTranscriptRequest {
    terminal: EntityId,
    directory: PathBuf,
    process_id: Option<u32>,
    previous: Option<claude_model::Probe>,
    transcript: Option<activity::TranscriptProgress>,
}

/// What one read of a remote host found. A transcript that could not be
/// read is left out, so that what was known stays.
struct HostRead {
    events: Option<hooks::Appended>,
    transcripts: Vec<(EntityId, TranscriptRead)>,
}

pub struct AgentTracker {
    watched: HashMap<EntityId, Watched>,
    hosts: HashMap<RemoteConnectionIdentity, HostAgents>,
    detached: Vec<Detached>,
    detached_processes: Vec<DetachedProcess>,
    /// What the terminals' programs are listening on, as of the last scan.
    ports: Vec<ListeningPort>,
    reports: hooks::HookReports,
    awake: awake::AwakeGuard,
    /// The user's toggle, off the status bar button. Separate from "is the
    /// assertion held", which is what the agents decide.
    keep_awake: bool,
    /// What Claude Code last reported about the plan's limits; see
    /// [`claude_usage`].
    claude_usage: Option<ClaudeUsage>,
    /// When the usage file last changed, so a sweep reads it only when it
    /// has.
    claude_usage_modified: Option<std::time::SystemTime>,
    claude_status_line_installed: bool,
    /// The same for each remote host the windows' projects are on; see
    /// [`claude_usage`].
    host_claude_usage: HashMap<remote::RemoteConnectionIdentity, claude_usage::HostUsage>,
    _host_claude_usage_poll: Task<()>,
    _sweep: Task<()>,
    _subscriptions: Vec<Subscription>,
}

/// Emitted when the tracker's picture of the world changes, so that panels can
/// redraw without observing the entity — an observer here would fire on every
/// sweep whether anything moved or not.
pub struct AgentsChanged;

impl EventEmitter<AgentsChanged> for AgentTracker {}

struct GlobalAgentTracker(Entity<AgentTracker>);

impl Global for GlobalAgentTracker {}

/// Starts tracking. Call once, during app initialisation.
pub fn init(cx: &mut App) {
    AgentSettings::register(cx);
    let tracker = cx.new(AgentTracker::new);
    cx.set_global(GlobalAgentTracker(tracker));
    keep_awake_button::init(cx);
    claude_usage::init(cx);
    claude_setup::init(cx);
}

impl AgentTracker {
    /// The app-wide tracker, if [`init`] has run. Absent in tests that do not
    /// want it.
    pub fn try_global(cx: &App) -> Option<Entity<Self>> {
        cx.try_global::<GlobalAgentTracker>()
            .map(|global| global.0.clone())
    }

    fn new(cx: &mut Context<Self>) -> Self {
        // Every terminal in the application, wherever it lives — a dock panel,
        // a center pane, a split — without terminal_view or workspace having
        // to hand them over.
        let subscriptions = vec![cx.observe_new::<Terminal>(|_, _, cx| {
            let terminal = cx.entity();
            if let Some(tracker) = AgentTracker::try_global(cx) {
                tracker.update(cx, |tracker, cx| tracker.watch(terminal, cx));
            }
        })];

        Self {
            watched: HashMap::new(),
            hosts: HashMap::new(),
            detached: Vec::new(),
            detached_processes: Vec::new(),
            ports: Vec::new(),
            reports: hooks::HookReports::default(),
            awake: awake::AwakeGuard::new(),
            keep_awake: AgentSettings::get_global(cx).keep_awake,
            claude_usage: None,
            claude_usage_modified: None,
            claude_status_line_installed: false,
            host_claude_usage: HashMap::new(),
            _host_claude_usage_poll: cx.spawn(async move |this, cx| {
                let mut syncs: u32 = 0;
                loop {
                    cx.background_executor().timer(claude_usage::HOST_SYNC).await;
                    syncs = syncs.wrapping_add(1);
                    let read_all = syncs.is_multiple_of(claude_usage::HOST_READ_EVERY);
                    if this
                        .update(cx, |this, cx| this.sync_hosts(read_all, cx))
                        .is_err()
                    {
                        return;
                    }
                }
            }),
            _sweep: cx.spawn(async move |this, cx| {
                let installed = cx.background_spawn(async { claude_usage::installed() }).await;
                if this
                    .update(cx, |this, cx| this.set_claude_status_line_installed(installed, cx))
                    .is_err()
                {
                    return;
                }
                let mut sweeps: u32 = 0;
                loop {
                    cx.background_executor().timer(SWEEP).await;
                    sweeps = sweeps.wrapping_add(1);
                    let scan_ports = sweeps.is_multiple_of(PORT_SCAN_EVERY);
                    let Ok((
                        offset,
                        usage_modified,
                        model_requests,
                        agent_commands,
                        previous_models,
                        live_shells,
                        skill_phases,
                    )) =
                        this.read_with(cx, |this, cx| {
                            (
                                this.reports.offset(),
                                this.claude_usage_modified,
                                this.model_requests(),
                                AgentSettings::get_global(cx).commands.clone(),
                                this.detached
                                    .iter()
                                    .map(|detached| {
                                        (
                                            detached.session_id.clone(),
                                            (detached.model.clone(), detached.transcript.clone()),
                                        )
                                    })
                                    .collect::<HashMap<_, _>>(),
                                scan_ports.then(|| this.terminal_shells(cx)),
                                AgentSettings::get_global(cx).skill_phases.clone(),
                            )
                        })
                    else {
                        return;
                    };
                    // Off the main thread: this is a `stat` or two every
                    // second, and occasionally a read, on a thread that has
                    // frames to draw.
                    let (appended, usage, models, detached, ports) = cx
                        .background_spawn(async move {
                            let models: Vec<_> = model_requests
                                .into_iter()
                                .map(|request| {
                                    (
                                        request.terminal,
                                        read_transcript(
                                            &request.directory,
                                            request.process_id,
                                            request.previous.as_ref(),
                                            request.transcript,
                                            &skill_phases,
                                        ),
                                    )
                                })
                                .collect();
                            let detached =
                                find_detached(&agent_commands, &previous_models, &skill_phases);
                            let ports = match live_shells {
                                Some(mut shells) => {
                                    shells.extend(detached.shells.iter().cloned());
                                    match terminal::listening_ports(shells).await {
                                        Ok(ports) => Some(ports),
                                        Err(error) => {
                                            log::debug!("scanning for listening ports: {error:#}");
                                            None
                                        }
                                    }
                                }
                                None => None,
                            };
                            (
                                hooks::read_appended(offset, EVENTS_MAX_BYTES),
                                claude_usage::read_if_changed(usage_modified),
                                models,
                                detached,
                                ports,
                            )
                        })
                        .await;
                    if this
                        .update(cx, |this, cx| {
                            this.take_models(models, cx);
                            this.take_claude_usage(usage, cx);
                            this.sweep(appended, cx);
                            this.read_hosts(cx);
                            this.take_detached(detached, cx);
                            this.take_ports(ports, cx);
                        })
                        .is_err()
                    {
                        return;
                    }
                }
            }),
            _subscriptions: subscriptions,
        }
    }

    /// The terminals with an agent in them, for the sweep to look up the model
    /// of off the main thread: where each is, and what was found last time.
    fn model_requests(&self) -> Vec<ModelRequest> {
        self.watched
            .iter()
            .filter(|(_, watched)| watched.command.is_some() && !watched.remote)
            .filter_map(|(id, watched)| {
                Some(ModelRequest {
                    terminal: *id,
                    directory: watched.directory.clone()?,
                    process_id: watched.process_id,
                    previous: watched.model.clone(),
                    transcript: watched.transcript.clone(),
                })
            })
            .collect()
    }

    fn take_models(&mut self, models: Vec<(EntityId, TranscriptRead)>, cx: &mut Context<Self>) {
        let mut changed = false;
        let mut used = false;
        for (terminal, (probe, transcript)) in models {
            let Some(watched) = self.watched.get_mut(&terminal) else {
                continue;
            };
            changed |= watched.model.as_ref().and_then(|probe| probe.model.as_ref())
                != probe.as_ref().and_then(|probe| probe.model.as_ref());
            used |= transcript_moved(watched.transcript.as_ref(), transcript.as_ref());
            watched.model = probe;
            watched.transcript = transcript;
        }
        if changed {
            cx.emit(AgentsChanged);
            cx.notify();
        } else if used {
            // Only the board shows what a session is doing and has used, and
            // it observes rather than subscribes; see `AgentsChanged`.
            cx.notify();
        }
    }

    /// Each terminal's shell and where the terminal is, for the port scan.
    fn terminal_shells(&self, cx: &App) -> Vec<(u32, PathBuf)> {
        self.watched
            .values()
            .filter_map(|watched| {
                let terminal = watched.terminal.upgrade()?;
                let terminal = terminal.read(cx);
                Some((terminal.shell_pid()?, terminal.working_directory()?))
            })
            .collect()
    }

    fn take_ports(&mut self, ports: Option<Vec<ListeningPort>>, cx: &mut Context<Self>) {
        let Some(ports) = ports else {
            return;
        };
        if ports != self.ports {
            self.ports = ports;
            cx.emit(AgentsChanged);
            cx.notify();
        }
    }

    /// The ports the programs in terminals inside any of `directories` are
    /// listening on, lowest first, one entry per port.
    pub fn ports_for(&self, directories: &[PathBuf]) -> Vec<ListeningPort> {
        let mut ports: Vec<ListeningPort> = self
            .ports
            .iter()
            .filter(|port| {
                directories
                    .iter()
                    .any(|directory| port.directory.starts_with(directory))
            })
            .cloned()
            .collect();
        ports.sort_by_key(|port| port.port);
        ports.dedup_by_key(|port| port.port);
        ports
    }

    /// Runs after `sweep` so the hook reports it reads include this pass's.
    fn take_detached(&mut self, found: DetachedSessions, cx: &mut Context<Self>) {
        let now = Instant::now();
        let DetachedSessions {
            agents, processes, ..
        } = found;
        let detached: Vec<Detached> = agents
            .into_iter()
            .map(|found| {
                // Without a terminal there is no output to judge by, so only a
                // hook can say more than "an agent is there".
                let state = self
                    .reports
                    .for_directory(&found.directory)
                    .filter(|report| is_trusted(report, now))
                    .map_or(AgentState::Idle, |report| report.state);
                Detached {
                    session_id: found.session_id,
                    directory: found.directory,
                    state,
                    model: found.model,
                    transcript: found.transcript,
                }
            })
            .collect();

        let describe = |detached: &[Detached]| {
            detached
                .iter()
                .map(|detached| {
                    (
                        detached.session_id.clone(),
                        detached.directory.clone(),
                        detached.state,
                        detached.model.as_ref().and_then(|probe| probe.model.clone()),
                    )
                })
                .collect::<Vec<_>>()
        };
        let changed = describe(&self.detached) != describe(&detached)
            || self.detached_processes != processes;
        let used = self.detached.len() != detached.len()
            || self
                .detached
                .iter()
                .zip(&detached)
                .any(|(before, after)| {
                    transcript_moved(before.transcript.as_ref(), after.transcript.as_ref())
                });
        self.detached = detached;
        self.detached_processes = processes;
        if changed {
            cx.emit(AgentsChanged);
            cx.notify();
        } else if used {
            cx.notify();
        }
    }

    fn watch(&mut self, terminal: Entity<Terminal>, cx: &mut Context<Self>) {
        let id = terminal.entity_id();
        self._subscriptions.push(cx.subscribe(
            &terminal,
            move |this, _, event: &terminal::Event, _| {
                let Some(watched) = this.watched.get_mut(&id) else {
                    return;
                };
                match event {
                    terminal::Event::Wakeup => watched.last_output = Instant::now(),
                    terminal::Event::Bell => watched.bell = true,
                    _ => {}
                }
            },
        ));

        self.watched.insert(
            id,
            Watched {
                terminal: terminal.downgrade(),
                command: None,
                directory: None,
                process_id: None,
                host: None,
                remote: false,
                state: AgentState::Idle,
                last_output: Instant::now(),
                bell: false,
                had_agent: false,
                working_since: None,
                model: None,
                transcript: None,
                running: None,
            },
        );
    }

    /// One pass: who is running, what are they doing, and what does that mean
    /// for the machine staying awake and for the user being told.
    fn sweep(&mut self, appended: hooks::Appended, cx: &mut Context<Self>) {
        let now = Instant::now();
        let settings = AgentSettings::get_global(cx).clone();

        let reported = self.reports.ingest(appended, now);
        self.reports.prune(now, REPORTS_KEPT_FOR);
        for host in self.hosts.values_mut() {
            host.reports.prune(now, REPORTS_KEPT_FOR);
        }
        let terminal_hosts = self.find_hosts(cx);

        let mut changed = false;
        let mut any_working = false;
        let mut announcements = Vec::new();

        self.watched.retain(|_, watched| {
            let Some(terminal) = watched.terminal.upgrade() else {
                return false;
            };

            let foreground = terminal
                .read(cx)
                .foreground_process_command_name()
                .map(SharedString::from);
            let command = foreground
                .clone()
                .filter(|command| settings.is_agent(command));
            // Unknown counts as the shell: an icon for a process that may not
            // be there is worse than none for one that is.
            let running = foreground.filter(|_| {
                command.is_none() && terminal.read(cx).foreground_process_is_shell() == Some(false)
            });
            let directory = terminal.read(cx).working_directory();
            watched.remote = terminal.read(cx).is_remote_terminal();
            watched.host = watched
                .remote
                .then(|| terminal_hosts.get(&watched.terminal.entity_id()).cloned())
                .flatten();

            let was = watched.had_agent.then_some(watched.state);
            let bell = std::mem::take(&mut watched.bell);

            let Some(command) = command else {
                watched.command = None;
                watched.process_id = None;
                watched.had_agent = false;
                watched.working_since = None;
                watched.model = None;
                watched.transcript = None;
                changed |= was.is_some() || watched.running != running;
                watched.running = running;
                if watched.running.is_some() {
                    watched.directory = directory;
                }
                return true;
            };
            changed |= watched.running.take().is_some();
            watched.process_id = if watched.remote {
                terminal.read(cx).remote_foreground_process_id()
            } else {
                terminal.read(cx).foreground_process_id()
            };

            // A remote agent's hooks report on its host, which is read on its
            // own; until its host is known, nothing reports on it.
            let reports = match &watched.host {
                Some(host) => self.hosts.get(host).map(|host| &host.reports),
                None if watched.remote => None,
                None => Some(&self.reports),
            };
            let reported = directory
                .as_deref()
                .zip(reports)
                .and_then(|(directory, reports)| reports.for_directory(directory))
                .filter(|report| is_trusted(report, now));

            let state = match reported {
                Some(report) => report.state,
                // No hook to tell us, so: a bell is a request for attention,
                // recent output is work, and neither is an agent at its prompt.
                None if bell => AgentState::NeedsInput,
                None if now.duration_since(watched.last_output) < WORKING_FOR => {
                    AgentState::Working
                }
                None => AgentState::Idle,
            };

            any_working |= state == AgentState::Working;
            changed |= was != Some(state) || watched.command.as_ref() != Some(&command);

            // A hook's report of a finished turn is exact; only the heuristic's
            // needs the stint of work behind it checked.
            let worked_for = reported.is_none().then(|| {
                watched
                    .working_since
                    .map_or(Duration::ZERO, |since| now.duration_since(since))
            });
            watched.working_since = match state {
                AgentState::Working => watched.working_since.or(Some(now)),
                AgentState::Idle | AgentState::NeedsInput => None,
            };

            if let Some(announcement) =
                announcement(was, state, worked_for, &command, directory.as_deref())
            {
                announcements.push(announcement);
            }

            watched.command = Some(command);
            watched.directory = directory;
            watched.state = state;
            watched.had_agent = true;
            true
        });

        self.awake.set(self.keep_awake && any_working, now);

        if settings.notify {
            for announcement in announcements {
                announce(announcement, cx);
            }
        }
        if changed {
            cx.emit(AgentsChanged);
            cx.notify();
        } else if reported {
            // A question an agent is asking can change without its state
            // changing, and only the board shows it; see `take_models`.
            cx.notify();
        }
    }

    /// Every agent Bench can see, with what is known about what it is doing,
    /// for the worktree panel. Agents in terminals come first, in no particular
    /// order; [`AgentEntry::id`] is what to sort or key them by.
    pub fn agents(&self) -> Vec<AgentEntry<'_>> {
        let attached = self.watched.iter().filter_map(|(terminal, watched)| {
            let command = watched.command.clone()?;
            let host = watched.host.as_ref().and_then(|host| self.hosts.get(host));
            Some(AgentEntry {
                id: SharedString::from(format!("terminal-{terminal}")),
                terminal: Some(*terminal),
                host: host.map(|host| host.name.clone()),
                command,
                directory: watched.directory.as_deref(),
                state: watched.state,
                model: watched.model.as_ref().and_then(|probe| probe.model.clone()),
                question: self.question_for(
                    host.map_or(&self.reports, |host| &host.reports),
                    watched.state,
                    watched.model.as_ref(),
                    watched.directory.as_deref(),
                ),
                activity: watched.transcript.as_ref().map(|progress| &progress.activity),
                stats: watched.transcript.as_ref().map(|progress| &progress.stats),
            })
        });
        let detached = self.detached.iter().map(|detached| AgentEntry {
            id: SharedString::from(format!("session-{}", detached.session_id)),
            terminal: None,
            host: None,
            command: SharedString::new_static("claude"),
            directory: Some(detached.directory.as_path()),
            state: detached.state,
            model: detached.model.as_ref().and_then(|probe| probe.model.clone()),
            question: self.question_for(
                &self.reports,
                detached.state,
                detached.model.as_ref(),
                Some(&detached.directory),
            ),
            activity: detached.transcript.as_ref().map(|progress| &progress.activity),
            stats: detached.transcript.as_ref().map(|progress| &progress.stats),
        });
        attached.chain(detached).collect()
    }

    /// What an agent that is waiting on you asked, as its hook reported: the
    /// report of the session its transcript is named after, or else the
    /// freshest in its directory. Only the hooks know, and only while they are
    /// allowed to run.
    fn question_for(
        &self,
        reports: &hooks::HookReports,
        state: AgentState,
        probe: Option<&claude_model::Probe>,
        directory: Option<&Path>,
    ) -> Option<SharedString> {
        if state != AgentState::NeedsInput {
            return None;
        }
        probe
            .and_then(claude_model::Probe::session_id)
            .and_then(|session_id| reports.report(session_id))
            .or_else(|| reports.for_directory(directory?))
            .and_then(|report| report.question.clone())
    }

    /// The agents whose working directory is inside `directory` — one
    /// worktree's worth, when called with a worktree root.
    pub fn summary_for(&self, directory: &Path) -> AgentSummary {
        let mut summary = AgentSummary::default();
        for watched in self.watched.values() {
            if watched.command.is_none() {
                continue;
            }
            if watched
                .directory
                .as_deref()
                .is_some_and(|agent_directory| agent_directory.starts_with(directory))
            {
                summary.count(watched.state);
            }
        }
        for detached in &self.detached {
            if detached.directory.starts_with(directory) {
                summary.count(detached.state);
            }
        }
        summary
    }

    /// The models the agents inside `directory` are using, each once.
    pub fn models_for(&self, directory: &Path) -> Vec<ClaudeModel> {
        let mut models: Vec<ClaudeModel> = Vec::new();
        for watched in self.watched.values() {
            if watched.command.is_none()
                || !watched
                    .directory
                    .as_deref()
                    .is_some_and(|agent_directory| agent_directory.starts_with(directory))
            {
                continue;
            }
            if let Some(model) = watched.model.as_ref().and_then(|probe| probe.model.clone())
                && !models.contains(&model)
            {
                models.push(model);
            }
        }
        for detached in &self.detached {
            if !detached.directory.starts_with(directory) {
                continue;
            }
            if let Some(model) = detached.model.as_ref().and_then(|probe| probe.model.clone())
                && !models.contains(&model)
            {
                models.push(model);
            }
        }
        models
    }

    /// The commands running inside `directory` that are not agents, each once.
    pub fn processes_for(&self, directory: &Path) -> Vec<SharedString> {
        let mut commands: Vec<SharedString> = Vec::new();
        let watched = self
            .watched
            .values()
            .filter_map(|watched| Some((watched.directory.as_deref()?, watched.running.as_ref()?)));
        let detached = self
            .detached_processes
            .iter()
            .map(|process| (process.directory.as_path(), &process.command));
        for (process_directory, command) in watched.chain(detached) {
            if process_directory.starts_with(directory) && !commands.contains(command) {
                commands.push(command.clone());
            }
        }
        commands
    }

    /// When an agent inside `directory` last did anything, or `None` where
    /// there is no agent.
    ///
    /// The transcript's modification time where there is one: it moves when
    /// the agent works and stays put while it sits at its prompt, whereas a
    /// terminal's output also moves on a redraw. An agent with no transcript
    /// has only its output to go by.
    pub fn last_active_for(&self, directory: &Path) -> Option<SystemTime> {
        let watched = self
            .watched
            .values()
            .filter(|watched| {
                watched.command.is_some()
                    && watched
                        .directory
                        .as_deref()
                        .is_some_and(|agent_directory| agent_directory.starts_with(directory))
            })
            .map(|watched| match &watched.model {
                Some(probe) => probe.modified(),
                None => SystemTime::now()
                    .checked_sub(watched.last_output.elapsed())
                    .unwrap_or(SystemTime::UNIX_EPOCH),
            });
        let detached = self
            .detached
            .iter()
            .filter(|detached| detached.directory.starts_with(directory))
            .filter_map(|detached| Some(detached.model.as_ref()?.modified()));
        watched.chain(detached).max()
    }

    /// The phase of the agent inside `directory` that wants you most, when
    /// its transcript has said what it is doing.
    pub fn phase_for(&self, directory: &Path) -> Option<Phase> {
        self.agents()
            .into_iter()
            .filter(|agent| {
                agent
                    .directory
                    .is_some_and(|agent_directory| agent_directory.starts_with(directory))
            })
            .filter_map(|agent| Some((agent.state, agent.activity?.phase()?.0)))
            .max_by_key(|(state, _)| *state)
            .map(|(_, phase)| phase)
    }

    /// The model the agent in one terminal is using, if it has one and it is
    /// known.
    pub fn model_for(&self, terminal: EntityId) -> Option<ClaudeModel> {
        self.watched
            .get(&terminal)
            .filter(|watched| watched.command.is_some())
            .and_then(|watched| watched.model.as_ref()?.model.clone())
    }

    /// A terminal Bench is watching, while it is open.
    pub fn terminal(&self, terminal: EntityId) -> Option<Entity<Terminal>> {
        self.watched.get(&terminal)?.terminal.upgrade()
    }

    /// The agent in one terminal, if that terminal has one.
    pub fn agent(&self, terminal: EntityId) -> Option<AgentEntry<'_>> {
        self.agents()
            .into_iter()
            .find(|agent| agent.terminal == Some(terminal))
    }

    /// The transcript of the agent in one terminal, once it has been found.
    pub fn transcript_path(&self, terminal: EntityId) -> Option<&Path> {
        self.watched
            .get(&terminal)
            .filter(|watched| watched.command.is_some())
            .and_then(|watched| Some(watched.transcript.as_ref()?.path()))
    }

    /// The terminals whose foreground process is `process`: on this machine,
    /// or on the remote host named `host`, where ids from different hosts
    /// can coincide. A remote terminal whose host is not known yet counts as
    /// being on any host.
    pub fn terminals_running(
        &self,
        process: u32,
        host: Option<&str>,
        cx: &App,
    ) -> Vec<Entity<Terminal>> {
        self.watched
            .values()
            .filter(|watched| match host {
                Some(host) => watched
                    .host
                    .as_ref()
                    .and_then(|known| self.hosts.get(known))
                    .is_none_or(|known| known.name.as_ref() == host),
                None => true,
            })
            .filter_map(|watched| watched.terminal.upgrade())
            .filter(|terminal| {
                let terminal = terminal.read(cx);
                let foreground = if host.is_some() {
                    terminal.remote_foreground_process_id()
                } else {
                    terminal.foreground_process_id()
                };
                foreground == Some(process)
            })
            .collect()
    }

    /// The connection to the remote host a terminal's shell runs on, for a
    /// remote terminal whose host is known.
    pub fn remote_client(&self, terminal: EntityId) -> Option<Entity<RemoteClient>> {
        let host = self.watched.get(&terminal)?.host.as_ref()?;
        Some(self.hosts.get(host)?.client.clone())
    }

    /// The name of the remote host a terminal's shell runs on, as its
    /// project's connection names it.
    pub fn host_name(&self, terminal: EntityId) -> Option<SharedString> {
        let host = self.watched.get(&terminal)?.host.as_ref()?;
        Some(self.hosts.get(host)?.name.clone())
    }

    /// The conversation of the agent in one terminal after byte `offset` of
    /// its transcript, and the offset to read on from next time, wherever
    /// the transcript is.
    pub fn conversation(
        &self,
        terminal: EntityId,
        offset: u64,
        cx: &App,
    ) -> Task<Result<(Vec<activity::ConversationEntry>, u64)>> {
        let Some(path) = self.transcript_path(terminal).map(Path::to_path_buf) else {
            return Task::ready(Err(anyhow::anyhow!(
                "Bench hasn't found the agent's transcript yet; try again in a moment"
            )));
        };
        let is_remote = self
            .watched
            .get(&terminal)
            .is_some_and(|watched| watched.remote);
        if !is_remote {
            return cx.background_spawn(async move { activity::read_conversation(&path, offset) });
        }
        let Some(client) = self.remote_client(terminal) else {
            return Task::ready(Err(anyhow::anyhow!(
                "Bench isn't connected to the agent's host"
            )));
        };
        let proto_client = client.read(cx).proto_client();
        cx.background_spawn(async move {
            let mut entries = Vec::new();
            let mut offset = offset;
            loop {
                let response = proto_client
                    .request(proto::ReadAgentTranscript {
                        project_id: REMOTE_SERVER_PROJECT_ID,
                        path: Some(path.to_string_lossy().into_owned()),
                        pid: None,
                        directory: String::new(),
                        offset,
                        max_bytes: REMOTE_TRANSCRIPT_CHUNK,
                        // No transcript changed at the end of time, so the
                        // host sends no tail: only the model is read from it.
                        known_modified_ms: Some(u64::MAX),
                    })
                    .await
                    .context("reading the agent's transcript on its host")?;
                anyhow::ensure!(
                    response.path.is_some(),
                    "the agent's transcript is gone from its host"
                );
                let (read, next) = activity::conversation_in(&response.appended, offset);
                entries.extend(read);
                if next == offset || next >= response.length {
                    return Ok((entries, next));
                }
                offset = next;
            }
        })
    }

    /// What the agent in one terminal is doing, if that terminal has one.
    pub fn state_for(&self, terminal: EntityId) -> Option<AgentState> {
        self.watched
            .get(&terminal)
            .filter(|watched| watched.command.is_some())
            .map(|watched| watched.state)
    }

    /// Every agent Bench can see, wherever it is running.
    pub fn summary(&self) -> AgentSummary {
        let mut summary = AgentSummary::default();
        for watched in self.watched.values() {
            if watched.command.is_some() {
                summary.count(watched.state);
            }
        }
        for detached in &self.detached {
            summary.count(detached.state);
        }
        summary
    }

    /// Whether the machine is being held awake right now.
    pub fn is_holding_awake(&self) -> bool {
        self.awake.is_held()
    }

    /// Whether the user has left the stay-awake behaviour turned on.
    /// What Claude Code last reported about the plan's limits, if it has.
    pub fn claude_usage(&self) -> Option<&ClaudeUsage> {
        self.claude_usage.as_ref()
    }

    /// Whether Claude Code's status line is Bench's, which is what reports the
    /// usage. As of launch, and of the last install or uninstall from Bench.
    pub fn claude_status_line_installed(&self) -> bool {
        self.claude_status_line_installed
    }

    pub(crate) fn set_claude_status_line_installed(
        &mut self,
        installed: bool,
        cx: &mut Context<Self>,
    ) {
        if self.claude_status_line_installed != installed {
            self.claude_status_line_installed = installed;
            cx.emit(AgentsChanged);
            cx.notify();
        }
    }

    /// Takes in what [`claude_usage::read_if_changed`] found. A file that
    /// changed but could not be read as usage leaves the last report standing.
    fn take_claude_usage(
        &mut self,
        read: Option<(std::time::SystemTime, Option<ClaudeUsage>)>,
        cx: &mut Context<Self>,
    ) {
        let Some((modified, usage)) = read else {
            return;
        };
        self.claude_usage_modified = Some(modified);
        if let Some(usage) = usage
            && self.claude_usage.as_ref() != Some(&usage)
        {
            self.claude_usage = Some(usage);
            cx.emit(AgentsChanged);
            cx.notify();
        }
    }

    pub fn keep_awake(&self) -> bool {
        self.keep_awake
    }

    pub fn set_keep_awake(&mut self, keep_awake: bool, cx: &mut Context<Self>) {
        self.keep_awake = keep_awake;
        if !keep_awake {
            self.awake.release();
        }
        cx.emit(AgentsChanged);
        cx.notify();
    }

    /// Whether any hook has reported, which is how the UI can say that the
    /// exact half of this is switched on.
    pub fn has_hook_reports(&self) -> bool {
        !self.reports.is_empty() || self.hosts.values().any(|host| !host.reports.is_empty())
    }

    /// The remote host of every remote terminal in a project of Bench's
    /// windows, keeping each host's connection current.
    fn find_hosts(&mut self, cx: &App) -> HashMap<EntityId, RemoteConnectionIdentity> {
        let mut terminal_hosts = HashMap::new();
        if !self.watched.values().any(|watched| watched.remote) {
            return terminal_hosts;
        }
        let multi_workspaces = cx
            .windows()
            .into_iter()
            .filter_map(|window| window.downcast::<MultiWorkspace>())
            .filter_map(|window| window.entity(cx).ok());
        for multi_workspace in multi_workspaces {
            for workspace in multi_workspace.read(cx).workspaces() {
                let project = workspace.read(cx).project().read(cx);
                let Some(client) = project.remote_client() else {
                    continue;
                };
                if project.is_disconnected(cx) {
                    continue;
                }
                let options = client.read(cx).connection_options();
                let identity = RemoteConnectionIdentity::from(&options);
                for terminal in project.local_terminal_handles() {
                    terminal_hosts.insert(terminal.entity_id(), identity.clone());
                }
                match self.hosts.get_mut(&identity) {
                    Some(host) => host.client = client,
                    None => {
                        self.hosts.insert(
                            identity,
                            HostAgents {
                                name: options.display_name().into(),
                                client,
                                reports: hooks::HookReports::default(),
                                reading: None,
                            },
                        );
                    }
                }
            }
        }
        terminal_hosts
    }

    /// Starts a read of each remote host with agents on it, unless one is in
    /// flight: what its hooks reported, and what its agents' transcripts say.
    fn read_hosts(&mut self, cx: &mut Context<Self>) {
        let skill_phases = AgentSettings::get_global(cx).skill_phases.clone();
        for (identity, host) in self.hosts.iter_mut() {
            if host.reading.is_some() {
                continue;
            }
            let requests: Vec<RemoteTranscriptRequest> = self
                .watched
                .iter()
                .filter(|(_, watched)| {
                    watched.command.is_some() && watched.host.as_ref() == Some(identity)
                })
                .filter_map(|(id, watched)| {
                    Some(RemoteTranscriptRequest {
                        terminal: *id,
                        directory: watched.directory.clone()?,
                        process_id: watched.process_id,
                        previous: watched.model.clone(),
                        transcript: watched.transcript.clone(),
                    })
                })
                .collect();
            if requests.is_empty() {
                continue;
            }
            let proto_client = host.client.read(cx).proto_client();
            let offset = host.reports.offset();
            let identity = identity.clone();
            let skill_phases = skill_phases.clone();
            host.reading = Some(cx.spawn(async move |this, cx| {
                let read = read_host(proto_client, offset, requests, skill_phases).await;
                this.update(cx, |this, cx| this.take_host_read(&identity, read, cx))
                    .ok();
            }));
        }
    }

    fn take_host_read(
        &mut self,
        identity: &RemoteConnectionIdentity,
        read: HostRead,
        cx: &mut Context<Self>,
    ) {
        let Some(host) = self.hosts.get_mut(identity) else {
            return;
        };
        host.reading = None;
        let reported = read
            .events
            .is_some_and(|events| host.reports.ingest(events, Instant::now()));
        self.take_models(read.transcripts, cx);
        if reported {
            cx.notify();
        }
    }
}

/// Reads what the hooks on a remote host appended past `offset`, and on in
/// the transcript of each agent in `requests`.
async fn read_host(
    proto_client: AnyProtoClient,
    offset: u64,
    requests: Vec<RemoteTranscriptRequest>,
    skill_phases: HashMap<String, Phase>,
) -> HostRead {
    let events = match proto_client
        .request(proto::ReadAgentEvents {
            project_id: REMOTE_SERVER_PROJECT_ID,
            offset,
        })
        .await
    {
        Ok(response) if response.restarted => Some(hooks::Appended::Restarted),
        Ok(response) if response.offset == offset => Some(hooks::Appended::Nothing),
        Ok(response) => Some(hooks::Appended::Events {
            text: response.text,
            offset: response.offset,
        }),
        // Expected while the host is disconnected, or runs a Bench server
        // older than this Bench.
        Err(error) => {
            log::debug!("reading agent events on a remote host: {error:#}");
            None
        }
    };
    let mut transcripts = Vec::new();
    for request in requests {
        let terminal = request.terminal;
        match read_remote_transcript(&proto_client, request, &skill_phases).await {
            Ok(read) => transcripts.push((terminal, read)),
            Err(error) => log::debug!("reading an agent's transcript on a remote host: {error:#}"),
        }
    }
    HostRead {
        events,
        transcripts,
    }
}

/// Reads on in a remote agent's transcript: the one its process names, or
/// the newest in its directory.
async fn read_remote_transcript(
    proto_client: &AnyProtoClient,
    request: RemoteTranscriptRequest,
    skill_phases: &HashMap<String, Phase>,
) -> Result<TranscriptRead> {
    let known_modified_ms = request.previous.as_ref().map(|probe| millis(probe.modified()));
    let mut progress = request.transcript;
    let mut found: Option<(PathBuf, SystemTime, Option<Vec<u8>>)> = None;
    for _ in 0..REMOTE_TRANSCRIPT_CHUNKS {
        let path = found.as_ref().map(|(path, _, _)| path.clone());
        let offset = match &path {
            Some(path) => activity::TranscriptProgress::next_offset(progress.as_ref(), path, u64::MAX),
            None => progress.as_ref().map_or(0, |progress| progress.offset()),
        };
        let response = proto_client
            .request(proto::ReadAgentTranscript {
                project_id: REMOTE_SERVER_PROJECT_ID,
                path: path.map(|path| path.to_string_lossy().into_owned()),
                pid: request.process_id,
                directory: request.directory.to_string_lossy().into_owned(),
                offset,
                max_bytes: REMOTE_TRANSCRIPT_CHUNK,
                known_modified_ms,
            })
            .await?;
        let Some(response_path) = response.path.map(PathBuf::from) else {
            return Ok((None, None));
        };
        let modified = SystemTime::UNIX_EPOCH + Duration::from_millis(response.modified_ms);
        match &mut found {
            Some((_, found_modified, _)) => *found_modified = modified,
            None => found = Some((response_path.clone(), modified, response.tail)),
        }
        let expected =
            activity::TranscriptProgress::next_offset(progress.as_ref(), &response_path, response.length);
        if expected != offset {
            // Another transcript than the one read so far, or the same one
            // shorter: the next request reads it from the start.
            progress = None;
            continue;
        }
        let before = progress.as_ref().map(|progress| progress.offset());
        let advanced = activity::take_appended(
            &response_path,
            progress,
            response.length,
            offset,
            &response.appended,
            skill_phases,
        );
        let caught_up = advanced.offset() >= response.length;
        let stalled = before == Some(advanced.offset());
        progress = Some(advanced);
        if caught_up || stalled {
            break;
        }
    }
    let Some((path, modified, tail)) = found else {
        return Ok((None, None));
    };
    let probe = claude_model::remote_probe(path, modified, tail.as_deref(), request.previous.as_ref());
    Ok((Some(probe), progress))
}

fn millis(time: SystemTime) -> u64 {
    time.duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |since| since.as_millis() as u64)
}

/// One agent, as [`AgentTracker::agents`] lists it.
pub struct AgentEntry<'a> {
    /// Stable for as long as the agent runs: its terminal, or for an agent no
    /// terminal here is attached to, its terminal-host session.
    pub id: SharedString,
    /// The terminal it is running in, when one in this process is.
    pub terminal: Option<EntityId>,
    /// The remote host it runs on, by its connection's name, for an agent in
    /// a remote terminal whose host is known.
    pub host: Option<SharedString>,
    pub command: SharedString,
    pub directory: Option<&'a Path>,
    pub state: AgentState,
    pub model: Option<ClaudeModel>,
    /// What it asked, while it is waiting on you and Claude Code's hooks have
    /// said; see [`AgentTracker::question_for`].
    pub question: Option<SharedString>,
    /// `None` until the session's transcript has been found and read.
    pub activity: Option<&'a Activity>,
    pub stats: Option<&'a TranscriptStats>,
}

struct Announcement {
    tag: SharedString,
    title: SharedString,
    body: SharedString,
    /// Whether this is worth showing while the user is looking at Bench.
    interrupting: bool,
}

/// What, if anything, to tell the user about a transition.
///
/// Only two transitions are worth a banner: an agent that has stopped to ask,
/// and an agent that has finished. Everything else — starting, carrying on,
/// going quiet for a moment — is what the panel is for.
///
/// `worked_for` is how long the heuristic had called the agent working, or
/// `None` when a hook reported the transition.
fn announcement(
    was: Option<AgentState>,
    now: AgentState,
    worked_for: Option<Duration>,
    command: &SharedString,
    directory: Option<&Path>,
) -> Option<Announcement> {
    let was = was?;
    if was == now {
        return None;
    }
    let where_ = directory
        .and_then(|directory| directory.file_name())
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "a worktree".to_owned());

    let tag = SharedString::from(format!("agent:{where_}"));
    match (was, now) {
        (_, AgentState::NeedsInput) => Some(Announcement {
            tag,
            title: format!("{command} needs you").into(),
            body: format!("{where_} — it has stopped to ask something.").into(),
            interrupting: true,
        }),
        (AgentState::Working, AgentState::Idle)
            if worked_for.is_none_or(|worked_for| worked_for >= MIN_HEURISTIC_TURN) =>
        {
            Some(Announcement {
                tag,
                title: format!("{command} is done").into(),
                body: format!("{where_} — the turn has finished.").into(),
                interrupting: false,
            })
        }
        _ => None,
    }
}

/// Posts the banner, unless the user is plainly already watching.
///
/// Whether a hook's report still outranks the heuristic.
///
/// An idle report stays trusted for as long as it is kept. Nothing ends
/// idleness but a prompt, and a prompt is a hook of its own; while the agent
/// sits at its prompt the heuristic has nothing true to add, and plenty false —
/// the prompt redraws as you type in it, and redrawing is what the heuristic
/// calls work. A session that ended is no agent at all, which the foreground
/// process says, whatever its last report was.
/// What is running in daemon sessions nothing is attached to. An attached
/// session is already covered by its `Terminal`, in this process or another
/// Bench's.
fn find_detached(
    agent_commands: &[SharedString],
    previous_models: &HashMap<
        String,
        (Option<claude_model::Probe>, Option<activity::TranscriptProgress>),
    >,
    skill_phases: &HashMap<String, Phase>,
) -> DetachedSessions {
    let Some(host) = terminal_host::host() else {
        return DetachedSessions::default();
    };
    let sessions = match host.sessions() {
        Ok(sessions) => sessions,
        Err(error) => {
            log::debug!("listing terminal host sessions: {error:#}");
            return DetachedSessions::default();
        }
    };
    let mut found = DetachedSessions::default();
    for session in sessions.into_iter().filter(|session| !session.attached) {
        let Some(foreground) = terminal::session_foreground(session.pid) else {
            continue;
        };
        found.shells.push((
            session.pid,
            foreground
                .shell_directory
                .clone()
                .unwrap_or_else(|| foreground.directory.clone()),
        ));
        let Some(command) = foreground.command else {
            continue;
        };
        if agent_commands.iter().any(|agent| *agent == command) {
            let (previous, transcript) = previous_models
                .get(&session.id)
                .map(|(probe, transcript)| (probe.as_ref(), transcript.clone()))
                .unwrap_or_default();
            let (model, transcript) = read_transcript(
                &foreground.directory,
                Some(foreground.pid),
                previous,
                transcript,
                skill_phases,
            );
            found.agents.push(DetachedFound {
                model,
                transcript,
                directory: foreground.directory,
                session_id: session.id,
            });
        } else if !foreground.is_shell {
            found.processes.push(DetachedProcess {
                session_id: session.id,
                directory: foreground.directory,
                command: command.into(),
            });
        }
    }
    found
}

fn is_trusted(report: &hooks::Report, now: Instant) -> bool {
    report.state == AgentState::Idle || now.duration_since(report.at) < REPORT_TRUSTED_FOR
}

/// A notification for an agent that has stopped to ask is shown whatever the
/// user is doing: it is blocking, and being in another Bench window is exactly
/// when it is easy to miss. "Done" is not blocking, so it is held back while
/// Bench is the active application — the panel already says so, and a banner
/// over the terminal you are reading is noise.
fn announce(announcement: Announcement, cx: &mut App) {
    if !announcement.interrupting && cx.active_window().is_some() {
        return;
    }
    cx.show_system_notification(SystemNotification {
        tag: announcement.tag,
        title: announcement.title,
        body: announcement.body,
        actions: Vec::new(),
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_idle_report_outlasts_a_busy_one() {
        let now = Instant::now();
        let report = |state, age| hooks::Report {
            cwd: PathBuf::from("/repo"),
            state,
            at: now.checked_sub(age).unwrap_or(now),
            question: None,
        };
        let long_ago = REPORT_TRUSTED_FOR + Duration::from_secs(60);
        assert!(is_trusted(&report(AgentState::Working, Duration::ZERO), now));
        assert!(!is_trusted(&report(AgentState::Working, long_ago), now));
        assert!(!is_trusted(&report(AgentState::NeedsInput, long_ago), now));
        assert!(is_trusted(&report(AgentState::Idle, long_ago), now));
    }

    #[test]
    fn a_summary_shows_whatever_wants_you_most() {
        let mut summary = AgentSummary::default();
        summary.count(AgentState::Idle);
        assert_eq!(summary.state(), Some(AgentState::Idle));

        summary.count(AgentState::Working);
        assert_eq!(summary.state(), Some(AgentState::Working));

        summary.count(AgentState::NeedsInput);
        assert_eq!(
            summary.state(),
            Some(AgentState::NeedsInput),
            "one agent asking outranks any number of them working"
        );
        assert_eq!(summary.total(), 3);
    }

    #[test]
    fn nothing_is_announced_for_an_agent_that_was_not_there_before() {
        assert!(
            announcement(
                None,
                AgentState::NeedsInput,
                None,
                &"claude".into(),
                Some(Path::new("/repo/fix"))
            )
            .is_none(),
            "the first sweep of a terminal is not a transition"
        );
    }

    #[test]
    fn stopping_to_ask_interrupts_and_finishing_does_not() {
        let asking = announcement(
            Some(AgentState::Working),
            AgentState::NeedsInput,
            None,
            &"claude".into(),
            Some(Path::new("/repo/fix-login")),
        )
        .expect("an agent that stopped to ask is worth a banner");
        assert!(asking.interrupting);
        assert!(asking.body.contains("fix-login"), "say which worktree");

        let done = announcement(
            Some(AgentState::Working),
            AgentState::Idle,
            None,
            &"claude".into(),
            Some(Path::new("/repo/fix-login")),
        )
        .expect("a finished turn is worth a banner too");
        assert!(!done.interrupting);

        assert!(
            announcement(
                Some(AgentState::Idle),
                AgentState::Working,
                None,
                &"claude".into(),
                None
            )
            .is_none(),
            "starting work is not news"
        );
    }

    #[test]
    fn a_repaint_is_not_announced_as_a_finished_turn() {
        let finish = |worked_for| {
            announcement(
                Some(AgentState::Working),
                AgentState::Idle,
                worked_for,
                &"claude".into(),
                Some(Path::new("/repo/fix-login")),
            )
        };
        assert!(
            finish(Some(WORKING_FOR + Duration::from_secs(1))).is_none(),
            "one burst of output, like a repaint on losing focus, is not a turn"
        );
        assert!(finish(Some(MIN_HEURISTIC_TURN)).is_some());
        assert!(
            finish(None).is_some(),
            "a hook's report of a finished turn is announced however short"
        );
    }
}
