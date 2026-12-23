//! Tools for an agent to start other agents in worktrees, talk to them, wait
//! for them and read what they did.
//!
//! An agent here is Claude Code running in a terminal tab, so the person can
//! watch any of them and take over. Messages are typed into its composer and
//! submitted. Claude Code wraps a long paste as pasted content, which the
//! model is told not to take as instructions, so anything longer than one
//! line goes in a file under `.bench/` in the worktree and the agent is sent a
//! line pointing to it.
//!
//! What an agent did is read from its transcript. For an agent on an SSH
//! host, Bench's server there reads the transcript and the hook events, and
//! writes the files under `.bench/`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use agent_tracker::activity::ConversationKind;
use agent_tracker::{AgentSettings, AgentState, AgentTracker, claude_setup};
use anyhow::{Context as _, Result};
use context_server::listener::{McpServerTool, ToolContext, ToolResponse};
use context_server::types::ToolAnnotations;
use futures::AsyncWriteExt as _;
use gpui::{
    App, AppContext as _, AsyncApp, Entity, EntityId, Global, SharedString, Subscription,
    SystemNotification, TaskExt as _, WeakEntity, WindowHandle,
};
use remote::{Interactive, RemoteClient};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use settings::Settings as _;
use terminal::Terminal;
use util::ResultExt as _;
use workspace::{MultiWorkspace, Workspace};

use crate::{open_worktree, read_only, respond};

/// The longest message typed into an agent as it is. Claude Code takes a
/// paste of a few hundred characters on one line as typed text.
const MAX_TYPED_MESSAGE: usize = 400;

/// The longest a `wait_for_agent` call waits, which stays under the time
/// MCP clients give a tool call.
const MAX_WAIT: Duration = Duration::from_secs(50);
const WAIT_POLL: Duration = Duration::from_millis(500);

/// How long a new Claude gets to draw its first screen, and how long the
/// screen has to stay still to count as drawn.
const FIRST_SCREEN_TIMEOUT: Duration = Duration::from_secs(20);
const FIRST_SCREEN_SETTLED: Duration = Duration::from_secs(1);

/// How long starting an agent waits for its transcript to show the message
/// it was given.
const PROMPT_TAKEN_TIMEOUT: Duration = Duration::from_secs(15);

/// How much of a conversation `read_agent` returns at most.
const MAX_ENTRIES: usize = 100;
const MAX_ENTRY_CHARS: usize = 4_000;

/// The folder in a worktree that messages and reports go in, which Bench
/// keeps out of git through the repository's `info/exclude`.
const BENCH_FOLDER: &str = ".bench";

/// Which agent started which, for the agents the tools started.
#[derive(Default)]
struct Lineage {
    children: HashMap<EntityId, Child>,
    /// Watches the agents for finished turns to report, from the first child
    /// started with `report_back`.
    _tracker: Option<Subscription>,
}

impl Global for Lineage {}

struct Child {
    terminal: WeakEntity<Terminal>,
    /// The agent that started it, when it was started by an agent in one of
    /// Bench's terminals.
    parent: Option<Parent>,
    worktree: PathBuf,
    report_back: bool,
    /// The turns reported so far, as a count of prompts.
    reported_turns: u64,
}

#[derive(Clone)]
struct Parent {
    terminal: WeakEntity<Terminal>,
    /// The folder the parent works in, where reports for it are written.
    directory: PathBuf,
}

/// The machine an agent's files are on: this one, or the SSH host its
/// terminal runs on.
#[derive(Clone)]
enum Machine {
    Local,
    Host(Entity<RemoteClient>),
}

/// The machine the shell of `terminal` runs on.
fn machine_of(terminal: &Entity<Terminal>, cx: &App) -> Result<Machine> {
    if !terminal.read(cx).is_remote_terminal() {
        return Ok(Machine::Local);
    }
    AgentTracker::try_global(cx)
        .and_then(|tracker| tracker.read(cx).remote_client(terminal.entity_id()))
        .map(Machine::Host)
        .context("Bench hasn't found which host the agent is on yet; try again in a moment")
}

fn agent_id(terminal: EntityId) -> String {
    format!("terminal-{terminal}")
}

fn parse_agent_id(agent: &str) -> Result<EntityId> {
    let id = agent
        .strip_prefix("terminal-")
        .and_then(|id| id.parse::<u64>().ok())
        .with_context(|| {
            format!("“{agent}” is not an agent id; agent ids look like `terminal-42`")
        })?;
    Ok(EntityId::from(id))
}

/// The agent's terminal, refusing what the tools cannot work with yet.
fn agent_terminal(agent: &str, cx: &App) -> Result<Entity<Terminal>> {
    let id = parse_agent_id(agent)?;
    let terminal = AgentTracker::try_global(cx)
        .and_then(|tracker| tracker.read(cx).terminal(id))
        .with_context(|| format!("No terminal {agent} is open in Bench"))?;
    anyhow::ensure!(
        agent_ui::runs_claude(terminal.read(cx)),
        "{agent} is not running Claude Code"
    );
    Ok(terminal)
}

/// The terminal of the agent calling the tool, when it runs in one of Bench's
/// terminals: the one whose foreground process spawned the MCP bridge.
fn caller_terminal(context: &ToolContext, cx: &App) -> Option<Entity<Terminal>> {
    let process = context.client_process?;
    let tracker = AgentTracker::try_global(cx)?;
    match tracker
        .read(cx)
        .terminals_running(process, context.client_host.as_deref(), cx)
        .as_slice()
    {
        [terminal] => Some(terminal.clone()),
        _ => None,
    }
}

/// The prompts the agent has been given so far, which a reply to a message
/// sent now comes after.
fn turns(terminal: EntityId, cx: &App) -> u64 {
    AgentTracker::try_global(cx)
        .and_then(|tracker| {
            let tracker = tracker.read(cx);
            Some(tracker.agent(terminal)?.activity?.prompts)
        })
        .unwrap_or(0)
}

/// What an agent is doing, for the tools' output. An idle agent that has had
/// no prompt yet is `starting`: until its first turn, that is the only thing
/// telling an agent still booting from one done with its work.
fn state_name(state: AgentState, prompts: u64) -> &'static str {
    match state {
        AgentState::Idle if prompts == 0 => "starting",
        AgentState::Idle => "idle",
        AgentState::Working => "working",
        AgentState::NeedsInput => "needs_input",
    }
}

#[derive(Serialize, JsonSchema)]
pub(crate) struct AgentListing {
    /// Pass it to `send_to_agent`, `wait_for_agent`, `read_agent` or
    /// `interrupt_agent`.
    id: String,
    /// `starting` (running, but not given a prompt yet), `idle`, `working`
    /// or `needs_input`.
    state: &'static str,
    /// How many prompts it has been given.
    prompts: u64,
    /// Whether this is the agent calling the tool, whose id other agents
    /// need to reach it.
    is_you: bool,
}

/// The Claude agents running in Bench's terminals inside `root` on `host`,
/// or on this machine for `None`, which the agent tools can address.
pub(crate) fn agents_in(
    root: &Path,
    host: Option<&str>,
    context: &ToolContext,
    cx: &App,
) -> Vec<AgentListing> {
    let Some(tracker) = AgentTracker::try_global(cx) else {
        return Vec::new();
    };
    let caller = caller_terminal(context, cx).map(|terminal| terminal.entity_id());
    let tracker = tracker.read(cx);
    tracker
        .agents()
        .into_iter()
        .filter(|agent| agent.directory.is_some_and(|directory| directory.starts_with(root)))
        .filter_map(|agent| {
            let terminal = agent.terminal?;
            let is_remote = tracker
                .terminal(terminal)?
                .read(cx)
                .is_remote_terminal();
            let on_host = match host {
                Some(host) => agent.host.as_deref() == Some(host),
                None => !is_remote,
            };
            let prompts = agent.activity.map_or(0, |activity| activity.prompts);
            on_host.then(|| AgentListing {
                id: agent_id(terminal),
                state: state_name(agent.state, prompts),
                prompts,
                is_you: caller == Some(terminal),
            })
        })
        .collect()
}

fn state_of(terminal: EntityId, cx: &App) -> Option<&'static str> {
    let state = AgentTracker::try_global(cx)?.read(cx).state_for(terminal)?;
    Some(state_name(state, turns(terminal, cx)))
}

/// A message as it was given to an agent.
#[derive(Serialize, JsonSchema)]
pub(crate) struct Sent {
    /// What was typed into the agent's composer and submitted: the message
    /// itself, or for a message too long to type, a line telling the agent
    /// to read `file`.
    typed: String,
    /// The file under `.bench/messages/` holding the message, on the agent's
    /// machine, when it was too long to type.
    file: Option<PathBuf>,
}

/// Types `message` into the agent and submits it, putting it in a file first
/// when it is too long to type.
async fn deliver(
    terminal: &Entity<Terminal>,
    machine: &Machine,
    worktree: &Path,
    message: &str,
    cx: &mut AsyncApp,
) -> Result<Sent> {
    let message = message.trim();
    anyhow::ensure!(!message.is_empty(), "The message is empty");
    let (typed, file) = if message.contains('\n') || message.chars().count() > MAX_TYPED_MESSAGE
    {
        let id = agent_id(terminal.entity_id());
        let path = write_bench_file_on(
            machine,
            worktree,
            "messages",
            &format!("{id}-"),
            message,
            cx,
        )
        .await?;
        (format!("Read {} and follow it.", path.display()), Some(path))
    } else {
        (message.to_owned(), None)
    };
    terminal.update(cx, |terminal, _| {
        terminal.paste(&typed);
        terminal.input(&b"\r"[..]);
    });
    Ok(Sent { typed, file })
}

/// Waits a little for the agent's transcript to show a prompt after the
/// first `before`, and says whether it did.
async fn wait_for_prompt(terminal: EntityId, before: u64, cx: &mut AsyncApp) -> bool {
    let started = Instant::now();
    while started.elapsed() < PROMPT_TAKEN_TIMEOUT {
        if cx.update(|cx| turns(terminal, cx)) > before {
            return true;
        }
        cx.background_executor().timer(WAIT_POLL).await;
    }
    false
}

/// Writes `contents` to a new file in `.bench/<folder>` of `worktree` on
/// `machine`, making sure the repository ignores `.bench/`, and returns its
/// path there.
async fn write_bench_file_on(
    machine: &Machine,
    worktree: &Path,
    folder: &str,
    prefix: &str,
    contents: &str,
    cx: &mut AsyncApp,
) -> Result<PathBuf> {
    match machine {
        Machine::Local => {
            let worktree = worktree.to_path_buf();
            let folder = folder.to_owned();
            let prefix = prefix.to_owned();
            let contents = contents.to_owned();
            cx.background_spawn(async move {
                write_bench_file(&worktree, &folder, &prefix, &contents).await
            })
            .await
        }
        Machine::Host(client) => {
            write_bench_file_on_host(client, worktree, folder, prefix, contents, cx).await
        }
    }
}

/// [`write_bench_file`] on an SSH host, run there by `sh` with the contents
/// on its standard input.
async fn write_bench_file_on_host(
    client: &Entity<RemoteClient>,
    worktree: &Path,
    folder: &str,
    prefix: &str,
    contents: &str,
    cx: &mut AsyncApp,
) -> Result<PathBuf> {
    const SCRIPT: &str = r#"set -e
worktree=$1 folder=$2 prefix=$3
if exclude=$(git -C "$worktree" rev-parse --path-format=absolute --git-path info/exclude 2>/dev/null); then
  mkdir -p "$(dirname "$exclude")"
  if ! grep -qxF '/.bench/' "$exclude" 2>/dev/null; then
    if [ -s "$exclude" ] && [ -n "$(tail -c 1 "$exclude")" ]; then printf '
' >> "$exclude"; fi
    printf '/.bench/
' >> "$exclude"
  fi
fi
directory="$worktree/.bench/$folder"
mkdir -p "$directory"
number=1
while [ -e "$directory/$prefix$number.md" ]; do number=$((number + 1)); done
cat > "$directory/$prefix$number.md"
printf '%s' "$directory/$prefix$number.md""#;
    let arguments = vec![
        "-c".to_owned(),
        SCRIPT.to_owned(),
        "sh".to_owned(),
        worktree.to_string_lossy().into_owned(),
        folder.to_owned(),
        prefix.to_owned(),
    ];
    let template = client.read_with(cx, |client, _| {
        client.build_command(
            Some("sh".to_owned()),
            &arguments,
            &HashMap::default(),
            None,
            None,
            Interactive::No,
        )
    })?;
    let mut command = util::command::new_command(template.program);
    command
        .args(template.args)
        .envs(template.env)
        .stdin(util::command::Stdio::piped())
        .stdout(util::command::Stdio::piped())
        .stderr(util::command::Stdio::piped())
        .kill_on_drop(true);
    let contents = contents.to_owned();
    let output = cx
        .background_spawn(async move {
            let mut child = command.spawn().context("running a command on the host")?;
            let mut stdin = child.stdin.take().context("the host command has no stdin")?;
            stdin.write_all(contents.as_bytes()).await?;
            stdin.flush().await?;
            drop(stdin);
            anyhow::Ok(child.output().await?)
        })
        .await?;
    anyhow::ensure!(
        output.status.success(),
        "writing a file under {} on the host failed: {}",
        worktree.display(),
        String::from_utf8_lossy(&output.stderr).trim()
    );
    let path = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    anyhow::ensure!(!path.is_empty(), "the host did not say where it wrote the file");
    Ok(PathBuf::from(path))
}

/// Writes `contents` to a new file in `.bench/<folder>` of `worktree`, making
/// sure the repository ignores `.bench/`, and returns its path.
async fn write_bench_file(
    worktree: &Path,
    folder: &str,
    prefix: &str,
    contents: &str,
) -> Result<PathBuf> {
    exclude_bench_folder(worktree).await.log_err();
    let directory = worktree.join(BENCH_FOLDER).join(folder);
    std::fs::create_dir_all(&directory)
        .with_context(|| format!("creating {}", directory.display()))?;
    let path = (1..)
        .map(|number| directory.join(format!("{prefix}{number}.md")))
        .find(|path| !path.exists())
        .context("no free file name")?;
    std::fs::write(&path, contents).with_context(|| format!("writing {}", path.display()))?;
    Ok(path)
}

/// Adds `.bench/` to the repository's `info/exclude`, which every worktree of
/// it shares, unless it is there already.
async fn exclude_bench_folder(worktree: &Path) -> Result<()> {
    let output = util::command::new_command("git")
        .arg("-C")
        .arg(worktree)
        .args(["rev-parse", "--path-format=absolute", "--git-path", "info/exclude"])
        .output()
        .await
        .context("running git")?;
    anyhow::ensure!(
        output.status.success(),
        "{} is not in a git repository: {}",
        worktree.display(),
        String::from_utf8_lossy(&output.stderr).trim()
    );
    let path = PathBuf::from(String::from_utf8_lossy(&output.stdout).trim());
    let line = format!("/{BENCH_FOLDER}/");
    let existing = match std::fs::read_to_string(&path) {
        Ok(existing) => existing,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(error).with_context(|| format!("reading {}", path.display())),
    };
    if existing.lines().any(|existing| existing.trim() == line) {
        return Ok(());
    }
    if let Some(directory) = path.parent() {
        std::fs::create_dir_all(directory)
            .with_context(|| format!("creating {}", directory.display()))?;
    }
    let separator = if existing.is_empty() || existing.ends_with('\n') {
        ""
    } else {
        "\n"
    };
    std::fs::write(&path, format!("{existing}{separator}{line}\n"))
        .with_context(|| format!("writing {}", path.display()))
}

/// Waits for a Claude that has just started to draw a screen that stays put,
/// and says whether that screen is the folder trust dialog, which a message
/// typed into would answer "No, exit".
async fn wait_for_first_screen(terminal: &Entity<Terminal>, cx: &mut AsyncApp) -> bool {
    let started = Instant::now();
    let mut last = String::new();
    let mut still_since = Instant::now();
    while started.elapsed() < FIRST_SCREEN_TIMEOUT {
        cx.background_executor().timer(WAIT_POLL).await;
        let screen = terminal.read_with(cx, |terminal, _| {
            terminal.last_n_non_empty_lines(40).join("\n")
        });
        if screen != last {
            last = screen;
            still_since = Instant::now();
        } else if !last.is_empty() && still_since.elapsed() >= FIRST_SCREEN_SETTLED {
            break;
        }
    }
    last.to_lowercase().contains("trust this folder")
}

#[derive(Clone)]
pub(crate) struct StartAgent;

/// Starts Claude Code in a new terminal tab in a worktree, on this machine or
/// on an SSH host, and gives it `message`, then returns without waiting for
/// it to finish. The person can watch the agent in its tab and take over at
/// any time.
///
/// A message longer than one line is written to a file under `.bench/` in the
/// worktree and the agent is told to read it, so write a complete brief: the
/// goal, what is done already, constraints, and what to hand back.
///
/// With `report_back` (the default), each time the agent finishes a turn
/// Bench writes its reply to `.bench/reports/` in your folder and tells you
/// where, even if you have ended your own turn. Use `wait_for_agent` to wait
/// for it instead. The agent's permission prompts go to the person, not to
/// you.
///
/// `bench: set up Claude` must have been run on the worktree's machine, and
/// at most the number of agents set in `agents.max_running_agents` may run at
/// once, counted across machines.
#[derive(Deserialize, JsonSchema)]
pub(crate) struct StartAgentInput {
    /// The worktree's directory, as `list_projects` or `board` gives it.
    worktree: String,
    /// The SSH host the worktree is on, as `list_projects` gives it, or
    /// `local` for this machine. Defaults to your own machine.
    #[serde(default)]
    host: Option<String>,
    /// The task for the agent.
    message: String,
    /// Have Bench tell you each time the agent finishes a turn. Defaults to
    /// true.
    #[serde(default)]
    report_back: Option<bool>,
}

#[derive(Serialize, JsonSchema)]
pub(crate) struct StartAgentOutput {
    /// The agent's id, for the other agent tools.
    agent: String,
    /// The SSH host it runs on, or null for this machine.
    host: Option<String>,
    /// Pass it to `wait_for_agent` as `after_turn` to wait for the reply to
    /// this message.
    turn: u64,
    /// What it was given, or null when it was started without a message.
    sent: Option<Sent>,
    /// Whether its transcript showed it had taken the message within a few
    /// seconds. When false it may still be starting: check its `state` and
    /// `read_agent` before sending the message again.
    taken: bool,
}

impl McpServerTool for StartAgent {
    type Input = StartAgentInput;
    type Output = StartAgentOutput;

    const NAME: &'static str = "start_agent";

    fn annotations(&self) -> ToolAnnotations {
        ToolAnnotations {
            title: None,
            read_only_hint: Some(false),
            destructive_hint: Some(false),
            idempotent_hint: Some(false),
            open_world_hint: Some(false),
        }
    }

    async fn run(
        &self,
        input: Self::Input,
        context: ToolContext,
        cx: &mut AsyncApp,
    ) -> Result<ToolResponse<Self::Output>> {
        let root = PathBuf::from(&input.worktree);
        cx.update(|cx| ensure_room_for_an_agent(cx))?;
        let (window, workspace, host) =
            open_worktree(&root, input.host.as_deref(), &context, cx).await?;
        respond(
            launch(
                window,
                workspace,
                root,
                host,
                Some(input.message),
                input.report_back.unwrap_or(true),
                &context,
                cx,
            )
            .await?,
        )
    }
}

/// Fails when as many agents run as `agents.max_running_agents` allows.
pub(crate) fn ensure_room_for_an_agent(cx: &App) -> Result<()> {
    let running = AgentTracker::try_global(cx).map_or(0, |tracker| tracker.read(cx).summary().total());
    let limit = AgentSettings::get_global(cx).max_running_agents;
    anyhow::ensure!(
        running < limit,
        "{running} agents are running, and `agents.max_running_agents` allows {limit}. Wait for \
         one to finish, or ask the person to raise the limit."
    );
    Ok(())
}

/// Starts Claude in a terminal of `workspace`, the worktree at `root` on
/// `host`, gives it `message` and waits a little for it to take it.
pub(crate) async fn launch(
    window: WindowHandle<MultiWorkspace>,
    workspace: Entity<Workspace>,
    root: PathBuf,
    host: Option<String>,
    message: Option<String>,
    report_back: bool,
    context: &ToolContext,
    cx: &mut AsyncApp,
) -> Result<StartAgentOutput> {
    let parent = cx.update(|cx| {
        caller_terminal(context, cx).map(|terminal| Parent {
            terminal: terminal.downgrade(),
            directory: context.client_directory.clone().unwrap_or_default(),
        })
    });
    let machine = workspace.read_with(cx, |workspace, cx| {
        match workspace.project().read(cx).remote_client() {
            Some(client) => Machine::Host(client),
            None => Machine::Local,
        }
    });
    let set_up = match &machine {
        Machine::Local => {
            cx.background_spawn(async { claude_setup::is_set_up() })
                .await
        }
        Machine::Host(client) => claude_setup::is_set_up_on_host(client, cx).await?,
    };
    anyhow::ensure!(
        set_up,
        "Claude Code isn't set up for Bench's agents on {}. Ask the person to run `bench: set up \
         Claude` from the command palette{}.",
        host.as_deref().unwrap_or("this machine"),
        if host.is_some() {
            " with a project on that host open"
        } else {
            ""
        }
    );

    let terminal = cx
        .update_window(window.into(), |_, window, cx| {
            let workspace = workspace.downgrade();
            let root = root.clone();
            window.spawn(cx, async move |cx| {
                agent_ui::start_claude(&workspace, root, cx).await
            })
        })?
        .await?;
    let id = terminal.entity_id();
    let agent = agent_id(id);

    anyhow::ensure!(
        !wait_for_first_screen(&terminal, cx).await,
        "Claude started as {agent} but is asking the person whether to trust {}. It has not been \
         given the message; ask the person to answer it, or to run `bench: set up Claude` with \
         the project open, which trusts every project open in Bench and their worktrees.",
        root.display()
    );

    cx.update(|cx| {
        register_child(
            Child {
                terminal: terminal.downgrade(),
                parent,
                worktree: root.clone(),
                report_back,
                reported_turns: 0,
            },
            cx,
        )
    });

    let turn = cx.update(|cx| turns(id, cx));
    let Some(message) = message else {
        return Ok(StartAgentOutput {
            agent,
            host,
            turn,
            sent: None,
            taken: false,
        });
    };
    let sent = deliver(&terminal, &machine, &root, &message, cx)
        .await
        .with_context(|| format!("Claude started as {agent}, but the message wasn't sent"))?;
    let taken = wait_for_prompt(id, turn, cx).await;
    Ok(StartAgentOutput {
        agent,
        host,
        turn,
        sent: Some(sent),
        taken,
    })
}

fn register_child(child: Child, cx: &mut App) {
    if child.report_back
        && cx
            .try_global::<Lineage>()
            .is_none_or(|lineage| lineage._tracker.is_none())
        && let Some(tracker) = AgentTracker::try_global(cx)
    {
        let subscription = cx.observe(&tracker, |_, cx| report_finished_turns(cx));
        cx.default_global::<Lineage>()._tracker = Some(subscription);
    }
    let Some(terminal) = child.terminal.upgrade() else {
        return;
    };
    cx.default_global::<Lineage>()
        .children
        .insert(terminal.entity_id(), child);
}

/// Tells the parent of every `report_back` agent that has finished a turn
/// since the last report what it wrote back.
fn report_finished_turns(cx: &mut App) {
    let Some(tracker) = AgentTracker::try_global(cx) else {
        return;
    };
    let Some(lineage) = cx.try_global::<Lineage>() else {
        return;
    };
    let mut reports = Vec::new();
    for (id, child) in &lineage.children {
        if !child.report_back {
            continue;
        }
        let tracker = tracker.read(cx);
        let Some(agent) = tracker.agent(*id) else {
            continue;
        };
        let Some(activity) = agent.activity else {
            continue;
        };
        if agent.state == AgentState::Idle
            && activity.turn_finished
            && activity.prompts > child.reported_turns
        {
            reports.push((
                *id,
                activity.prompts,
                activity.reply.clone().unwrap_or_default(),
            ));
        }
    }

    for (id, turn, reply) in reports {
        let Some(child) = cx.default_global::<Lineage>().children.get_mut(&id) else {
            continue;
        };
        child.reported_turns = turn;
        let worktree = child.worktree.clone();
        let parent = child.parent.clone();
        report(id, turn, worktree, reply, parent, cx);
    }

    cx.default_global::<Lineage>()
        .children
        .retain(|_, child| child.terminal.upgrade().is_some());
}

fn report(
    child: EntityId,
    turn: u64,
    worktree: PathBuf,
    reply: SharedString,
    parent: Option<Parent>,
    cx: &mut App,
) {
    let agent = agent_id(child);
    let worktree_name = worktree
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| worktree.display().to_string());
    let parent_terminal = parent
        .as_ref()
        .and_then(|parent| parent.terminal.upgrade())
        .filter(|terminal| agent_ui::runs_claude(terminal.read(cx)));
    let (Some(parent), Some(parent_terminal)) = (parent, parent_terminal) else {
        cx.show_system_notification(SystemNotification {
            tag: format!("agent-report:{agent}").into(),
            title: format!("The agent in {worktree_name} finished").into(),
            body: "The agent that started it is gone, so nobody was told.".into(),
            actions: Vec::new(),
        });
        return;
    };

    let contents = format!(
        "# Turn {turn} of agent {agent}\n\nWorktree: {}\n\n{}\n",
        worktree.display(),
        if reply.is_empty() {
            "(It finished the turn without writing anything back.)"
        } else {
            reply.as_ref()
        }
    );
    let machine = match machine_of(&parent_terminal, cx) {
        Ok(machine) => machine,
        Err(error) => {
            log::error!("reporting {agent}'s turn: {error:#}");
            cx.show_system_notification(SystemNotification {
                tag: format!("agent-report:{agent}").into(),
                title: format!("The agent in {worktree_name} finished").into(),
                body: "Bench couldn't reach the host of the agent that started it.".into(),
                actions: Vec::new(),
            });
            return;
        }
    };
    cx.spawn(async move |cx| {
        let prefix = format!("{agent}-turn-{turn}-");
        let path = write_bench_file_on(
            &machine,
            &parent.directory,
            "reports",
            &prefix,
            &contents,
            cx,
        )
        .await?;
        parent_terminal.update(cx, |terminal, _| {
            terminal.paste(&format!(
                "Agent {agent} in {worktree_name} finished a turn: read {}",
                path.display()
            ));
            terminal.input(&b"\r"[..]);
        });
        anyhow::Ok(())
    })
    .detach_and_log_err(cx);
}

#[derive(Clone)]
pub(crate) struct SendToAgent;

/// Sends a message to an agent started with `start_agent`, or to any Claude
/// running in one of Bench's terminals, on this machine or an SSH host. If it
/// is in the middle of a turn, Claude queues the message and takes it after
/// the turn. A message longer than one line is written to a file under
/// `.bench/messages/` in its worktree, and the agent is told to read it.
///
/// An agent that `start_agent` or `create_worktree` just started has been
/// given its task already, even while its state is `starting`: check
/// `read_agent` rather than sending the task again.
#[derive(Deserialize, JsonSchema)]
pub(crate) struct SendToAgentInput {
    /// The agent's id, such as `terminal-42`, from `start_agent` or from a
    /// worktree's `agents` in `list_projects`.
    agent: String,
    message: String,
}

#[derive(Serialize, JsonSchema)]
pub(crate) struct SendToAgentOutput {
    /// Pass it to `wait_for_agent` as `after_turn` to wait for the reply to
    /// this message. It is also how many prompts the agent had been given.
    turn: u64,
    /// What the agent was doing when the message was sent: `starting`
    /// (running, but not given a prompt yet), `idle`, `working` or
    /// `needs_input`.
    state: Option<&'static str>,
    /// What was typed into the agent and submitted.
    sent: Sent,
}

impl McpServerTool for SendToAgent {
    type Input = SendToAgentInput;
    type Output = SendToAgentOutput;

    const NAME: &'static str = "send_to_agent";

    fn annotations(&self) -> ToolAnnotations {
        ToolAnnotations {
            title: None,
            read_only_hint: Some(false),
            destructive_hint: Some(false),
            idempotent_hint: Some(false),
            open_world_hint: Some(false),
        }
    }

    async fn run(
        &self,
        input: Self::Input,
        _context: ToolContext,
        cx: &mut AsyncApp,
    ) -> Result<ToolResponse<Self::Output>> {
        let (terminal, machine, directory, turn, state) = cx.update(|cx| {
            let terminal = agent_terminal(&input.agent, cx)?;
            let id = terminal.entity_id();
            let directory = cx
                .try_global::<Lineage>()
                .and_then(|lineage| Some(lineage.children.get(&id)?.worktree.clone()))
                .or_else(|| terminal.read(cx).working_directory())
                .context("Bench doesn't know which folder the agent is in")?;
            let machine = machine_of(&terminal, cx)?;
            anyhow::Ok((terminal, machine, directory, turns(id, cx), state_of(id, cx)))
        })?;
        let sent = deliver(&terminal, &machine, &directory, &input.message, cx).await?;
        respond(SendToAgentOutput { turn, state, sent })
    }
}

#[derive(Clone)]
pub(crate) struct WaitForAgent;

/// Waits for an agent to finish a turn or to stop for the person, up to
/// `timeout_seconds` (at most 50). Call it again to keep waiting. Returns the
/// agent's reply once a turn after `after_turn` has finished, or the question
/// it is asking the person. An agent waiting on the person needs them: use
/// `focus_worktree` to show it to them.
#[derive(Deserialize, JsonSchema)]
pub(crate) struct WaitForAgentInput {
    /// The agent's id, such as `terminal-42`.
    agent: String,
    /// The `turn` that `start_agent` or `send_to_agent` returned. Without it,
    /// any finished turn counts, including one that ended before the call.
    #[serde(default)]
    after_turn: Option<u64>,
    #[serde(default)]
    timeout_seconds: Option<u64>,
}

#[derive(Serialize, JsonSchema)]
pub(crate) struct WaitForAgentOutput {
    /// `starting` (running, but not given a prompt yet), `idle`, `working`
    /// or `needs_input`.
    state: &'static str,
    /// Whether the call ran out of time with the agent still working.
    timed_out: bool,
    /// The agent's reply to its latest prompt, once that turn has finished.
    reply: Option<String>,
    /// What the agent is asking the person, while it waits on them, when
    /// Claude Code's hooks have said.
    question: Option<String>,
    /// The agent's latest turn. Pass it as `after_turn` to wait for the next.
    turn: u64,
}

impl McpServerTool for WaitForAgent {
    type Input = WaitForAgentInput;
    type Output = WaitForAgentOutput;

    const NAME: &'static str = "wait_for_agent";

    fn annotations(&self) -> ToolAnnotations {
        read_only()
    }

    async fn run(
        &self,
        input: Self::Input,
        context: ToolContext,
        cx: &mut AsyncApp,
    ) -> Result<ToolResponse<Self::Output>> {
        let timeout = input
            .timeout_seconds
            .map_or(MAX_WAIT, Duration::from_secs)
            .min(MAX_WAIT);
        let id = cx.update(|cx| {
            let terminal = agent_terminal(&input.agent, cx)?;
            let id = terminal.entity_id();
            if let Some(caller) = caller_terminal(&context, cx) {
                anyhow::ensure!(
                    !is_ancestor(id, caller.entity_id(), cx),
                    "{} started you, directly or through other agents, so waiting for it \
                     would wait forever. End your turn instead.",
                    input.agent
                );
            }
            anyhow::Ok(id)
        })?;

        let started = Instant::now();
        loop {
            let output = cx.update(|cx| {
                let tracker =
                    AgentTracker::try_global(cx).context("Bench is not tracking agents")?;
                let tracker = tracker.read(cx);
                let agent = tracker
                    .agent(id)
                    .with_context(|| format!("{} is no longer running Claude", input.agent))?;
                let activity = agent.activity;
                let turn = activity.map_or(0, |activity| activity.prompts);
                let finished = activity.is_some_and(|activity| {
                    activity.turn_finished
                        && input.after_turn.is_none_or(|after| activity.prompts > after)
                });
                let output = WaitForAgentOutput {
                    state: state_name(agent.state, turn),
                    timed_out: false,
                    reply: activity
                        .filter(|_| finished)
                        .and_then(|activity| Some(activity.reply.as_ref()?.to_string())),
                    question: agent.question.as_ref().map(ToString::to_string),
                    turn,
                };
                let done = agent.state == AgentState::NeedsInput
                    || (agent.state == AgentState::Idle && finished);
                anyhow::Ok(done.then_some(output))
            })?;
            if let Some(output) = output {
                return respond(output);
            }
            if started.elapsed() >= timeout {
                let output = cx.update(|cx| {
                    let tracker = AgentTracker::try_global(cx)?;
                    let tracker = tracker.read(cx);
                    let agent = tracker.agent(id)?;
                    let turn = agent.activity.map_or(0, |activity| activity.prompts);
                    Some(WaitForAgentOutput {
                        state: state_name(agent.state, turn),
                        timed_out: true,
                        reply: None,
                        question: None,
                        turn,
                    })
                });
                return respond(
                    output.with_context(|| format!("{} is no longer running Claude", input.agent))?,
                );
            }
            cx.background_executor().timer(WAIT_POLL).await;
        }
    }
}

/// Whether `agent` started `descendant`, directly or through other agents.
fn is_ancestor(agent: EntityId, descendant: EntityId, cx: &App) -> bool {
    let Some(lineage) = cx.try_global::<Lineage>() else {
        return false;
    };
    let mut current = descendant;
    for _ in 0..lineage.children.len() {
        let Some(parent) = lineage
            .children
            .get(&current)
            .and_then(|child| child.parent.as_ref())
            .and_then(|parent| parent.terminal.upgrade())
        else {
            return false;
        };
        if parent.entity_id() == agent {
            return true;
        }
        current = parent.entity_id();
    }
    false
}

#[derive(Clone)]
pub(crate) struct ReadAgent;

/// Reads an agent's conversation: the prompts it was given, what it wrote
/// back and the tools it used, oldest first. Pass the `cursor` from the last
/// call to read on from there; the first call returns the most recent entries.
#[derive(Deserialize, JsonSchema)]
pub(crate) struct ReadAgentInput {
    /// The agent's id, such as `terminal-42`.
    agent: String,
    #[serde(default)]
    cursor: Option<u64>,
}

#[derive(Serialize, JsonSchema)]
pub(crate) struct ReadAgentOutput {
    entries: Vec<ConversationEntryOutput>,
    /// How many earlier entries were left out to keep the answer short.
    skipped: usize,
    /// Pass it to the next call to read on from here.
    cursor: u64,
    /// Why there is nothing to read yet, when there isn't: Claude Code
    /// writes its transcript once the agent has its first prompt.
    reason: Option<&'static str>,
}

#[derive(Serialize, JsonSchema)]
pub(crate) struct ConversationEntryOutput {
    /// `prompt`, `reply` or `tool`.
    kind: &'static str,
    text: String,
}

impl McpServerTool for ReadAgent {
    type Input = ReadAgentInput;
    type Output = ReadAgentOutput;

    const NAME: &'static str = "read_agent";

    fn annotations(&self) -> ToolAnnotations {
        read_only()
    }

    async fn run(
        &self,
        input: Self::Input,
        _context: ToolContext,
        cx: &mut AsyncApp,
    ) -> Result<ToolResponse<Self::Output>> {
        let offset = input.cursor.unwrap_or(0);
        let read = cx.update(|cx| {
            let terminal = agent_terminal(&input.agent, cx)?;
            let tracker = AgentTracker::try_global(cx).context("Bench is not tracking agents")?;
            let tracker = tracker.read(cx);
            if tracker.transcript_path(terminal.entity_id()).is_none() {
                return anyhow::Ok(None);
            }
            anyhow::Ok(Some(tracker.conversation(terminal.entity_id(), offset, cx)))
        })?;
        let Some(read) = read else {
            return respond(ReadAgentOutput {
                entries: Vec::new(),
                skipped: 0,
                cursor: offset,
                reason: Some(
                    "Bench hasn't found the agent's transcript yet. An agent has none until it \
                     takes its first prompt; one that was just given a prompt gets it within \
                     seconds.",
                ),
            });
        };
        let (entries, cursor) = read
            .await
            .with_context(|| format!("reading {}'s conversation", input.agent))?;
        let skipped = entries.len().saturating_sub(MAX_ENTRIES);
        let entries = entries
            .into_iter()
            .skip(skipped)
            .map(|entry| ConversationEntryOutput {
                kind: match entry.kind {
                    ConversationKind::Prompt => "prompt",
                    ConversationKind::Reply => "reply",
                    ConversationKind::ToolCall => "tool",
                },
                text: truncate(entry.text, MAX_ENTRY_CHARS),
            })
            .collect();
        respond(ReadAgentOutput {
            entries,
            skipped,
            cursor,
            reason: None,
        })
    }
}

fn truncate(text: String, limit: usize) -> String {
    match text.char_indices().nth(limit) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text,
    }
}

#[derive(Clone)]
pub(crate) struct InterruptAgent;

/// Stops what an agent is doing, as pressing Escape in its tab does. It
/// keeps running and waits for its next message. With `descendants`, the
/// agents it started, and theirs, are interrupted too.
#[derive(Deserialize, JsonSchema)]
pub(crate) struct InterruptAgentInput {
    /// The agent's id, such as `terminal-42`.
    agent: String,
    #[serde(default)]
    descendants: bool,
}

#[derive(Serialize, JsonSchema)]
pub(crate) struct InterruptAgentOutput {
    /// Every agent that was interrupted.
    interrupted: Vec<String>,
}

impl McpServerTool for InterruptAgent {
    type Input = InterruptAgentInput;
    type Output = InterruptAgentOutput;

    const NAME: &'static str = "interrupt_agent";

    fn annotations(&self) -> ToolAnnotations {
        ToolAnnotations {
            title: None,
            read_only_hint: Some(false),
            destructive_hint: Some(false),
            idempotent_hint: Some(true),
            open_world_hint: Some(false),
        }
    }

    async fn run(
        &self,
        input: Self::Input,
        _context: ToolContext,
        cx: &mut AsyncApp,
    ) -> Result<ToolResponse<Self::Output>> {
        let interrupted = cx.update(|cx| {
            let terminal = agent_terminal(&input.agent, cx)?;
            let mut terminals = vec![terminal.clone()];
            if input.descendants {
                terminals.extend(descendants(terminal.entity_id(), cx));
            }
            let mut interrupted = Vec::new();
            for terminal in terminals {
                if !agent_ui::runs_claude(terminal.read(cx)) {
                    continue;
                }
                terminal.update(cx, |terminal, _| terminal.input(&b"\x1b"[..]));
                interrupted.push(agent_id(terminal.entity_id()));
            }
            anyhow::Ok(interrupted)
        })?;
        respond(InterruptAgentOutput { interrupted })
    }
}

/// The agents `agent` started, and the ones they started, while they run.
fn descendants(agent: EntityId, cx: &App) -> Vec<Entity<Terminal>> {
    let Some(lineage) = cx.try_global::<Lineage>() else {
        return Vec::new();
    };
    let mut found: Vec<Entity<Terminal>> = Vec::new();
    let mut parents = vec![agent];
    while let Some(parent) = parents.pop() {
        for child in lineage.children.values() {
            let is_child = child
                .parent
                .as_ref()
                .and_then(|parent| parent.terminal.upgrade())
                .is_some_and(|terminal| terminal.entity_id() == parent);
            let Some(terminal) = child.terminal.upgrade() else {
                continue;
            };
            if is_child && !found.iter().any(|known| known.entity_id() == terminal.entity_id()) {
                parents.push(terminal.entity_id());
                found.push(terminal);
            }
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agent_ids_round_trip() -> Result<()> {
        let id = EntityId::from(42u64);
        assert_eq!(parse_agent_id(&agent_id(id))?, id);
        assert!(parse_agent_id("session-abc").is_err());
        assert!(parse_agent_id("terminal-").is_err());
        Ok(())
    }

    #[test]
    fn an_idle_agent_without_a_prompt_is_starting() {
        assert_eq!(state_name(AgentState::Idle, 0), "starting");
        assert_eq!(state_name(AgentState::Idle, 1), "idle");
        assert_eq!(state_name(AgentState::Working, 0), "working");
        assert_eq!(state_name(AgentState::NeedsInput, 0), "needs_input");
    }

    #[test]
    fn a_long_entry_is_cut_on_a_character_boundary() {
        assert_eq!(truncate("héllo".to_owned(), 2), "hé…");
        assert_eq!(truncate("hi".to_owned(), 2), "hi");
    }

    #[gpui::test]
    async fn bench_folder_is_excluded_once(cx: &mut gpui::TestAppContext) {
        cx.executor().allow_parking();
        let directory = tempfile::tempdir().expect("failed to create a repository directory");
        let root = directory.path().to_path_buf();
        let init = util::command::new_command("git")
            .arg("init")
            .arg("-q")
            .arg(&root)
            .output()
            .await
            .expect("failed to run git");
        assert!(init.status.success(), "git init failed");

        let first = write_bench_file(&root, "messages", "terminal-1-", "brief")
            .await
            .expect("failed to write the first message");
        let second = write_bench_file(&root, "messages", "terminal-1-", "another")
            .await
            .expect("failed to write the second message");

        assert_eq!(first, root.join(".bench/messages/terminal-1-1.md"));
        assert_eq!(second, root.join(".bench/messages/terminal-1-2.md"));
        let exclude = std::fs::read_to_string(root.join(".git/info/exclude"))
            .expect("git init should have written info/exclude");
        assert_eq!(exclude.matches("/.bench/").count(), 1);
    }
}
