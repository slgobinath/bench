//! The worktree panel: every worktree of every open repository as a row.
//!
//! Bench's window already holds one [`Workspace`] per open worktree — that is
//! [`MultiWorkspace`], and it is Zed's, not ours. What Zed does not do is show
//! them: its sidebar lists *projects*, and a project's other worktrees live
//! behind an overflow menu, one checkmark deep. This panel is the same data
//! drawn as a tree, so switching between four worktrees of one repository is a
//! click rather than a menu.
//!
//! The rows are not limited to what the window has open, in either direction.
//! Which projects and worktrees exist is the question the panel answers, so an
//! unopened one is a row too — dimmed, and clicking it opens it. The projects
//! are the window's own project groups, which outlive the workspaces that were
//! opened for them and survive a restart. A project's worktrees come off its
//! repository snapshot while it has a workspace open, and off git itself while
//! it does not; see [`WorktreePanel::discover`].
//!
//! It is a dock [`Panel`] rather than a bespoke sidebar, which is what keeps it
//! cheap to carry: position, resizing, width persistence, focus and
//! serialization are all Zed's, and this crate touches `workspace` not at all.
//!
//! The tree is derived on every render rather than cached. `MultiWorkspace` is
//! the only owner of the workspace and project list, and a second copy of it
//! here would be a second thing to keep honest.

mod board;
mod worktree_switcher;

pub use board::{BoardCheckout, BoardEntry, BoardView, OpenBoard};

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use agent_tracker::{
    AgentState, AgentSummary, AgentTracker, AgentsChanged, ClaudeModel, Phase, agent_state_color,
};
use anyhow::{Context as _, Result, anyhow};
use git::repository::{CreateWorktreeTarget, GitRepository, RepoPath, Worktree as GitWorktree};
use git_ui_core::pull_request_color::pull_request_color;
use github_cli::{self, PullRequest, PullRequestState};
use gpui::{
    Animation, AnimationExt as _, AnyElement, App, AsyncWindowContext, ClipboardItem, Context,
    DismissEvent, Entity, EventEmitter, FocusHandle, Focusable, Global, ScrollHandle, Stateful,
    Task, Transformation, WeakEntity, Window, actions, percentage, prelude::*, svg,
};
use linear::{Issue, Linear, LinearEvent, StateType};
use project::{
    Fs, ProjectGroupKey, discover_root_repo_common_dir, git_store::Repository,
    git_store::linked_worktree_short_name, repo_identity_path_if_local,
};
use remote::{RemoteConnectionIdentity, RemoteConnectionOptions, SshConnectionOptions};
use settings::Settings as _;
use ui::{
    Checkbox, CommonAnimationExt as _, ContextMenu, Label, ListItem, ListItemSpacing, PopoverMenu,
    TintColor, Tooltip, prelude::*,
};
use ui_input::{ErasedEditor, InputField};
use util::ResultExt as _;
use util::path_list::PathList;
use util::paths::home_dir;
use util::rel_path::RelPath;
use util::shell::ShellKind;
use workspace::{
    ModalView, MultiWorkspace, MultiWorkspaceEvent, OpenMode, RemovalIntent, Workspace,
    dock::{DockPosition, Panel, PanelEvent, PanelSizeState},
};
use worktree_metadata::{
    HUE_NAMES, HUES, LinearTeam, LinkedIssue, MetadataChanged, WorktreeMetadataStore, hue_color,
};

actions!(
    worktree_panel,
    [
        /// Opens the worktree panel, or moves focus into it if it is already
        /// open.
        ToggleFocus,
        /// Opens or closes the worktree panel.
        Toggle,
        /// Moves focus to the worktree panel's filter box.
        FocusFilter,
        /// Opens a palette of the open worktrees, most recently shown first.
        OpenSwitcher,
    ]
);

/// Which linked worktrees the panel lists. See the `worktree_panel` section of
/// the settings file.
#[derive(Clone, Debug, PartialEq, settings::RegisterSetting)]
pub struct WorktreePanelSettings {
    /// As written, with any `~` left in: it stands for the home directory of
    /// the host the worktree is on, which differs between projects.
    pub include: Vec<String>,
    pub exclude: Vec<String>,
}

impl WorktreePanelSettings {
    /// Whether a linked worktree at `path` is one the settings allow.
    ///
    /// Other tools keep worktrees of the same repositories in directories of
    /// their own, and every one of them is in `git worktree list`. These lists
    /// are how a user keeps those out of a panel that is about Bench's.
    ///
    /// `home` is that of the worktree's host. When it is not known, an entry
    /// starting with `~` cannot be placed, and is taken to include every
    /// worktree and exclude none: a worktree listed that should not have been
    /// is a nuisance, one hidden that should not have been looks lost.
    fn allows(&self, path: &Path, home: Option<&Path>) -> bool {
        let inside = |entry: &String| expand_path(entry, home).map(|root| path.starts_with(root));
        let included = self.include.is_empty()
            || self
                .include
                .iter()
                .any(|entry| inside(entry).unwrap_or(true));
        included
            && !self
                .exclude
                .iter()
                .any(|entry| inside(entry).unwrap_or(false))
    }
}

impl settings::Settings for WorktreePanelSettings {
    fn from_settings(content: &settings::SettingsContent) -> Self {
        let panel = content.worktree_panel.clone().unwrap_or_default();
        Self {
            include: panel.include.unwrap_or_default(),
            exclude: panel.exclude.unwrap_or_default(),
        }
    }
}

/// `path` with a leading `~` made `home`, or `None` if it has one and `home`
/// is not known.
fn expand_path(path: &str, home: Option<&Path>) -> Option<PathBuf> {
    match path.strip_prefix('~') {
        Some(rest) if rest.is_empty() || rest.starts_with('/') => {
            Some(home?.join(rest.trim_start_matches('/')))
        }
        _ => Some(PathBuf::from(path)),
    }
}

pub fn init(cx: &mut App) {
    board::init(cx);
    cx.observe_new(|workspace: &mut Workspace, _, _| {
        workspace.register_action(|workspace, _: &ToggleFocus, window, cx| {
            workspace.toggle_panel_focus::<WorktreePanel>(window, cx);
        });
        workspace.register_action(|workspace, _: &Toggle, window, cx| {
            if !workspace.toggle_panel_focus::<WorktreePanel>(window, cx) {
                workspace.close_panel::<WorktreePanel>(window, cx);
            }
        });
        workspace.register_action(|workspace, _: &OpenSwitcher, window, cx| {
            worktree_switcher::open(workspace, window, cx);
        });
        // Deferred because working out which projects there are to create
        // in reads every workspace of the window, this one included, and an
        // action handler holds this one's lease.
        workspace.register_action(|workspace, action: &linear::CreateWorktree, window, cx| {
            let Some(panel) = workspace.panel::<WorktreePanel>(cx) else {
                return;
            };
            let identifier = SharedString::from(action.identifier.clone());
            let start_agent = action.start_agent;
            window.defer(cx, move |window, cx| {
                panel.update(cx, |panel, cx| {
                    panel.add_worktree_for_issue(identifier, start_agent, window, cx);
                });
            });
        });
    })
    .detach();
}

/// One repository and every worktree of it, open or not.
struct RepositoryRow {
    key: ProjectGroupKey,
    name: SharedString,
    /// Whether the window has a workspace open for any of its worktrees. A
    /// project that is only a row still belongs in the panel — it is one the
    /// user added — but it is not one of the window's own.
    is_open: bool,
    /// The repository new worktrees are made in, which only an open project
    /// has: making one is something the repository does, and a project that is
    /// just a row has no repository entity behind it.
    repository: Option<Entity<Repository>>,
    worktrees: Vec<WorktreeRow>,
}

impl RepositoryRow {
    /// The repository's own checkout, which is the one worktree every project
    /// has for as long as it is a project.
    fn main_root(&self) -> Option<PathBuf> {
        self.worktrees
            .iter()
            .find(|worktree| worktree.is_main)
            .and_then(|worktree| worktree.root.clone())
    }
}

/// A project as [`WorktreePanel::projects`] reports it.
pub struct ProjectListing {
    pub name: SharedString,
    /// The remote host the project is on, by its connection's name, or
    /// `None` for this machine.
    pub host: Option<SharedString>,
    /// The project's main checkout, which is what
    /// [`WorktreePanel::create_worktree_in_project`] takes to name it.
    pub root: Option<PathBuf>,
    /// Whether the window has a workspace open for any of its worktrees.
    pub is_open: bool,
    /// The Linear team whose issues are worked on in this project.
    pub linear_team: Option<LinearTeam>,
    pub worktrees: Vec<WorktreeListing>,
}

/// A worktree as [`WorktreePanel::projects`] reports it.
pub struct WorktreeListing {
    pub name: SharedString,
    pub root: Option<PathBuf>,
    pub branch: Option<SharedString>,
    pub title: Option<SharedString>,
    pub is_open: bool,
    pub is_main: bool,
    /// Whether it is the worktree the window is showing.
    pub is_active: bool,
    pub agents: AgentSummary,
    pub processes: Vec<SharedString>,
    /// The worktree's colour, as one of [`worktree_metadata::HUES`].
    pub hue: Option<u8>,
    /// The identifier of the worktree's Linear issue, such as `ENG-123`.
    pub issue: Option<SharedString>,
    pub pull_request: Option<PullRequestState>,
    /// How many entries `git status` lists.
    pub changes: usize,
    /// How far the branch is ahead of its upstream, when it has one.
    pub ahead: Option<u32>,
}

/// What became of a worktree the user was asked to delete.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum WorktreeDeletion {
    Deleted,
    /// The user said no, to deleting it or to closing a file with unsaved
    /// changes in it.
    Declined,
}

/// What creating a worktree does when a branch of its name already exists.
#[derive(Clone, Copy)]
enum ExistingBranch {
    /// Ask the user whether to use it or replace it.
    Ask,
    Use,
    Refuse,
}

/// One worktree of a repository.
struct WorktreeRow {
    /// The project group the worktree belongs to, which is what opens it when
    /// its project has no workspace to switch from.
    key: ProjectGroupKey,
    /// The [`Workspace`] showing this worktree, when the window has it open.
    /// `None` is a worktree that exists in the repository but is not open —
    /// clicking it opens it.
    workspace: Option<Entity<Workspace>>,
    /// The linked worktree's own directory name, or `main` for the repository's
    /// original checkout.
    name: SharedString,
    /// This worktree's root, absent for a workspace holding no folder.
    root: Option<PathBuf>,
    /// A workspace already showing this repository, which is what opening an
    /// unopened worktree switches from. Every group has one: the groups are
    /// built out of the window's open workspaces.
    switch_from: Option<Entity<Workspace>>,
    /// The repository this worktree belongs to, which is what deletes it.
    /// Absent for a row the repository's own list did not account for.
    repository: Option<Entity<Repository>>,
    /// The repository's own checkout cannot be deleted — git refuses, and it
    /// is the thing the others are linked to — so it gets no delete button.
    is_main: bool,
    is_active: bool,
    /// What became of the pull request opened from this worktree's branch,
    /// when there is one; see [`WorktreePanel::scan_pull_requests`].
    pull_request: Option<PullRequestState>,
    /// The agents running in this worktree's terminals, counted by what they
    /// are doing.
    agents: AgentSummary,
    /// The models those agents are using, each once; see
    /// [`agent_tracker::claude_model`].
    models: Vec<ClaudeModel>,
    /// The commands running in this worktree's terminals that are not agents:
    /// dev servers, builds and the like; see
    /// [`agent_tracker::AgentTracker::processes_for`].
    processes: Vec<SharedString>,
    /// The branch this worktree has checked out; see [`RowPlan::branch`].
    branch: Option<SharedString>,
    /// The issue Bench made this worktree for, as it stored it. It outlives
    /// the issue's identifier, which the branch name only has a copy of.
    linked_issue: Option<LinkedIssue>,
    /// The worktree's Linear issue, once Linear has said which that is: the
    /// one it was made for, or else the one its branch is named after. See
    /// [`Linear::look_up_ids`] and [`Linear::look_up_branches`].
    issue: Option<Arc<Issue>>,
    /// The title stored for the worktree, which its card leads with; see
    /// [`worktree_metadata::WorktreeMetadata::title`].
    title: Option<SharedString>,
    /// What git says about the worktree's files and branch; see
    /// [`WorktreePanel::scan_statuses`]. Default until it has said.
    status: WorktreeStatus,
    /// When an agent in this worktree last did anything; see
    /// [`AgentTracker::last_active_for`].
    last_active: Option<SystemTime>,
    /// What the agent here that wants you most is doing; see
    /// [`AgentTracker::phase_for`].
    phase: Option<Phase>,
    /// Where the user dragged the worktree to among its project's; see
    /// [`worktree_metadata::WorktreeMetadata::order`].
    order: Option<u32>,
}

/// What is known about one project's pull requests; see
/// [`WorktreePanel::scan_pull_requests`].
enum PullRequestScan {
    /// The first scan of this project is running. Nothing is drawn from it
    /// until it lands, which is why a refresh keeps the old answer instead of
    /// going back through here.
    Pending { _scan: Task<()> },
    Found {
        /// The state of each branch's pull request, by branch name. A branch
        /// with no pull request is absent rather than present and empty.
        by_branch: HashMap<SharedString, PullRequestState>,
        /// When this was asked, which is what [`PULL_REQUEST_REFRESH`] is
        /// measured from.
        at: Instant,
        /// A refresh in flight. The answer already found stays on screen until
        /// it lands, because a colour that blinks off every five minutes would
        /// be worse than one that is briefly five minutes old.
        _refresh: Option<Task<()>>,
    },
}

/// How long a project's pull request states are trusted before they are asked
/// for again.
///
/// A pull request merges while Bench is open, and the icon that said "open"
/// should not keep saying it for the rest of the session. Long enough that the
/// panel is not a source of `gh` processes, short enough that a merge shows up
/// while you still remember making it.
const PULL_REQUEST_REFRESH: Duration = Duration::from_secs(300);

/// A [`Workspace`] in the window, with the worktree root it is showing.
struct OpenWorktree {
    workspace: Entity<Workspace>,
    root: Option<PathBuf>,
}

/// What the panel knows about the worktrees of a project the window has no
/// workspace open for; see [`WorktreePanel::discover`].
enum Discovery {
    /// The first scan is running. Nothing is drawn from it until it lands,
    /// which is why a refresh keeps the old answer instead of going back
    /// through here.
    Pending { _scan: Task<()> },
    /// What git reported. Empty means the project is not a git repository, or
    /// that git could not be asked.
    Found {
        worktrees: Vec<GitWorktree>,
        /// The home directory of the host the project is on, which is what a
        /// `~` in the settings means for its worktrees.
        home: Option<PathBuf>,
        /// When this was asked; `None` once it should be asked again.
        checked: Option<Instant>,
        /// A refresh in flight. The rows already found stay on screen until
        /// it lands, because rows that vanish for the length of a
        /// `git worktree list` every minute are a flicker.
        _refresh: Option<Task<()>>,
    },
}

/// How long git's answer about a project's worktrees is trusted. Worktrees are
/// made and removed outside Bench as well as in it, and a project that is only
/// a row has no repository entity to watch.
const DISCOVERY_REFRESH: Duration = Duration::from_secs(60);

/// What has been scanned about each project, for the whole application.
///
/// A panel belongs to one worktree — there is a workspace each — but a
/// project's worktrees and pull requests are facts about the project, not
/// about the window you are looking through. Holding them per panel meant two
/// things, both bad: a panel drawn for the first time had nothing to show and
/// filled in a moment later, which is the flicker you see when clicking
/// through worktrees, and every panel ran its own `git worktree list` and
/// `gh pr list` over the same projects.
/// What the panel shows that is not derived from the window: which projects
/// are collapsed, and which chevron is mid-turn.
///
/// Shared for the same reason the scans are. There is a panel per worktree,
/// and "is this project collapsed" is a fact about the project — collapsing it
/// in one worktree and finding it open in the next is the panel disagreeing
/// with itself.
#[derive(Default)]
struct PanelView {
    collapsed: Vec<GroupId>,
    /// The group whose chevron is turning, and when it started.
    ///
    /// The animation has to play on a click and *only* on a click. A panel is
    /// a fresh element tree every time its worktree comes forward, and
    /// `with_animation` replays whenever its element is mounted, so without
    /// this every chevron in the panel spins on every switch.
    turning: Option<(GroupId, Instant)>,
    /// How far the list is scrolled. Held here rather than by each panel's
    /// element: a panel is a fresh element tree whenever its worktree comes
    /// forward, and a scroll position that lived in the tree would go back to
    /// the top on every switch.
    scroll: ScrollHandle,
}

impl Global for PanelView {}

/// One heading of the panel, whichever way it is grouped.
#[derive(Clone)]
enum GroupId {
    Project(ProjectGroupKey),
    /// A heading of any other grouping. Keyed by the grouping too, so that
    /// collapsing "Idle" under agent status leaves a project called "Idle"
    /// alone.
    Heading(GroupBy, SharedString),
}

impl GroupId {
    fn matches(&self, other: &GroupId) -> bool {
        match (self, other) {
            (GroupId::Project(this), GroupId::Project(other)) => this.matches(other),
            (GroupId::Heading(this_grouping, this), GroupId::Heading(other_grouping, other)) => {
                this_grouping == other_grouping && this == other
            }
            _ => false,
        }
    }
}

/// What the panel's worktrees are grouped under.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
enum GroupBy {
    #[default]
    Project,
    AgentState,
    AgentPhase,
    LinearProject,
    IssueState,
}

impl GroupBy {
    const ALL: [GroupBy; 5] = [
        GroupBy::Project,
        GroupBy::AgentState,
        GroupBy::AgentPhase,
        GroupBy::LinearProject,
        GroupBy::IssueState,
    ];

    fn label(self) -> &'static str {
        match self {
            GroupBy::Project => "Project",
            GroupBy::AgentState => "Agent Status",
            GroupBy::AgentPhase => "Agent Phase",
            GroupBy::LinearProject => "Linear Project",
            GroupBy::IssueState => "Issue Status",
        }
    }
}

/// The order of the panel's groups and of the worktrees in each.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
enum SortBy {
    /// Groups by name, and a project's worktrees with its own checkout first.
    #[default]
    Name,
    /// Most recently active agent first.
    AgentActivity,
    /// Most recently worked on first: an agent's activity or a file's edit,
    /// whichever is later.
    RecentWork,
    /// The order the user dragged projects and worktrees into.
    Manual,
}

impl SortBy {
    const ALL: [SortBy; 4] = [
        SortBy::Name,
        SortBy::AgentActivity,
        SortBy::RecentWork,
        SortBy::Manual,
    ];

    fn label(self) -> &'static str {
        match self {
            SortBy::Name => "Name",
            SortBy::AgentActivity => "Recent Agent Activity",
            SortBy::RecentWork => "Recently Worked On",
            SortBy::Manual => "Manual",
        }
    }

    /// When a worktree last saw the activity this order is by, or `None`
    /// for the order by name.
    fn recency(self, worktree: &WorktreeRow) -> Option<SystemTime> {
        match self {
            SortBy::Name | SortBy::Manual => None,
            SortBy::AgentActivity => worktree.last_active,
            SortBy::RecentWork => worktree.last_active.max(worktree.status.last_edit),
        }
    }
}

/// How the panel is grouped and sorted. One for the whole application, like
/// [`PanelView`], and kept across restarts like the panel's width.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct Arrangement {
    group_by: GroupBy,
    sort_by: SortBy,
}

impl Global for Arrangement {}

const ARRANGEMENT_KEY: &str = "arrangement";

fn arrangement(cx: &mut App) -> Arrangement {
    if let Some(arrangement) = cx.try_global::<Arrangement>() {
        return *arrangement;
    }
    let arrangement = db::kvp::KeyValueStore::global(cx)
        .scoped(WIDTH_NAMESPACE)
        .read(ARRANGEMENT_KEY)
        .log_err()
        .flatten()
        .and_then(|stored| serde_json::from_str::<Arrangement>(&stored).log_err())
        .unwrap_or_default();
    cx.set_global(arrangement);
    arrangement
}

/// Switches the panel to the order the user dragged things into, so that a
/// drop is not undone by the sort being on.
fn use_manual_order(cx: &mut App) {
    let current = arrangement(cx);
    if current.sort_by != SortBy::Manual {
        set_arrangement(
            Arrangement {
                sort_by: SortBy::Manual,
                ..current
            },
            cx,
        );
    }
}

fn set_arrangement(arrangement: Arrangement, cx: &mut App) {
    cx.set_global(arrangement);
    cx.refresh_windows();
    let Some(stored) = serde_json::to_string(&arrangement).log_err() else {
        return;
    };
    let store = db::kvp::KeyValueStore::global(cx);
    cx.background_spawn(async move {
        store
            .scoped(WIDTH_NAMESPACE)
            .write(ARRANGEMENT_KEY.to_owned(), stored)
            .await
            .log_err();
    })
    .detach();
}

/// The projects taken out of the panel to keep it to the ones being worked
/// on, each by [`project_id`]. One for the whole application and kept across
/// restarts, like [`Arrangement`]: which projects are set aside is not a fact
/// about any one window.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct HiddenProjects(Vec<String>);

impl Global for HiddenProjects {}

impl HiddenProjects {
    fn contains(&self, id: &str) -> bool {
        self.0.iter().any(|held| held == id)
    }
}

const HIDDEN_PROJECTS_KEY: &str = "hidden_projects";

fn hidden_projects(cx: &mut App) -> HiddenProjects {
    if let Some(hidden) = cx.try_global::<HiddenProjects>() {
        return hidden.clone();
    }
    let hidden = db::kvp::KeyValueStore::global(cx)
        .scoped(WIDTH_NAMESPACE)
        .read(HIDDEN_PROJECTS_KEY)
        .log_err()
        .flatten()
        .and_then(|stored| serde_json::from_str::<HiddenProjects>(&stored).log_err())
        .unwrap_or_default();
    cx.set_global(hidden.clone());
    hidden
}

fn set_project_hidden(id: &str, hidden: bool, cx: &mut App) {
    let mut projects = hidden_projects(cx);
    projects.0.retain(|held| held != id);
    if hidden {
        projects.0.push(id.to_owned());
    }
    set_hidden_projects(projects, cx);
}

fn set_hidden_projects(hidden: HiddenProjects, cx: &mut App) {
    let Some(stored) = serde_json::to_string(&hidden).log_err() else {
        return;
    };
    cx.set_global(hidden);
    cx.refresh_windows();
    let store = db::kvp::KeyValueStore::global(cx);
    cx.background_spawn(async move {
        store
            .scoped(WIDTH_NAMESPACE)
            .write(HIDDEN_PROJECTS_KEY.to_owned(), stored)
            .await
            .log_err();
    })
    .detach();
}

/// What a project is remembered by while it is hidden. The host is part of
/// it: the same path on two machines is two projects.
pub(crate) fn project_id(key: &ProjectGroupKey) -> String {
    let paths = key
        .path_list()
        .ordered_paths()
        .map(|path| path.to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join("\n");
    match key.host() {
        Some(host) => format!("{}\n{paths}", host.display_name()),
        None => paths,
    }
}

/// The projects the panel shows, and the ones it leaves out.
fn split_hidden(
    tree: Vec<RepositoryRow>,
    hidden: &HiddenProjects,
) -> (Vec<RepositoryRow>, Vec<RepositoryRow>) {
    tree.into_iter().partition(|row| {
        // The project on screen stays whatever was unticked: a panel that
        // hides the worktree you are in has lost track of you.
        !hidden.contains(&project_id(&row.key))
            || row.worktrees.iter().any(|worktree| worktree.is_active)
    })
}

/// A project as the panel's "Projects" menu lists it.
#[derive(Clone)]
struct ProjectChoice {
    id: String,
    name: SharedString,
}

#[derive(Default)]
struct ProjectScans {
    /// By host as well as root: two hosts can each have a project at the same
    /// path.
    discovered: HashMap<(Option<RemoteConnectionIdentity>, PathBuf), Discovery>,
    pull_requests: HashMap<PathBuf, PullRequestScan>,
    /// By worktree root rather than by project: each worktree has files of
    /// its own.
    statuses: HashMap<PathBuf, StatusScan>,
    /// The worktrees being pushed or pulled, by root, so that a second click
    /// while one runs does nothing and every panel shows it running.
    syncing: HashSet<PathBuf>,
    /// When each repository's own checkout was last fetched; see
    /// [`FETCH_EVERY`].
    fetched: HashMap<PathBuf, Instant>,
}

/// What is known about one worktree's status; see
/// [`WorktreePanel::scan_statuses`].
enum StatusScan {
    Pending {
        _scan: Task<()>,
    },
    Found {
        status: WorktreeStatus,
        checked: Instant,
        /// A refresh in flight, while the answer already found stays on
        /// screen.
        _refresh: Option<Task<()>>,
    },
}

/// What a worktree's card says about its files and branch, from one
/// `git status`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct WorktreeStatus {
    /// When a file last changed; see [`worktree_status`].
    last_edit: Option<SystemTime>,
    /// How many entries `git status` lists: changed files, and untracked
    /// files or directories.
    changes: usize,
    /// How far the branch is ahead of and behind its upstream, as of the last
    /// fetch. `None` for a branch with no upstream, or no branch at all.
    ahead_behind: Option<(u32, u32)>,
}

/// How long a worktree's status is trusted before git is asked again. Short,
/// because an agent at work edits all the time and "edited an hour ago" on a
/// worktree it is busy in reads as wrong; each ask is one `git status`.
const STATUS_REFRESH: Duration = Duration::from_secs(30);

/// How often a repository's own checkout is fetched, so that its card knows
/// what there is to pull. Git only knows the upstream as of the last fetch,
/// and nothing else in Bench fetches, so without this the sync button would
/// never offer a teammate's commits. Fetching updates the remote branches every
/// worktree of the repository shares, so the main checkout's is enough.
const FETCH_EVERY: Duration = Duration::from_secs(300);

impl Global for ProjectScans {}

/// Puts a scan's result where every panel can see it, and asks the windows to
/// draw: the panel that started a scan is not necessarily the one on screen
/// when it lands.
fn record_scan(cx: &mut App, record: impl FnOnce(&mut ProjectScans)) {
    record(cx.default_global::<ProjectScans>());
    cx.refresh_windows();
}

pub struct WorktreePanel {
    /// The workspace this panel belongs to — one of the window's many, and the
    /// one whose dock it sits in. Held to tell it apart from its siblings in
    /// [`Self::showing_in_another_worktree`], not to read.
    workspace: WeakEntity<Workspace>,
    multi_workspace: WeakEntity<MultiWorkspace>,
    focus_handle: FocusHandle,
    /// The filter box at the top of the panel; see [`Self::filter`].
    ///
    /// The editor itself rather than an `InputField`, which draws a filled,
    /// bordered box: the panel's header is chrome, and a box with a border
    /// around it there competes with the rows for attention.
    filter: Arc<dyn ErasedEditor>,
    /// The menu of a worktree row, while it is open.
    context_menu: Option<(
        Entity<ContextMenu>,
        gpui::Point<gpui::Pixels>,
        gpui::Subscription,
    )>,
    _subscriptions: Vec<gpui::Subscription>,
}

impl WorktreePanel {
    pub fn load(
        workspace: WeakEntity<Workspace>,
        cx: AsyncWindowContext,
    ) -> Task<anyhow::Result<Entity<Self>>> {
        cx.spawn(async move |cx| {
            let handle = workspace.clone();
            workspace.update_in(cx, |workspace, window, cx| {
                let multi_workspace = workspace
                    .multi_workspace()
                    .cloned()
                    .ok_or_else(|| anyhow::anyhow!("the worktree panel needs a multi workspace"))?;
                anyhow::Ok(cx.new(|cx| Self::new(handle, multi_workspace, window, cx)))
            })?
        })
    }

    fn new(
        workspace: WeakEntity<Workspace>,
        multi_workspace: WeakEntity<MultiWorkspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut subscriptions = Vec::new();
        // The panel has no state of its own to keep in step — it re-derives the
        // tree on every render — so all it needs is to be told to render again.
        //
        // It must be these four events and not `cx.observe`, because a panel's
        // notify is not a leaf: the dock observes its panels, the sidebar
        // observes every dock, and `MultiWorkspace` observes the sidebar. An
        // observer here closes that ring, and every notify then goes round it
        // forever — the window never finishes flushing effects and never
        // appears. Subscribing leaves the ring open: these events fire when
        // the workspace list actually changes, not when anything in it
        // redraws.
        if let Some(multi_workspace) = multi_workspace.upgrade() {
            subscriptions.push(cx.subscribe(
                &multi_workspace,
                |_, _, event: &MultiWorkspaceEvent, cx| match event {
                    MultiWorkspaceEvent::ActiveWorkspaceChanged { .. }
                    | MultiWorkspaceEvent::WorkspaceAdded(_)
                    | MultiWorkspaceEvent::WorkspaceRemoved(_)
                    | MultiWorkspaceEvent::ProjectGroupsChanged => cx.notify(),
                },
            ));
        }
        // The tracker sweeps on its own clock and says so only when something
        // actually moved, which is why this is a subscription rather than an
        // observer: a redraw per second, forever, is not what a panel that is
        // usually idle should cost.
        if let Some(tracker) = AgentTracker::try_global(cx) {
            subscriptions.push(cx.subscribe(&tracker, |_, _, _: &AgentsChanged, cx| cx.notify()));
        }
        // A subscription for the same reason: Linear says when an issue a row
        // shows has been looked up or has moved.
        if let Some(linear) = Linear::global(cx) {
            subscriptions.push(cx.subscribe(&linear, |_, _, _: &LinearEvent, cx| cx.notify()));
        }
        let metadata = WorktreeMetadataStore::global(cx);
        subscriptions.push(cx.subscribe(&metadata, |_, _, _: &MetadataChanged, cx| cx.notify()));
        // Only when this panel's own settings changed: the settings store
        // changes on every edit of the settings file, and redrawing for all of
        // them is the per-change cost the subscriptions above avoid.
        let mut settings = WorktreePanelSettings::get_global(cx).clone();
        subscriptions.push(cx.observe_global::<settings::SettingsStore>(move |_, cx| {
            let current = WorktreePanelSettings::get_global(cx);
            if *current != settings {
                settings = current.clone();
                cx.notify();
            }
        }));

        let filter = (ui_input::ERASED_EDITOR_FACTORY
            .get()
            .expect("the erased editor factory, which `editor::init` sets"))(
            window, cx
        );
        filter.set_placeholder_text("Filter", window, cx);
        // Every keystroke changes which rows there are, and the rows are
        // derived on each draw, so there is nothing to keep in step — only to
        // redraw.
        subscriptions.push(filter.subscribe(
            Box::new({
                let panel = cx.entity().downgrade();
                move |event, _window, cx| {
                    if event == ui_input::ErasedEditorEvent::BufferEdited {
                        panel.update(cx, |_, cx| cx.notify()).ok();
                    }
                }
            }),
            window,
            cx,
        ));

        let focus_handle = cx.focus_handle();
        // On the way into the panel rather than whenever the box is focused,
        // so a click inside the box still puts the cursor where it landed.
        subscriptions.push(cx.on_focus_in(&focus_handle, window, |this, window, cx| {
            if this.filter.focus_handle(cx).is_focused(window) {
                this.filter.select_all(window, cx);
            }
        }));

        Self {
            workspace,
            multi_workspace,
            focus_handle,
            filter,
            context_menu: None,
            _subscriptions: subscriptions,
        }
    }

    /// The tree: every project the window holds, and every worktree of each.
    ///
    /// Grouping is by [`ProjectGroupKey`], which is exactly the identity
    /// `MultiWorkspace` itself groups by — every linked worktree of a
    /// repository shares one, so this is the repository, not the checkout.
    ///
    /// The projects are the window's project groups, not its open workspaces:
    /// a group outlives the workspaces opened for it and is what a restart
    /// brings back, so a project the user added is a row until the user removes
    /// it. The window's workspaces are folded in as well, because the workspace
    /// being displayed is not always pinned to a group yet — but only the ones
    /// that have a folder in them.
    ///
    /// A group's rows are every worktree the repository has, not only the ones
    /// this window has open: which worktrees exist is the question the panel is
    /// there to answer, and a worktree you cannot see is one you cannot switch
    /// to.
    fn tree(&self, cx: &App) -> Vec<RepositoryRow> {
        let Some(multi_workspace) = self.multi_workspace.upgrade() else {
            return Vec::new();
        };
        let multi_workspace = multi_workspace.read(cx);
        let active = multi_workspace.workspace().clone();

        let mut groups: Vec<(ProjectGroupKey, Vec<OpenWorktree>)> = Vec::new();
        for workspace in multi_workspace.workspaces() {
            let key = workspace.read(cx).project_group_key(cx);
            // A workspace holding no folder is not a project. The window has
            // one of those before anything is opened, and the panel lists
            // projects the user added — `MultiWorkspace` draws the same line,
            // refusing to make a project group for a key with no paths.
            if key.path_list().is_empty() {
                continue;
            }
            let open = OpenWorktree {
                root: workspace_root(workspace, cx),
                workspace: workspace.clone(),
            };
            match groups.iter_mut().find(|(held, _)| held.matches(&key)) {
                Some((_, open_worktrees)) => {
                    match open_worktrees
                        .iter_mut()
                        .find(|held| held.root.is_some() && held.root == open.root)
                    {
                        Some(held) => {
                            if is_better_workspace(&open.workspace, &held.workspace, &active, cx) {
                                *held = open;
                            }
                        }
                        None => open_worktrees.push(open),
                    }
                }
                None => groups.push((key, vec![open])),
            }
        }
        let project_order = multi_workspace.project_group_keys();
        for key in &project_order {
            if !groups.iter().any(|(held, _)| held.matches(key)) {
                groups.push((key.clone(), Vec::new()));
            }
        }
        groups.sort_by_key(|(key, _)| {
            project_order
                .iter()
                .position(|ordered| ordered.matches(key))
                .unwrap_or(usize::MAX)
        });

        let mut rows: Vec<RepositoryRow> = groups
            .into_iter()
            .map(|(key, open_worktrees)| RepositoryRow {
                name: key.display_name(&HashMap::new()),
                is_open: !open_worktrees.is_empty(),
                repository: group_repository(&key, &open_worktrees, cx),
                worktrees: self.worktree_rows(&key, &open_worktrees, &active, cx),
                key,
            })
            .collect();

        hide_worktrees_inside_other_checkouts(&mut rows);

        // In the order the window keeps its projects in, which is the order
        // they were dragged into; see [`arrange`] for the other sorts.
        rows
    }

    /// Every worktree of one project group, open or not.
    ///
    /// An open project's worktrees come off its repository snapshot, so that
    /// half stays a derivation with no git I/O and nothing cached. A project
    /// with nothing open has no repository entity to ask, so its worktrees are
    /// the ones [`Self::discover`] found; until that lands there is nothing
    /// honest to draw, and the project is a row on its own.
    fn worktree_rows(
        &self,
        key: &ProjectGroupKey,
        open_worktrees: &[OpenWorktree],
        active: &Entity<Workspace>,
        cx: &App,
    ) -> Vec<WorktreeRow> {
        let linked = linked_worktrees(open_worktrees, cx);
        let mut worktrees: Vec<GitWorktree> = linked
            .iter()
            .map(|(worktree, _)| worktree.clone())
            .collect();
        // From the open workspaces' repository rather than from `linked`: a
        // repository with no linked worktrees lists none, and its checkout is
        // still the project's own.
        let mut anchor = open_worktrees
            .iter()
            .find_map(|open| workspace_repository(open, cx))
            .and_then(|repository| repository_anchor(&repository, cx));

        let mut home = open_worktrees
            .iter()
            .find_map(|open| worktrees_home(&open.workspace, cx));
        if open_worktrees.is_empty() {
            let root = project_root(key);
            let host = key.host().as_ref().map(RemoteConnectionIdentity::from);
            let discovered = root
                .as_ref()
                .zip(cx.try_global::<ProjectScans>())
                .and_then(|(root, scans)| scans.discovered.get(&(host, root.clone())));
            match discovered {
                Some(Discovery::Found {
                    worktrees: found,
                    home: found_home,
                    ..
                }) => {
                    worktrees = found.clone();
                    home = found_home.clone();
                }
                Some(Discovery::Pending { .. }) | None => return Vec::new(),
            }
            anchor = root;
        }

        let open_roots: Vec<Option<PathBuf>> = open_worktrees
            .iter()
            .map(|open| open.root.clone())
            .collect();
        let settings = WorktreePanelSettings::get_global(cx);
        // What the window has open stays listed whatever the settings say, and
        // so does the repository's own checkout, which is what a project is.
        worktrees.retain(|worktree| {
            worktree.is_main
                || Some(worktree.path.as_path()) == anchor.as_deref()
                || open_roots
                    .iter()
                    .any(|root| root.as_deref() == Some(worktree.path.as_path()))
                || settings.allows(&worktree.path, home.as_deref())
        });
        let switch_from = open_worktrees.first().map(|open| open.workspace.clone());
        let pull_requests = self.scanned_pull_requests(key, cx);
        let tracker = AgentTracker::try_global(cx);
        let linear = Linear::global(cx);
        let metadata = WorktreeMetadataStore::try_global(cx);

        plan_rows(&worktrees, &open_roots, anchor.as_deref())
            .into_iter()
            .filter_map(|plan| {
                let open = match plan.open {
                    Some(index) => Some(open_worktrees.get(index)?),
                    None => None,
                };
                let stored = plan
                    .root
                    .as_deref()
                    .zip(metadata.as_ref())
                    .map(|(root, metadata)| metadata.read(cx).get(root, cx));
                Some(WorktreeRow {
                    key: key.clone(),
                    switch_from: switch_from.clone(),
                    repository: plan.root.as_ref().and_then(|root| {
                        linked
                            .iter()
                            .find(|(worktree, _)| &worktree.path == root)
                            .map(|(_, repository)| repository.clone())
                    }),
                    is_main: plan.is_main,
                    name: match (&plan.name, open) {
                        // A workspace the worktree list did not account for is
                        // named from the project instead; see `plan_rows`.
                        (None, Some(open)) => self.unlisted_workspace_name(&open.workspace, cx),
                        // Neither open nor in a worktree list: a project git
                        // knows nothing about, which its own directory names.
                        (None, None) => plan
                            .root
                            .as_deref()
                            .and_then(directory_name)
                            .unwrap_or_else(|| "main".into()),
                        (Some(name), _) => name.clone(),
                    },
                    is_active: open.is_some_and(|open| &open.workspace == active),
                    workspace: open.map(|open| open.workspace.clone()),
                    pull_request: plan
                        .branch
                        .as_ref()
                        .and_then(|branch| pull_requests?.get(branch).copied()),
                    agents: plan
                        .root
                        .as_deref()
                        .zip(tracker.as_ref())
                        .map(|(root, tracker)| tracker.read(cx).summary_for(root))
                        .unwrap_or_default(),
                    models: plan
                        .root
                        .as_deref()
                        .zip(tracker.as_ref())
                        .map(|(root, tracker)| tracker.read(cx).models_for(root))
                        .unwrap_or_default(),
                    processes: plan
                        .root
                        .as_deref()
                        .zip(tracker.as_ref())
                        .map(|(root, tracker)| tracker.read(cx).processes_for(root))
                        .unwrap_or_default(),
                    last_active: plan
                        .root
                        .as_deref()
                        .zip(tracker.as_ref())
                        .and_then(|(root, tracker)| tracker.read(cx).last_active_for(root)),
                    phase: plan
                        .root
                        .as_deref()
                        .zip(tracker.as_ref())
                        .and_then(|(root, tracker)| tracker.read(cx).phase_for(root)),
                    linked_issue: stored.as_ref().and_then(|stored| stored.issue.clone()),
                    order: stored.as_ref().and_then(|stored| stored.order),
                    title: stored
                        .as_ref()
                        .and_then(|stored| stored.shown_title())
                        .map(|title| SharedString::from(title.to_string())),
                    status: if key.host().is_some() {
                        open.and_then(|open| remote_worktree_status(open, cx))
                            .unwrap_or_default()
                    } else {
                        plan.root
                            .as_ref()
                            .and_then(|root| {
                                match cx.try_global::<ProjectScans>()?.statuses.get(root)? {
                                    StatusScan::Found { status, .. } => Some(*status),
                                    StatusScan::Pending { .. } => None,
                                }
                            })
                            .unwrap_or_default()
                    },
                    issue: None,
                    branch: plan.branch,
                    root: plan.root,
                })
            })
            .map(|mut row| {
                let linear = linear.as_ref().map(|linear| linear.read(cx));
                row.issue = linear.and_then(|linear| {
                    row.linked_issue
                        .as_ref()
                        .and_then(|linked| linear.issue_for_id(&linked.id))
                        .or_else(|| {
                            row.branch
                                .as_ref()
                                .and_then(|branch| linear.issue_for_branch(branch))
                        })
                });
                row
            })
            .collect()
    }

    /// The host and root of every project the window holds no workspace for.
    fn closed_project_roots(&self, cx: &App) -> Vec<(Option<RemoteConnectionOptions>, PathBuf)> {
        let Some(multi_workspace) = self.multi_workspace.upgrade() else {
            return Vec::new();
        };
        let multi_workspace = multi_workspace.read(cx);
        let open: Vec<ProjectGroupKey> = multi_workspace
            .workspaces()
            .map(|workspace| workspace.read(cx).project_group_key(cx))
            .collect();

        multi_workspace
            .project_group_keys()
            .into_iter()
            .filter(|key| !open.iter().any(|held| held.matches(key)))
            .filter_map(|key| Some((key.host(), project_root(&key)?)))
            .collect()
    }

    /// Asks git for the worktrees of the projects nothing is open for.
    ///
    /// An open project's worktrees are already in the window, on the repository
    /// snapshot. A project that is only a row — added in an earlier session and
    /// brought back by one, or added here without being opened — has no
    /// repository entity behind it, and the panel exists to say which worktrees
    /// it has. So it asks git: once per project, and again if the project is
    /// closed after having been open.
    ///
    /// Started from `render`, which is the one place that knows the panel is
    /// being looked at. It is cheap to call repeatedly: a project already
    /// scanned or being scanned is skipped, so each one costs a single
    /// `git worktree list`.
    ///
    /// A project on an ssh host is asked over a fresh ssh connection, since
    /// a restart brings it back as a row with no connection behind it.
    fn discover(
        &mut self,
        roots: &[(Option<RemoteConnectionOptions>, PathBuf)],
        cx: &mut Context<Self>,
    ) {
        let Some(fs) = self.fs(cx) else {
            return;
        };
        for (host, root) in roots {
            let scan_key = (
                host.as_ref().map(RemoteConnectionIdentity::from),
                root.clone(),
            );
            match cx
                .default_global::<ProjectScans>()
                .discovered
                .get(&scan_key)
            {
                Some(Discovery::Pending { .. }) => continue,
                Some(Discovery::Found {
                    checked, _refresh, ..
                }) if _refresh.is_some()
                    || checked.is_some_and(|checked| checked.elapsed() < DISCOVERY_REFRESH) =>
                {
                    continue;
                }
                _ => {}
            }

            let scan = cx.spawn({
                let fs = fs.clone();
                let host = host.clone();
                let root = root.clone();
                let scan_key = scan_key.clone();
                async move |_, cx| {
                    let (found, home) = match host {
                        None => (
                            cx.background_spawn(worktrees_on_disk(fs, root)).await,
                            Some(home_dir().clone()),
                        ),
                        Some(host) => cx.background_spawn(worktrees_on_host(host, root)).await,
                    };
                    cx.update(|cx| {
                        let scans = cx.default_global::<ProjectScans>();
                        let unchanged = matches!(
                            scans.discovered.get(&scan_key),
                            Some(Discovery::Found { worktrees, home: previous_home, .. })
                                if *worktrees == found && *previous_home == home
                        );
                        scans.discovered.insert(
                            scan_key,
                            Discovery::Found {
                                worktrees: found,
                                home,
                                checked: Some(Instant::now()),
                                _refresh: None,
                            },
                        );
                        if !unchanged {
                            cx.refresh_windows();
                        }
                    });
                }
            });
            let scans = cx.default_global::<ProjectScans>();
            match scans.discovered.get_mut(&scan_key) {
                Some(Discovery::Found { _refresh, .. }) => *_refresh = Some(scan),
                _ => {
                    scans
                        .discovered
                        .insert(scan_key, Discovery::Pending { _scan: scan });
                }
            }
        }
    }

    /// Marks what git said about a project as stale, so that the next draw
    /// asks again while still showing it. Used when Bench itself has just
    /// changed a project's worktrees.
    fn rediscover(&mut self, root: Option<PathBuf>, cx: &mut Context<Self>) {
        let Some(root) = root else {
            return;
        };
        // Whichever host it is on: asking a project of the same path on
        // another host again as well costs one more `git worktree list`.
        for ((_, discovered_root), discovery) in
            cx.default_global::<ProjectScans>().discovered.iter_mut()
        {
            if let Discovery::Found { checked, .. } = discovery
                && *discovered_root == root
            {
                *checked = None;
            }
        }
        cx.notify();
    }

    fn scan_pull_requests(&mut self, roots: &[PathBuf], cx: &mut Context<Self>) {
        for root in roots {
            match cx.default_global::<ProjectScans>().pull_requests.get(root) {
                Some(PullRequestScan::Pending { .. }) => continue,
                Some(PullRequestScan::Found { at, _refresh, .. })
                    if _refresh.is_some() || at.elapsed() < PULL_REQUEST_REFRESH =>
                {
                    continue;
                }
                _ => {}
            }

            let scan = cx.spawn({
                let root = root.clone();
                async move |_, cx| {
                    let found = cx
                        .background_spawn(pull_requests_by_branch(root.clone()))
                        .await;
                    cx.update(|cx| {
                        record_scan(cx, |scans| {
                            scans.pull_requests.insert(
                                root,
                                PullRequestScan::Found {
                                    by_branch: found,
                                    at: Instant::now(),
                                    _refresh: None,
                                },
                            );
                        });
                    });
                }
            });

            let scans = cx.default_global::<ProjectScans>();
            match scans.pull_requests.get_mut(root) {
                Some(PullRequestScan::Found { _refresh, .. }) => *_refresh = Some(scan),
                _ => {
                    scans
                        .pull_requests
                        .insert(root.clone(), PullRequestScan::Pending { _scan: scan });
                }
            }
        }
    }

    /// What is known about the pull requests of one project's branches.
    fn scanned_pull_requests<'a>(
        &self,
        key: &ProjectGroupKey,
        cx: &'a App,
    ) -> Option<&'a HashMap<SharedString, PullRequestState>> {
        match cx
            .try_global::<ProjectScans>()?
            .pull_requests
            .get(&project_root(key)?)
        {
            Some(PullRequestScan::Found { by_branch, .. }) => Some(by_branch),
            Some(PullRequestScan::Pending { .. }) | None => None,
        }
    }

    /// Asks git about each worktree's files and branch, for its card: when a
    /// file last changed, how many have, and how the branch stands against
    /// its upstream. Started from `render`, like the other scans, and as cheap
    /// to call on every draw: a worktree asked about recently is skipped.
    ///
    /// A root marked to fetch is the repository's own checkout, fetched first
    /// when [`FETCH_EVERY`] has passed.
    fn scan_statuses(&mut self, roots: &[(PathBuf, bool)], cx: &mut Context<Self>) {
        let Some(fs) = self.fs(cx) else {
            return;
        };
        for (root, may_fetch) in roots {
            match cx.default_global::<ProjectScans>().statuses.get(root) {
                Some(StatusScan::Pending { .. }) => continue,
                Some(StatusScan::Found {
                    checked, _refresh, ..
                }) if _refresh.is_some() || checked.elapsed() < STATUS_REFRESH => continue,
                _ => {}
            }

            let scans = cx.default_global::<ProjectScans>();
            let fetch = *may_fetch
                && scans
                    .fetched
                    .get(root)
                    .is_none_or(|at| at.elapsed() >= FETCH_EVERY);
            if fetch {
                // Before the fetch rather than after, so that one that fails
                // waits its turn like one that worked instead of being retried
                // on every draw.
                scans.fetched.insert(root.clone(), Instant::now());
            }

            let scan = cx.spawn({
                let fs = fs.clone();
                let root = root.clone();
                async move |_, cx| {
                    let status = cx
                        .background_spawn({
                            let root = root.clone();
                            async move {
                                if fetch {
                                    fetch_upstream(&root).await.log_err();
                                }
                                worktree_status(fs, root).await
                            }
                        })
                        .await;
                    cx.update(|cx| {
                        let scans = cx.default_global::<ProjectScans>();
                        let unchanged = matches!(
                            scans.statuses.get(&root),
                            Some(StatusScan::Found { status: previous, .. }) if *previous == status
                        );
                        scans.statuses.insert(
                            root,
                            StatusScan::Found {
                                status,
                                checked: Instant::now(),
                                _refresh: None,
                            },
                        );
                        // Most polls find what the last one did, and redrawing
                        // every window for those is the panel's whole CPU cost.
                        if !unchanged {
                            cx.refresh_windows();
                        }
                    });
                }
            });

            let scans = cx.default_global::<ProjectScans>();
            match scans.statuses.get_mut(root) {
                Some(StatusScan::Found { _refresh, .. }) => *_refresh = Some(scan),
                _ => {
                    scans
                        .statuses
                        .insert(root.clone(), StatusScan::Pending { _scan: scan });
                }
            }
        }
    }

    fn fs(&self, cx: &App) -> Option<Arc<dyn Fs>> {
        let multi_workspace = self.multi_workspace.upgrade()?;
        let workspace = multi_workspace.read(cx).workspace().read(cx);
        Some(workspace.project().read(cx).fs().clone())
    }

    /// The name for a workspace the repository's worktree list does not
    /// account for; see [`Self::worktree_rows`].
    fn unlisted_workspace_name(&self, workspace: &Entity<Workspace>, cx: &App) -> SharedString {
        let project = workspace.read(cx).project().read(cx);
        // `ordered_pairs` yields (the repository's own checkout, this
        // worktree's directory), which is exactly what the short-name helper
        // compares. It returns `None` for the main worktree — the case we want
        // to name rather than leave blank.
        project
            .worktree_paths(cx)
            .ordered_pairs()
            .next()
            .and_then(|(main, own)| linked_worktree_short_name(main, own, project.path_style(cx)))
            .unwrap_or_else(|| "main".into())
    }

    /// Makes a worktree's workspace the one the window is showing.
    ///
    /// Deferred onto the window, and deliberately not through anything that
    /// hands out `&mut Self`. Activating a workspace ends by placing focus,
    /// and to find a focus handle `Workspace::fallback_focus_handle` reads
    /// every panel in every dock — this panel among them. Any lease on it
    /// still being held at that point is a double lease, which is a panic, and
    /// the lease is exactly what `cx.listener` and `cx.defer_in` give you. So
    /// the work goes to `window.defer`, whose callback takes no entity, and it
    /// runs once this panel's lease has been dropped.
    fn activate(
        &mut self,
        workspace: Entity<Workspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let multi_workspace = self.multi_workspace.clone();
        window.defer(cx, move |window, cx| {
            multi_workspace
                .update(cx, |multi_workspace, cx| {
                    multi_workspace.activate(workspace, None, window, cx);
                })
                .ok();
        });
    }

    /// Opens a worktree the window does not have open yet, under the project
    /// it belongs to.
    ///
    /// Opening one takes a moment — its project is created, its saved layout
    /// read back, its terminals reattached — and for all of that the window
    /// would otherwise go on showing the worktree you were in. That reads as a
    /// click that did nothing, or worse, as having arrived: the terminal you
    /// type into next is still the old worktree's. So the window says what it
    /// is doing straight away, with a dialog over the worktree you are leaving
    /// that takes the keyboard until the new one is showing.
    ///
    /// It opens the worktree directly rather than through another worktree of
    /// the same repository, which is what used to make the window flash to
    /// that one first. Naming the project group keeps it under the row it was
    /// clicked in.
    ///
    /// Like [`Self::activate`], this runs on `window.defer` and takes no
    /// `&mut Self` — see there for why a lease on this panel across an
    /// activation is a panic.
    ///
    /// `then` is dispatched in the worktree once it is showing, which is how a
    /// worktree made to start an agent in gets its agent.
    fn open_worktree(
        &mut self,
        key: ProjectGroupKey,
        root: PathBuf,
        name: SharedString,
        then: Option<Box<dyn gpui::Action>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let multi_workspace = self.multi_workspace.clone();
        window.defer(cx, move |window, cx| {
            let window_handle = window.window_handle();
            let Some(multi_workspace) = multi_workspace.upgrade() else {
                return;
            };
            let leaving = multi_workspace.read(cx).workspace().clone();
            let opening = leaving.update(cx, |workspace, cx| {
                workspace.toggle_modal(window, cx, |_, cx| OpeningWorktree::new(name.clone(), cx));
                workspace.active_modal::<OpeningWorktree>(cx)
            });
            let opened = multi_workspace.update(cx, |multi_workspace, cx| {
                find_or_create_workspace_in_group(
                    multi_workspace,
                    root,
                    key,
                    OpenMode::Activate,
                    window,
                    cx,
                )
            });
            window
                .spawn(cx, async move |cx| {
                    let opened = opened.await;
                    remote_connection::dismiss_connection_modal(&leaving, cx);
                    if let Some(opening) = opening {
                        opening.update(cx, |_, cx| cx.emit(DismissEvent));
                    }
                    match opened {
                        Ok(workspace) => {
                            let Some(action) = then else {
                                return;
                            };
                            // After a frame, once the worktree's workspace is the
                            // one drawn: its actions are only reachable from there.
                            window_handle
                                .update(cx, |_, window, _| {
                                    window.on_next_frame(move |window, cx| {
                                        let focus_handle = workspace.read(cx).focus_handle(cx);
                                        focus_handle.dispatch_action(&*action, window, cx);
                                    });
                                })
                                .log_err();
                        }
                        Err(error) => {
                            log::error!("opening the worktree {name}: {error:#}");
                            leaving.update(cx, |workspace, cx| {
                                workspace
                                    .show_error(format!("Could not open “{name}”: {error:#}"), cx);
                            });
                        }
                    }
                })
                .detach();
        });
    }

    /// Adds a project to the window: asks for folders, then opens them.
    ///
    /// A project, not a worktree — the panel groups by repository, so this is
    /// how a second repository gets into the list at all.
    ///
    /// The window keeps showing what it was showing. The panel is the list of
    /// every project, and adding one adds a row to that list; taking the user
    /// away from the worktree they were in is a separate decision, which the
    /// rows themselves are there to make. The exception is a window that has
    /// nothing open, where there is nothing to take the user away from and the
    /// project is opened as usual.
    fn add_project(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let multi_workspace = self.multi_workspace.clone();
        let folders = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: false,
            directories: true,
            multiple: true,
            prompt: None,
        });
        cx.spawn_in(window, async move |_, cx| {
            let Some(folders) = folders.await?? else {
                return anyhow::Ok(());
            };
            if folders.is_empty() {
                return anyhow::Ok(());
            }
            multi_workspace
                .update_in(cx, |multi_workspace, window, cx| {
                    // Holding more than one project at a time is what
                    // `OpenMode::Add` needs and what a multi workspace is; with
                    // it turned off, adding a project replaces the window's.
                    if multi_workspace.multi_workspace_enabled(cx)
                        && !is_empty_workspace(multi_workspace.workspace(), cx)
                    {
                        multi_workspace.find_or_create_local_workspace(
                            PathList::new(&folders),
                            None,
                            None,
                            OpenMode::Add,
                            None,
                            window,
                            cx,
                        )
                    } else {
                        multi_workspace.open_project(folders, OpenMode::Activate, window, cx)
                    }
                })?
                .await?;
            anyhow::Ok(())
        })
        .detach_and_log_err(cx);
    }

    /// Removes a project from the window: its row goes, and so do the
    /// workspaces the window has open for its worktrees.
    ///
    /// Nothing is deleted. A removed project is one the panel stops listing,
    /// which is the counterpart of [`Self::add_project`] — deleting a worktree
    /// from disk is [`Self::delete_worktree`], on the worktree's own row.
    ///
    /// Closing a workspace can stop to ask about unsaved changes, and the
    /// removal is abandoned if the user says no. Deferred and without
    /// `&mut Self` for the reason given on [`Self::activate`]: removing the
    /// project the window is showing activates a replacement.
    fn remove_project(
        &mut self,
        key: ProjectGroupKey,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let multi_workspace = self.multi_workspace.clone();
        window.defer(cx, move |window, cx| {
            multi_workspace
                .update(cx, |multi_workspace, cx| {
                    multi_workspace
                        .remove_project_group(&key, window, cx)
                        .detach_and_log_err(cx);
                })
                .ok();
        });
    }

    /// Keeps this worktree's panel at the width every worktree shares.
    ///
    /// Checked on every draw rather than once, because a panel is drawn again
    /// each time its worktree comes forward and that is exactly when it must
    /// agree with the one you just left. Doing it once — when the panel is
    /// first built — misses every drag that happens afterwards, which is most
    /// of them.
    ///
    /// It costs a comparison: the shared width is held in memory, and the
    /// dock's own is a field read. Nothing is written unless they differ.
    fn match_shared_width(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let mine = self.my_width(cx);
        let Some(shared) = shared_width(cx) else {
            // Nothing has been dragged yet, in this session or any before it.
            // Whatever the first panel to draw is wearing becomes the width
            // the others take, so they agree from the start rather than from
            // the first drag.
            if let Some(mine) = mine {
                set_shared_width(mine, cx);
            }
            return;
        };
        if mine == Some(shared) {
            return;
        }

        let workspace = self.workspace.clone();
        let panel = cx.entity();
        // Deferred, per `activate`: this runs inside a draw, and a dock cannot
        // be updated while it is being rendered.
        window.defer(cx, move |_window, cx| {
            let Some(workspace) = workspace.upgrade() else {
                return;
            };
            let dock = workspace
                .read(cx)
                .dock_at_position(DockPosition::Left)
                .clone();
            dock.update(cx, |dock, cx| {
                dock.set_panel_size_state(&panel, shared, cx);
            });
            // Persisted for this workspace too, so the next session starts at
            // the shared width rather than flickering to it on the first draw.
            workspace.update(cx, |workspace, cx| {
                workspace.persist_panel_size_state(WorktreePanel::panel_key(), shared, cx);
            });
        });
    }

    /// What this worktree's panel is currently wearing.
    fn my_width(&self, cx: &Context<Self>) -> Option<PanelSizeState> {
        let workspace = self.workspace.upgrade()?;
        let dock = workspace
            .read(cx)
            .dock_at_position(DockPosition::Left)
            .clone();
        let width = dock.read(cx).stored_panel_size_state(&cx.entity());
        width
    }

    /// Creates a worktree of one repository: asks for a name, and that name is
    /// the whole answer — it names the directory and the branch.
    ///
    /// Where it goes is Bench's decision rather than a question: every worktree
    /// of every project lives under `~/bench`; see [`worktrees_directory`].
    ///
    /// The modal belongs to the workspace it is opened on, so the repository's
    /// own workspace is activated first — the panel lists every project, and
    /// a modal opened on a workspace the window is not showing is a modal
    /// nobody sees. Deferred and without `&mut Self` for the reason given on
    /// [`Self::activate`].
    ///
    /// With an `issue`, the modal opens already linked to it and named after
    /// its branch; otherwise it offers to link one.
    fn add_worktree(
        &mut self,
        from: Entity<Workspace>,
        repository: Entity<Repository>,
        key: ProjectGroupKey,
        issue: Option<Arc<Issue>>,
        start_agent: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let multi_workspace = self.multi_workspace.clone();
        let panel = cx.entity().downgrade();
        let Some(home) = worktrees_home(&from, cx) else {
            let message = no_worktrees_home_message(&from, cx);
            from.update(cx, |workspace, cx| workspace.show_error(message, cx));
            return;
        };
        let directory = worktrees_directory(&key, &home);
        let team = project_root(&key).and_then(|root| {
            WorktreeMetadataStore::try_global(cx)
                .and_then(|store| store.read(cx).get(&root, cx).linear_team)
        });
        window.defer(cx, move |window, cx| {
            multi_workspace
                .update(cx, |multi_workspace, cx| {
                    multi_workspace.activate(from.clone(), None, window, cx);
                })
                .ok();

            let host = from.clone();
            host.update(cx, |host, cx| {
                host.toggle_modal(window, cx, move |window, cx| {
                    NameWorktree::new(
                        directory,
                        team,
                        issue,
                        window,
                        cx,
                        move |name, description, issue, window, cx| {
                            let from = from.clone();
                            let repository = repository.clone();
                            let key = key.clone();
                            panel
                                .update(cx, |panel, cx| {
                                    panel.create_worktree(
                                        from,
                                        repository,
                                        key,
                                        name,
                                        description,
                                        issue,
                                        start_agent,
                                        window,
                                        cx,
                                    );
                                })
                                .ok();
                        },
                    )
                });
            });
        });
    }

    /// [`Self::add_worktree`] for a project the window has nothing open for.
    ///
    /// Creating a worktree is the repository's own doing, and a closed project
    /// has no repository entity to ask. So the project's own checkout is opened
    /// first, as clicking its row would, and the modal follows once its
    /// repository has been found.
    fn add_worktree_to_closed_project(
        &mut self,
        key: ProjectGroupKey,
        issue: Option<Arc<Issue>>,
        start_agent: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(root) = project_root(&key) else {
            return;
        };
        let multi_workspace = self.multi_workspace.clone();
        let panel = cx.entity().downgrade();
        window.defer(cx, move |window, cx| {
            let Some(multi_workspace) = multi_workspace.upgrade() else {
                return;
            };
            let leaving = multi_workspace.read(cx).workspace().clone();
            let opened = multi_workspace.update(cx, |multi_workspace, cx| {
                find_or_create_workspace_in_group(
                    multi_workspace,
                    root.clone(),
                    key.clone(),
                    OpenMode::Activate,
                    window,
                    cx,
                )
            });
            window
                .spawn(cx, async move |cx| {
                    let opened = opened.await;
                    remote_connection::dismiss_connection_modal(&leaving, cx);
                    let workspace = match opened {
                        Ok(workspace) => workspace,
                        Err(error) => {
                            log::error!("opening the project {}: {error:#}", root.display());
                            leaving.update(cx, |workspace, cx| {
                                workspace.show_error(
                                    format!("Could not open “{}”: {error:#}", root.display()),
                                    cx,
                                );
                            });
                            return anyhow::Ok(());
                        }
                    };
                    // A project's repository is found after the project is
                    // open, so it is waited for rather than assumed.
                    let open = OpenWorktree {
                        workspace: workspace.clone(),
                        root: Some(root.clone()),
                    };
                    let mut repository = None;
                    for _ in 0..REPOSITORY_ATTEMPTS {
                        repository = cx.update(|_, cx| workspace_repository(&open, cx))?;
                        if repository.is_some() {
                            break;
                        }
                        cx.background_executor().timer(REPOSITORY_RETRY).await;
                    }
                    let Some(repository) = repository else {
                        workspace.update(cx, |workspace, cx| {
                            workspace.show_error(
                                format!("“{}” is not a git repository.", root.display()),
                                cx,
                            );
                        });
                        return anyhow::Ok(());
                    };
                    panel.update_in(cx, |panel, window, cx| {
                        panel.add_worktree(
                            workspace,
                            repository,
                            key,
                            issue,
                            start_agent,
                            window,
                            cx,
                        );
                    })?;
                    anyhow::Ok(())
                })
                .detach_and_log_err(cx);
        });
    }

    /// Creates a worktree for a Linear issue: asks which project it is for
    /// when the window has more than one, then asks for the name as
    /// [`Self::add_worktree`] does, with the issue already linked.
    fn add_worktree_for_issue(
        &mut self,
        identifier: SharedString,
        start_agent: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(linear) = Linear::global(cx) else {
            return;
        };
        let issue = linear.read_with(cx, |linear, cx| linear.issue(&identifier, cx));
        let workspace = self.workspace.clone();

        cx.spawn_in(window, async move |this, cx| {
            let issue = match issue.await {
                Ok(issue) => issue,
                Err(error) => {
                    workspace.update(cx, |workspace, cx| {
                        workspace.show_error(
                            format!("Could not find the Linear issue {identifier}: {error:#}"),
                            cx,
                        );
                    })?;
                    return anyhow::Ok(());
                }
            };
            this.update_in(cx, |this, window, cx| {
                let mut targets = this.project_targets(&issue, cx);
                match targets.len() {
                    0 => {
                        workspace
                            .update(cx, |workspace, cx| {
                                workspace.show_error(
                                    "Open a project to create a worktree in.".to_string(),
                                    cx,
                                );
                            })
                            .ok();
                    }
                    1 => {
                        let target = targets.remove(0);
                        this.add_worktree_to_target(target, Some(issue), start_agent, window, cx);
                    }
                    _ => this.choose_project(targets, issue, start_agent, window, cx),
                }
            })
        })
        .detach_and_log_err(cx);
    }

    /// The projects a worktree for `issue` can go in.
    ///
    /// The projects whose Linear team is the issue's, open or not. Where none
    /// has been given that team, every open project: an issue does not say
    /// which repository its work happens in, and making a worktree is the
    /// repository's own doing, which only an open project has one to ask.
    fn project_targets(&self, issue: &Issue, cx: &App) -> Vec<ProjectTarget> {
        let store = WorktreeMetadataStore::try_global(cx);
        let targets: Vec<(ProjectTarget, bool)> = self
            .tree(cx)
            .into_iter()
            .map(|row| {
                let matches_team = project_root(&row.key)
                    .zip(store.as_ref())
                    .and_then(|(root, store)| store.read(cx).get(&root, cx).linear_team)
                    .is_some_and(|team| team.id == issue.team.id.as_ref());
                let icon = stored_project_icon(row.main_root().as_deref(), cx);
                let open = row
                    .worktrees
                    .iter()
                    .find_map(|worktree| worktree.switch_from.clone())
                    .zip(row.repository);
                (
                    ProjectTarget {
                        name: row.name,
                        icon,
                        open,
                        key: row.key,
                    },
                    matches_team,
                )
            })
            .collect();
        if targets.iter().any(|(_, matches_team)| *matches_team) {
            targets
                .into_iter()
                .filter(|(_, matches_team)| *matches_team)
                .map(|(target, _)| target)
                .collect()
        } else {
            targets
                .into_iter()
                .map(|(target, _)| target)
                .filter(|target| target.open.is_some())
                .collect()
        }
    }

    fn add_worktree_to_target(
        &mut self,
        target: ProjectTarget,
        issue: Option<Arc<Issue>>,
        start_agent: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match target.open {
            Some((from, repository)) => {
                self.add_worktree(from, repository, target.key, issue, start_agent, window, cx)
            }
            None => self.add_worktree_to_closed_project(target.key, issue, start_agent, window, cx),
        }
    }

    /// Asks which project a worktree for `issue` goes in. Opened on the
    /// workspace the window is showing, deferred for the reason given on
    /// [`Self::activate`].
    fn choose_project(
        &mut self,
        targets: Vec<ProjectTarget>,
        issue: Arc<Issue>,
        start_agent: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let multi_workspace = self.multi_workspace.clone();
        let panel = cx.entity().downgrade();
        window.defer(cx, move |window, cx| {
            let Some(host) = multi_workspace
                .upgrade()
                .map(|multi_workspace| multi_workspace.read(cx).workspace().clone())
            else {
                return;
            };
            host.update(cx, |host, cx| {
                host.toggle_modal(window, cx, move |_window, cx| {
                    ChooseProject::new(targets, issue.clone(), cx, move |target, window, cx| {
                        let issue = issue.clone();
                        panel
                            .update(cx, |panel, cx| {
                                panel.add_worktree_to_target(
                                    target,
                                    Some(issue),
                                    start_agent,
                                    window,
                                    cx,
                                );
                            })
                            .ok();
                    })
                });
            });
        });
    }

    /// Makes the worktree the user named, then opens it.
    ///
    /// The branch is created, not chosen: a worktree named `fix-login` is a
    /// branch named `fix-login`, off whatever the repository has checked out.
    /// Git refuses a branch that already exists, and refusing is the honest
    /// answer — two worktrees cannot share one branch — so it is shown rather
    /// than worked around.
    ///
    /// A `description` is what the user typed when it was not a branch name;
    /// see [`name_from_description`]. It is the worktree's title, ahead of its
    /// issue's, being the one the user wrote for this worktree.
    ///
    /// `git worktree add` creates the directories on the way to the worktree,
    /// so the project's directory under `~/bench` need not exist yet.
    ///
    /// A worktree made for a Linear issue also tells Linear that work on it has
    /// begun; see [`Linear::start_issue`]. The worktree is made first, and a
    /// failure there is reported without undoing it.
    fn create_worktree(
        &mut self,
        from: Entity<Workspace>,
        repository: Entity<Repository>,
        key: ProjectGroupKey,
        name: SharedString,
        description: Option<SharedString>,
        issue: Option<Arc<Issue>>,
        start_agent: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let created = self.make_worktree(
            from.clone(),
            repository,
            key,
            name,
            description,
            issue,
            start_agent,
            ExistingBranch::Ask,
            window,
            cx,
        );
        cx.spawn(async move |_, cx| {
            if let Err(error) = created.await {
                log::error!("{error:#}");
                from.update(cx, |workspace, cx| {
                    workspace.show_error(format!("{error:#}"), cx)
                });
            }
        })
        .detach();
    }

    /// Creates a worktree in a project for a caller outside the panel, such as
    /// Bench's MCP server, and opens it. Resolves to the new worktree's root.
    ///
    /// `root` is the project's root, as [`ProjectListing::root`] gives
    /// it. Only a project the window has open can be created in: making a
    /// worktree is the repository's own doing, and a closed project has no
    /// repository entity to ask.
    ///
    /// The name is settled as the name dialog settles it: `name` when it is a
    /// branch name, else the Linear branch name of `issue`. A `name` that is
    /// not a branch name is taken as a description, and the name made from it;
    /// see [`name_from_description`]. A worktree made for an issue is linked
    /// to it, as one made from the dialog with the issue linked is.
    ///
    /// Nothing is asked of the user. A branch that already exists is used only
    /// when `use_existing_branch` is set, and is never replaced, since
    /// replacing it would discard its commits.
    pub fn create_worktree_in_project(
        &mut self,
        root: &Path,
        host: Option<&str>,
        name: Option<SharedString>,
        description: Option<SharedString>,
        issue: Option<Arc<Issue>>,
        start_agent: bool,
        use_existing_branch: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Result<PathBuf>> {
        let typed = name
            .map(|name| name.trim().to_string())
            .filter(|name| !name.is_empty());
        let (name, description) = match typed {
            Some(typed) if is_branch_name(&typed) => (typed, description),
            Some(typed) => (
                name_from_description(&typed),
                description.or_else(|| Some(typed.into())),
            ),
            None => match &issue {
                Some(issue) => (issue.branch_name.to_string(), description),
                None => {
                    return Task::ready(Err(anyhow!(
                        "Give the worktree a name, or a Linear issue to name it after"
                    )));
                }
            },
        };
        if !is_branch_name(&name) {
            return Task::ready(Err(anyhow!("“{name}” is not a valid branch name")));
        }
        let name = SharedString::from(name);
        let Some(row) = self
            .tree(cx)
            .into_iter()
            .find(|row| {
                project_root(&row.key).as_deref() == Some(root)
                    && host_name(&row.key).as_deref() == host
            })
        else {
            return Task::ready(Err(anyhow!(
                "No project at {} is open in this window",
                root.display()
            )));
        };
        let Some(repository) = row.repository.clone() else {
            return Task::ready(Err(anyhow!(
                "Open the project “{}” in Bench before creating a worktree in it",
                row.name
            )));
        };
        let Some(from) = row
            .worktrees
            .iter()
            .find_map(|worktree| worktree.workspace.clone().or(worktree.switch_from.clone()))
        else {
            return Task::ready(Err(anyhow!(
                "The project “{}” has no open workspace",
                row.name
            )));
        };
        let existing_branch = if use_existing_branch {
            ExistingBranch::Use
        } else {
            ExistingBranch::Refuse
        };
        let created = self.make_worktree(
            from,
            repository,
            row.key,
            name.clone(),
            description,
            issue,
            start_agent,
            existing_branch,
            window,
            cx,
        );
        cx.background_spawn(async move {
            created
                .await?
                .with_context(|| format!("Creating the worktree “{name}” was cancelled"))
        })
    }

    /// Deletes a worktree for a caller outside the panel, such as Bench's MCP
    /// server, through the same dialog the row's menu opens: nothing is
    /// deleted unless the user says yes. The window comes to the front first,
    /// since the dialog waits on the user.
    pub fn delete_worktree_at(
        &mut self,
        root: &Path,
        host: Option<&str>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Result<WorktreeDeletion>> {
        let Some(worktree) = self.worktree_at(root, host, cx) else {
            return Task::ready(Err(anyhow!(
                "{} is not a worktree Bench lists",
                root.display()
            )));
        };
        if worktree.is_main {
            return Task::ready(Err(anyhow!(
                "{} is the repository's own checkout, which cannot be deleted",
                root.display()
            )));
        }
        let Some(repository) = worktree.repository else {
            return Task::ready(Err(anyhow!(
                "Bench does not know which repository {} belongs to",
                root.display()
            )));
        };
        window.activate_window();
        self.delete_worktree(repository, root.to_path_buf(), worktree.name, window, cx)
    }

    /// The workspace showing the worktree at `root`. One the window doesn't
    /// have open is opened alongside the others, leaving the window showing
    /// what it showed.
    pub fn worktree_workspace(
        &mut self,
        root: &Path,
        host: Option<&str>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> anyhow::Result<Task<anyhow::Result<Entity<Workspace>>>> {
        let worktree = self
            .worktree_at(root, host, cx)
            .with_context(|| format!("{} is not a worktree Bench lists", root.display()))?;
        if let Some(workspace) = worktree.workspace {
            return Ok(Task::ready(Ok(workspace)));
        }
        let multi_workspace = self
            .multi_workspace
            .upgrade()
            .context("the worktree's window has closed")?;
        Ok(multi_workspace.update(cx, |multi_workspace, cx| {
            find_or_create_workspace_in_group(
                multi_workspace,
                root.to_path_buf(),
                worktree.key,
                OpenMode::Add,
                window,
                cx,
            )
        }))
    }

    /// The workspace showing the worktree at `root` on `host`, once it has
    /// one.
    pub fn open_workspace_at(
        &self,
        root: &Path,
        host: Option<&str>,
        cx: &App,
    ) -> Option<Entity<Workspace>> {
        self.worktree_at(root, host, cx)?.workspace
    }

    /// The worktree at `root` on `host`, or on this machine for `None`.
    fn worktree_at(&self, root: &Path, host: Option<&str>, cx: &App) -> Option<WorktreeRow> {
        self.tree(cx)
            .into_iter()
            .filter(|row| host_name(&row.key).as_deref() == host)
            .flat_map(|row| row.worktrees)
            .find(|worktree| worktree.root.as_deref() == Some(root))
    }

    /// The projects the panel lists and their worktrees, for callers outside
    /// the panel.
    pub fn projects(&self, cx: &App) -> Vec<ProjectListing> {
        let store = WorktreeMetadataStore::try_global(cx);
        self.tree(cx)
            .into_iter()
            .map(|row| ProjectListing {
                host: host_name(&row.key),
                linear_team: project_root(&row.key)
                    .zip(store.as_ref())
                    .and_then(|(root, store)| store.read(cx).get(&root, cx).linear_team),
                root: project_root(&row.key),
                name: row.name,
                is_open: row.is_open,
                worktrees: row
                    .worktrees
                    .into_iter()
                    .map(|worktree| WorktreeListing {
                        name: worktree.name,
                        root: worktree.root.clone(),
                        branch: worktree.branch,
                        title: worktree.title,
                        is_open: worktree.workspace.is_some(),
                        is_main: worktree.is_main,
                        is_active: worktree.is_active,
                        hue: worktree
                            .root
                            .as_ref()
                            .zip(store.as_ref())
                            .map(|(root, store)| store.read(cx).get(root, cx).hue_for(root)),
                        issue: worktree
                            .issue
                            .as_ref()
                            .map(|issue| issue.identifier.clone())
                            .or_else(|| {
                                worktree
                                    .linked_issue
                                    .as_ref()
                                    .map(|issue| issue.identifier.clone().into())
                            }),
                        pull_request: worktree.pull_request,
                        changes: worktree.status.changes,
                        ahead: worktree.status.ahead_behind.map(|(ahead, _)| ahead),
                        agents: worktree.agents,
                        processes: worktree.processes,
                    })
                    .collect(),
            })
            .collect()
    }

    /// [`Self::create_worktree`] without the reporting: resolves to the new
    /// worktree's root, or to `None` when the user cancelled.
    fn make_worktree(
        &mut self,
        from: Entity<Workspace>,
        repository: Entity<Repository>,
        key: ProjectGroupKey,
        name: SharedString,
        description: Option<SharedString>,
        issue: Option<Arc<Issue>>,
        start_agent: bool,
        existing_branch: ExistingBranch,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Result<Option<PathBuf>>> {
        let Some(fs) = self.fs(cx) else {
            return Task::ready(Err(anyhow!(
                "Bench has no file system to create worktrees with"
            )));
        };
        let Some(home) = worktrees_home(&from, cx) else {
            return Task::ready(Err(anyhow!(no_worktrees_home_message(&from, cx))));
        };
        let is_remote = key.host().is_some();
        let (path, mut target) = new_worktree(&key, &home, &name);
        let snapshot = repository.read(cx).snapshot();
        let common_dir = snapshot.common_dir_abs_path.to_path_buf();
        let work_directory = snapshot.work_directory_abs_path.to_path_buf();
        // The issue linked in the dialog, which need not be the one the
        // worktree was asked for: it could have been changed or unlinked.
        let then: Option<Box<dyn gpui::Action>> = start_agent.then(|| match &issue {
            Some(issue) => Box::new(linear::send_to_agent(&issue.url)) as Box<dyn gpui::Action>,
            None => Box::new(zed_actions::claude::NewTerminal),
        });
        // The project's other worktrees, whose colours the new one avoids.
        let siblings: Vec<PathBuf> = self
            .tree(cx)
            .into_iter()
            .filter(|row| row.key.matches(&key))
            .flat_map(|row| row.worktrees)
            .filter_map(|worktree| worktree.root)
            .collect();
        let linked = issue.as_ref().map(|issue| LinkedIssue {
            id: issue.id.to_string(),
            identifier: issue.identifier.to_string(),
        });
        let title = description
            .map(|description| description.to_string())
            .or_else(|| issue.as_ref().map(|issue| issue.title.to_string()));
        cx.spawn_in(window, async move |this, cx| {
            let branches = repository
                .update(cx, |repository, _| repository.branches())
                .await?
                .with_context(|| format!("Could not create the worktree “{name}”"))?;
            let existing = branches
                .branches
                .into_iter()
                .find(|branch| !branch.is_remote() && branch.name() == name.as_ref());
            if let Some(existing) = existing {
                let worktrees = repository
                    .update(cx, |repository, _| repository.worktrees())
                    .await?
                    .with_context(|| format!("Could not create the worktree “{name}”"))?;
                let checked_out = worktrees
                    .into_iter()
                    .find(|worktree| worktree.branch_name() == Some(name.as_ref()));
                if let Some(checked_out) = checked_out {
                    anyhow::bail!(
                        "Could not create the worktree “{name}”: the branch is already checked out at {}",
                        checked_out.path.display()
                    );
                }

                match existing_branch {
                    ExistingBranch::Use => {
                        target = CreateWorktreeTarget::ExistingBranch {
                            branch_name: name.to_string(),
                        };
                    }
                    ExistingBranch::Refuse => {
                        anyhow::bail!(
                            "Could not create the worktree “{name}”: a branch with that name \
                             already exists. Use the existing branch, or pick another name."
                        );
                    }
                    ExistingBranch::Ask => {
                        let last_commit = existing
                            .most_recent_commit
                            .map(|commit| format!(" Its last commit is “{}”.", commit.subject))
                            .unwrap_or_default();
                        let answer = cx.update(|window, cx| {
                            window.prompt(
                                gpui::PromptLevel::Warning,
                                &format!("A branch named “{name}” already exists."),
                                Some(&format!(
                                    "No worktree has it checked out.{last_commit}\n\nUse it to carry on \
                                     from where it is, or replace it with a new branch from the latest \
                                     default branch, which discards its commits that are not on another \
                                     branch."
                                )),
                                &["Use Existing Branch", "Replace Branch", "Cancel"],
                                cx,
                            )
                        })?;
                        match answer.await? {
                            0 => {
                                target = CreateWorktreeTarget::ExistingBranch {
                                    branch_name: name.to_string(),
                                };
                            }
                            1 => {
                                let deleted = repository
                                    .update(cx, |repository, _| {
                                        repository.delete_branch(false, name.to_string(), true)
                                    })
                                    .await?;
                                if let Err(refused) = deleted {
                                    anyhow::bail!(
                                        "Could not replace the branch “{name}”: {}",
                                        git_reason(&refused)
                                    );
                                }
                            }
                            _ => return Ok(None),
                        }
                    }
                }
            }

            if let CreateWorktreeTarget::NewBranch { base_sha, .. } = &mut target {
                *base_sha = if is_remote {
                    remote_new_branch_base(&repository, cx).await
                } else {
                    let git_directory =
                        fs.open_repo(&common_dir, which::which("git").ok().as_deref())?;
                    cx.background_spawn(new_branch_base(git_directory, work_directory))
                        .await
                };
            }

            let created = repository
                .update(cx, |repository, _| {
                    repository.create_worktree(target, path.clone())
                })
                .await?;
            if let Err(refused) = created {
                anyhow::bail!("Could not create the worktree “{name}”: {refused}");
            }

            // Stored before the worktree opens, so its title bar is in its own
            // colour from the first frame.
            cx.update(|_, cx| {
                WorktreeMetadataStore::global(cx).update(cx, |store, cx| {
                    let hue = store.least_used_hue(&siblings, cx);
                    store.update(
                        &path,
                        |metadata| {
                            metadata.hue = Some(hue);
                            metadata.issue = linked;
                            metadata.title = title;
                        },
                        cx,
                    );
                });
            })?;
            this.update_in(cx, |this, window, cx| {
                this.rediscover(project_root(&key), cx);
                this.open_worktree(key, path.clone(), name, then, window, cx);
            })?;
            let started = issue.and_then(|issue| {
                let linear = cx.update(|_, cx| Linear::global(cx)).ok()??;
                let identifier = issue.identifier.clone();
                let started = linear.update(cx, |linear, cx| linear.start_issue(issue, cx));
                Some((identifier, started))
            });
            // The worktree exists by now, so this is reported on its own rather
            // than as the creation failing.
            if let Some((identifier, started)) = started
                && let Err(error) = started.await
            {
                log::error!("starting the Linear issue {identifier}: {error:#}");
                from.update(cx, |workspace, cx| {
                    workspace.show_error(
                        format!(
                            "Created the worktree, but could not update {identifier} in Linear: {error:#}"
                        ),
                        cx,
                    );
                });
            }
            Ok(Some(path))
        })
    }

    /// Deletes a worktree: closes the workspaces showing anything inside it,
    /// removes the repositories nested in it, then removes the worktree.
    ///
    /// It asks first, because this deletes a directory. It asks a second time
    /// when git refuses — which is what git does when a worktree has changes
    /// that removing it would lose — naming what git refused and why, rather
    /// than forcing straight away.
    ///
    /// A worktree of a project that keeps clones in `repos/` holds a worktree
    /// of each clone's repository. Those go first, each through its own
    /// repository: to the outer repository they are untracked files, so git
    /// refuses the outer worktree while they are there, and deleting them with
    /// it would leave each clone's repository holding a worktree that no
    /// longer exists, with its branch locked to it.
    ///
    /// The workspaces go before the directory does: a workspace whose folder
    /// has just stopped existing shows an empty tree and errors on every file
    /// watch. Every workspace inside the worktree goes, not only the one its
    /// row shows — one opened at a nested repository, say. And once the
    /// directory is gone, anything still showing it is closed too, and any
    /// project made of it removed: a workspace of a deleted folder no longer
    /// belongs to its repository, so it would otherwise turn up as a project
    /// of its own.
    fn delete_worktree(
        &mut self,
        repository: Entity<Repository>,
        root: PathBuf,
        name: SharedString,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Result<WorktreeDeletion>> {
        let Some(fs) = self.fs(cx) else {
            return Task::ready(Err(anyhow!(
                "Bench has no file system to delete worktrees with"
            )));
        };
        let multi_workspace = self.multi_workspace.clone();
        // The project git will be asked about again once this worktree is
        // gone; see `rediscover`.
        let project = repository_anchor(&repository, cx);
        // Asked of the repository's git directory rather than of `repository`,
        // which can be the worktree's own checkout and so gone by then.
        let common_dir = repository
            .read(cx)
            .snapshot()
            .common_dir_abs_path
            .to_path_buf();
        let deleted = self
            .tree(cx)
            .into_iter()
            .flat_map(|row| row.worktrees)
            .find(|worktree| worktree.root.as_deref() == Some(root.as_path()));
        let branch = deleted
            .as_ref()
            .and_then(|worktree| worktree.branch.clone());
        // A worktree on a remote host is none of this machine's files: its
        // terminals are ended there, and its branch deleted through the
        // repository, since its git directory is not here to open. Asked
        // through a workspace that outlives the deletion where there is one,
        // since the worktree's own workspaces are closed first.
        let survivor = deleted
            .as_ref()
            .filter(|worktree| worktree.key.host().is_some())
            .and_then(|worktree| {
                let multi_workspace = self.multi_workspace.upgrade()?;
                let multi_workspace = multi_workspace.read(cx);
                multi_workspace
                    .workspaces()
                    .find(|workspace| {
                        workspace
                            .read(cx)
                            .project_group_key(cx)
                            .matches(&worktree.key)
                            && workspace_root(workspace, cx)
                                .is_some_and(|workspace_root| !workspace_root.starts_with(&root))
                    })
                    .cloned()
                    .or_else(|| worktree.switch_from.clone())
            });
        let remote_project = survivor
            .as_ref()
            .map(|workspace| workspace.read(cx).project().clone());
        let repository = survivor
            .and_then(|workspace| {
                let root = workspace_root(&workspace, cx);
                workspace_repository(&OpenWorktree { workspace, root }, cx)
            })
            .unwrap_or(repository);
        // Offered to be closed only while it is open, and only when there is
        // a connection to close it through.
        let issue = deleted
            .and_then(|worktree| worktree.issue)
            .filter(|issue| !issue.state.kind.is_closed())
            .filter(|_| Linear::global(cx).is_some_and(|linear| linear.read(cx).is_connected()));

        cx.spawn_in(window, async move |this, cx| {
            let git = which::which("git").ok();
            let nested = if remote_project.is_some() {
                NestedWorktrees::default()
            } else {
                cx.background_spawn(nested_worktrees(fs.clone(), root.clone()))
                    .await
            };
            let mut detail = format!(
                "{} will be removed from disk. Terminals open in it are closed and the \
                 processes running in them are stopped.",
                root.display()
            );
            if let Some(branch) = &branch {
                detail.push_str(&format!(" Its branch “{branch}” is deleted too."));
            }
            if !nested.linked.is_empty() {
                detail.push_str(&format!(
                    "\n\nThe repositories inside it are removed from their own repositories \
                     first: {}.",
                    nested
                        .linked
                        .iter()
                        .map(|nested| nested.label(&root))
                        .collect::<Vec<_>>()
                        .join(", ")
                ));
            }
            let uncommitted = if remote_project.is_some() {
                Some("Anything not committed in it is deleted too.".to_string())
            } else {
                cx.background_spawn(uncommitted_work(
                    fs.clone(),
                    git.clone(),
                    root.clone(),
                    nested.clone(),
                ))
                .await
            };
            let (answer, answered) = futures::channel::oneshot::channel();
            let host = multi_workspace
                .update(cx, |multi_workspace, _| multi_workspace.workspace().clone())?;
            let shown = cx.update(|window, cx| {
                host.update(cx, |host, cx| {
                    host.toggle_modal(window, cx, |_, cx| {
                        DeleteWorktree::new(
                            name.clone(),
                            detail,
                            uncommitted,
                            issue.clone(),
                            answer,
                            cx,
                        )
                    });
                    host.active_modal::<DeleteWorktree>(cx).is_some()
                })
            })?;
            // A dialog already open that will not close keeps this one from
            // opening, which would otherwise read as the user saying no.
            anyhow::ensure!(
                shown,
                "Bench could not ask about deleting “{name}”: close the dialog open in Bench and try again"
            );
            // Dismissing the dialog drops the sender, which is a no.
            let Ok(close_issue) = answered.await else {
                return Ok(WorktreeDeletion::Declined);
            };

            // Closing can stop to ask about unsaved changes, and answering no
            // means the worktree stays. Deleting the directory anyway would
            // throw away the very work the prompt was protecting.
            let closed = multi_workspace
                .update_in(cx, |multi_workspace, window, cx| {
                    close_workspaces_inside(multi_workspace, &root, window, cx)
                })?
                .await?;
            if !closed {
                return Ok(WorktreeDeletion::Declined);
            }

            // Closing a workspace leaves its terminals' sessions running, and
            // a dev server or build still writing into the directory is what
            // makes git fail to empty it. Ended whether or not the worktree
            // was open: after a restart most of them are not.
            let ended = match &remote_project {
                Some(project) => {
                    let ended = cx.update(|_, cx| {
                        project.read(cx).end_remote_terminal_sessions_inside(&root, cx)
                    })?;
                    ended.await.map(|()| 0)
                }
                None => {
                    cx.background_spawn({
                        let root = root.clone();
                        async move { terminal::end_sessions_inside(&root) }
                    })
                    .await
                }
            };
            match ended {
                Ok(0) => {}
                Ok(count) => log::info!(
                    "ended {count} terminal session(s) running in {}",
                    root.display()
                ),
                Err(error) => log::warn!(
                    "could not end the terminal sessions in {}: {error:#}",
                    root.display()
                ),
            }

            // Forced, because the question above already named what this
            // discards: without it git refuses over a single untracked file.
            let removed = async {
                for nested in &nested.linked {
                    remove_nested(&fs, git.as_deref(), nested, true).await?;
                }
                repository
                    .update(cx, |repository, _| {
                        repository.remove_worktree(root.clone(), true)
                    })
                    .await??;
                anyhow::Ok(())
            }
            .await;
            // Shown, not only logged: a failure that only reached the log
            // looks like the button doing nothing.
            if let Err(error) = removed {
                log::error!("deleting the worktree {}: {error:#}", root.display());
                let message = format!("Could not delete “{name}”: {}", git_reason(&error));
                host.update(cx, |host, cx| host.show_error(message.clone(), cx));
                this.update(cx, |this, cx| this.rediscover(project.clone(), cx))
                    .ok();
                return Err(anyhow!(message));
            }

            if let Some(branch) = branch {
                if remote_project.is_some() {
                    repository
                        .update(cx, |repository, _| {
                            repository.delete_branch(false, branch.to_string(), true)
                        })
                        .await??;
                } else {
                    fs.open_repo(&common_dir, git.as_deref())?
                        .delete_branch(false, branch.to_string(), true)
                        .await?;
                }
            }

            multi_workspace
                .update_in(cx, |multi_workspace, window, cx| {
                    clear_deleted(multi_workspace, &root, window, cx);
                })
                .ok();
            cx.update(|_, cx| {
                WorktreeMetadataStore::global(cx)
                    .update(cx, |store, cx| store.remove(&root, cx));
            })?;
            this.update(cx, |this, cx| this.rediscover(project.clone(), cx))
                .ok();

            if close_issue && let Some(issue) = issue {
                let identifier = issue.identifier.clone();
                let closing = cx.update(|_, cx| {
                    Linear::global(cx)
                        .map(|linear| linear.update(cx, |linear, cx| linear.close_issue(issue, cx)))
                })?;
                if let Some(closing) = closing
                    && let Err(error) = closing.await
                {
                    log::error!("closing the Linear issue {identifier}: {error:#}");
                    host.update(cx, |host, cx| {
                        host.show_error(
                            format!(
                                "Deleted the worktree, but could not close {identifier} in Linear: {error:#}"
                            ),
                            cx,
                        );
                    });
                }
            }
            Ok(WorktreeDeletion::Deleted)
        })
    }

    /// The menu of a worktree row: opening its Linear issue when it has one,
    /// editing its title, copying its path, its colour — the colours a worktree can be, the one
    /// it is ticked, and going back to the one worked out from its folder —
    /// and deleting it, which every worktree but the repository's own
    /// checkout offers.
    fn deploy_row_menu(
        &mut self,
        root: PathBuf,
        issue: Option<SharedString>,
        delete: Option<(Entity<Repository>, SharedString)>,
        position: gpui::Point<gpui::Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let store = WorktreeMetadataStore::global(cx);
        let metadata = store.read(cx).get(&root, cx);
        let current = metadata.hue_for(&root);
        let chosen = metadata.hue.is_some();
        let this = cx.weak_entity();
        let menu = ContextMenu::build(window, cx, move |menu, _, _| {
            let path = root.to_string_lossy().into_owned();
            let delete_root = root.clone();
            menu.when_some(issue.clone(), |menu, identifier| {
                let this = this.clone();
                menu.entry(format!("Open {identifier}"), None, move |window, cx| {
                    this.update(cx, |this, cx| {
                        this.open_issue(identifier.clone(), window, cx)
                    })
                    .ok();
                })
            })
            .entry("Edit Title…", None, {
                let this = this.clone();
                let root = root.clone();
                move |window, cx| {
                    this.update(cx, |this, cx| this.edit_title(root.clone(), window, cx))
                        .ok();
                }
            })
            .entry("Copy Path", None, move |_, cx| {
                cx.write_to_clipboard(ClipboardItem::new_string(path.clone()));
            })
            .separator()
            .submenu("Colour", move |mut menu, _, _| {
                for hue in 0..HUES {
                    let name = HUE_NAMES.get(usize::from(hue)).copied().unwrap_or_default();
                    let store = store.clone();
                    let root = root.clone();
                    menu = menu.custom_entry(
                        move |_, _| {
                            h_flex()
                                .w_full()
                                .gap_2()
                                .child(div().size_3().rounded_full().bg(hue_color(hue)))
                                .child(Label::new(name))
                                .when(hue == current, |this| {
                                    this.child(
                                        div().flex_1().flex().justify_end().child(
                                            Icon::new(IconName::Check)
                                                .size(IconSize::Small)
                                                .color(Color::Accent),
                                        ),
                                    )
                                })
                                .into_any_element()
                        },
                        move |_, cx| {
                            store.update(cx, |store, cx| {
                                store.update(&root, |metadata| metadata.hue = Some(hue), cx)
                            });
                        },
                    );
                }
                let store = store.clone();
                let root = root.clone();
                menu.separator().toggleable_entry(
                    "Automatic",
                    !chosen,
                    IconPosition::Start,
                    None,
                    move |_, cx| {
                        store.update(cx, |store, cx| {
                            store.update(&root, |metadata| metadata.hue = None, cx)
                        });
                    },
                )
            })
            .when_some(delete, |menu, (repository, name)| {
                let this = this.clone();
                menu.separator()
                    .entry("Delete Worktree", None, move |window, cx| {
                        this.update(cx, |this, cx| {
                            this.delete_worktree(
                                repository.clone(),
                                delete_root.clone(),
                                name.clone(),
                                window,
                                cx,
                            )
                            .detach_and_log_err(cx);
                        })
                        .ok();
                    })
            })
        });
        let focus = menu.focus_handle(cx);
        window.defer(cx, move |window, cx| window.focus(&focus, cx));
        let subscription = cx.subscribe_in(&menu, window, |this, _, _: &DismissEvent, _, cx| {
            this.context_menu.take();
            cx.notify();
        });
        self.context_menu = Some((menu, position, subscription));
        cx.notify();
    }

    fn toggle_collapsed(&mut self, key: &GroupId, cx: &mut Context<Self>) {
        let view = cx.default_global::<PanelView>();
        match view.collapsed.iter().position(|held| held.matches(key)) {
            Some(index) => {
                view.collapsed.remove(index);
            }
            None => view.collapsed.push(key.clone()),
        }
        // Only the project that was clicked turns, and only from now.
        view.turning = Some((key.clone(), Instant::now()));
        cx.notify();
    }

    /// Whether the dock is open on this panel, which is what its own button in
    /// the activity bar draws: Zed's sidebar icon, filled while the panel is
    /// out and hollow while it is not. Asked of the workspace the window is
    /// showing, because that is the one whose dock is on screen.
    fn is_showing(&self, cx: &App) -> bool {
        let Some(multi_workspace) = self.multi_workspace.upgrade() else {
            return false;
        };
        let workspace = multi_workspace.read(cx).workspace().clone();
        let dock = workspace
            .read(cx)
            .dock_at_position(DockPosition::Left)
            .clone();
        let dock = dock.read(cx);
        dock.is_open()
            && dock
                .active_panel()
                .is_some_and(|panel| panel.persistent_name() == Self::persistent_name())
    }

    /// Whether any *other* worktree of the window has the panel out.
    ///
    /// Every workspace but this panel's own: this one is the one being built —
    /// [`Panel::starts_open`] is asked while the workspace is mid-update — so
    /// reading it here is a double lease and a panic. It is also the one with
    /// nothing to say, since the question is what the rest of the window is
    /// doing.
    fn showing_in_another_worktree(&self, cx: &App) -> bool {
        let Some(multi_workspace) = self.multi_workspace.upgrade() else {
            return false;
        };
        let own = self.workspace.entity_id();
        let workspaces: Vec<Entity<Workspace>> = multi_workspace
            .read(cx)
            .workspaces()
            .filter(|workspace| workspace.entity_id() != own)
            .cloned()
            .collect();
        workspaces.into_iter().any(|workspace| {
            let dock = workspace
                .read(cx)
                .dock_at_position(DockPosition::Left)
                .clone();
            let dock = dock.read(cx);
            dock.is_open()
                && dock
                    .active_panel()
                    .is_some_and(|panel| panel.persistent_name() == Self::persistent_name())
        })
    }

    /// What the filter box says, trimmed and lowercased, or nothing when it is
    /// empty.
    fn filter(&self, cx: &App) -> Option<String> {
        let filter = self.filter.text(cx).trim().to_lowercase();
        (!filter.is_empty()).then_some(filter)
    }

    fn is_collapsed(&self, key: &GroupId, cx: &App) -> bool {
        cx.try_global::<PanelView>()
            .is_some_and(|view| view.collapsed.iter().any(|held| held.matches(key)))
    }

    /// Whether this project's chevron should be drawn mid-turn, which is true
    /// only just after it was clicked.
    fn is_turning(&self, key: &GroupId, cx: &App) -> bool {
        cx.try_global::<PanelView>()
            .and_then(|view| view.turning.as_ref())
            .is_some_and(|(turning, at)| turning.matches(key) && at.elapsed() < CHEVRON_TURN)
    }

    fn render_repository(
        &self,
        row: &RepositoryRow,
        index: usize,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let key = GroupId::Project(row.key.clone());
        let collapsed = self.is_collapsed(&key, cx);
        let turning = self.is_turning(&key, cx);
        // Any workspace of this repository will do to create against: it only
        // needs the project, and every worktree of one repository shares it.
        let add = row
            .worktrees
            .iter()
            .find_map(|worktree| worktree.switch_from.clone())
            .zip(row.repository.clone());
        let add_key = row.key.clone();

        let remove_key = row.key.clone();
        let main_root = row.main_root();
        let icon = stored_project_icon(main_root.as_deref(), cx);

        ListItem::new(("repository", index))
            .spacing(ListItemSpacing::Sparse)
            .height(ROW_HEIGHT)
            .start_slot(
                h_flex()
                    .gap_1()
                    .child(render_chevron(index, collapsed, turning, cx))
                    // A project is a directory, or whatever the user said it
                    // is; a worktree is a branch. The rows are told apart by
                    // their icons before they are read.
                    .child(Icon::new(icon).size(IconSize::Small).color(Color::Muted)),
            )
            .child(
                Label::new(row.name.clone())
                    .single_line()
                    .truncate()
                    // A project the window has nothing open for reads as one of
                    // the user's rather than one of the window's.
                    .color(if row.is_open {
                        Color::Default
                    } else {
                        Color::Muted
                    }),
            )
            .end_slot(
                h_flex()
                    .gap_0p5()
                    .child(
                        IconButton::new(("add-worktree", index), IconName::Plus)
                            .icon_size(IconSize::Small)
                            .tooltip(Tooltip::text("New Worktree"))
                            .on_click(cx.listener(move |this, _, window, cx| match &add {
                                Some((from, repository)) => this.add_worktree(
                                    from.clone(),
                                    repository.clone(),
                                    add_key.clone(),
                                    None,
                                    false,
                                    window,
                                    cx,
                                ),
                                None => this.add_worktree_to_closed_project(
                                    add_key.clone(),
                                    None,
                                    false,
                                    window,
                                    cx,
                                ),
                            })),
                    )
                    .child(
                        IconButton::new(("remove-project", index), IconName::Close)
                            .icon_size(IconSize::Small)
                            .tooltip(Tooltip::text("Remove Project"))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.remove_project(remove_key.clone(), window, cx);
                            })),
                    ),
            )
            .when_some(main_root, |this, root| {
                this.on_secondary_mouse_down(cx.listener(
                    move |this, event: &gpui::MouseDownEvent, window, cx| {
                        cx.stop_propagation();
                        this.deploy_project_menu(root.clone(), icon, event.position, window, cx);
                    },
                ))
            })
            .on_click(cx.listener(move |this, _, _, cx| this.toggle_collapsed(&key, cx)))
    }

    /// The row a group of worktrees goes under when the panel is grouped by
    /// anything but project: a name and a count, and nothing to do but fold.
    fn render_heading(
        &self,
        section: &Section,
        index: usize,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let collapsed = self.is_collapsed(&section.id, cx);
        let turning = self.is_turning(&section.id, cx);
        let id = section.id.clone();
        ListItem::new(("heading", index))
            .spacing(ListItemSpacing::Sparse)
            .height(ROW_HEIGHT)
            .start_slot(render_chevron(index, collapsed, turning, cx))
            .child(
                h_flex()
                    .gap_1p5()
                    .child(Label::new(section.label.clone()).single_line().truncate())
                    .child(
                        Label::new(section.worktrees.len().to_string())
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                    ),
            )
            .on_click(cx.listener(move |this, _, _, cx| this.toggle_collapsed(&id, cx)))
    }

    /// The menu of a project row: the icons a project can be drawn with, the
    /// one it has ticked.
    fn deploy_project_menu(
        &mut self,
        root: PathBuf,
        current: IconName,
        position: gpui::Point<gpui::Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let store = WorktreeMetadataStore::global(cx);
        let current_team = store.read(cx).get(&root, cx).linear_team;
        let teams: Vec<linear::Team> = Linear::global(cx)
            .map(|linear| linear.read(cx).catalog().teams.clone())
            .unwrap_or_default();
        let menu = ContextMenu::build(window, cx, move |menu, _, _| {
            let team_store = store.clone();
            let team_root = root.clone();
            let menu = menu.submenu("Linear Team", move |mut menu, _, _| {
                let none_store = team_store.clone();
                let none_root = team_root.clone();
                menu = menu.toggleable_entry(
                    "None",
                    current_team.is_none(),
                    IconPosition::End,
                    None,
                    move |_, cx| {
                        none_store.update(cx, |store, cx| {
                            store.update(&none_root, |metadata| metadata.linear_team = None, cx)
                        });
                    },
                );
                for team in &teams {
                    let chosen = LinearTeam {
                        id: team.id.to_string(),
                        key: team.key.to_string(),
                        name: team.name.to_string(),
                    };
                    let selected = current_team
                        .as_ref()
                        .is_some_and(|current| current.id == chosen.id);
                    let team_store = team_store.clone();
                    let team_root = team_root.clone();
                    menu = menu.toggleable_entry(
                        format!("{} ({})", team.name, team.key),
                        selected,
                        IconPosition::End,
                        None,
                        move |_, cx| {
                            let chosen = chosen.clone();
                            team_store.update(cx, |store, cx| {
                                store.update(
                                    &team_root,
                                    |metadata| metadata.linear_team = Some(chosen),
                                    cx,
                                )
                            });
                        },
                    );
                }
                menu
            });
            menu.submenu("Icon", move |mut menu, _, _| {
                for (icon, label) in PROJECT_ICONS {
                    let store = store.clone();
                    let root = root.clone();
                    menu = menu.custom_entry(
                        move |_, _| {
                            h_flex()
                                .w_full()
                                .gap_2()
                                .child(Icon::new(icon).size(IconSize::Small).color(Color::Muted))
                                .child(Label::new(label))
                                .when(icon == current, |this| {
                                    this.child(
                                        div().flex_1().flex().justify_end().child(
                                            Icon::new(IconName::Check)
                                                .size(IconSize::Small)
                                                .color(Color::Accent),
                                        ),
                                    )
                                })
                                .into_any_element()
                        },
                        move |_, cx| {
                            // The folder is what a project is drawn with when
                            // nothing is stored, so choosing it stores nothing.
                            let stored = (icon != IconName::Folder).then(|| {
                                let name: &'static str = icon.into();
                                name.to_string()
                            });
                            store.update(cx, |store, cx| {
                                store.update(&root, |metadata| metadata.icon = stored, cx)
                            });
                        },
                    );
                }
                menu
            })
        });
        let focus = menu.focus_handle(cx);
        window.defer(cx, move |window, cx| window.focus(&focus, cx));
        let subscription = cx.subscribe_in(&menu, window, |this, _, _: &DismissEvent, _, cx| {
            this.context_menu.take();
            cx.notify();
        });
        self.context_menu = Some((menu, position, subscription));
        cx.notify();
    }

    /// A worktree as a card: what it is for above, which worktree it is below.
    ///
    /// The card leads with the worktree's stored title — its issue's, unless
    /// that was edited — and the worktree's name goes under it. Without a
    /// title the name leads, and the line under it holds only what else there
    /// is to say. The icon is always the branch, since every worktree is one;
    /// where its issue stands is on the issue's pill.
    fn render_worktree(
        &self,
        row: &WorktreeRow,
        project: Option<&SharedString>,
        siblings: Option<Arc<[PathBuf]>>,
        index: usize,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let is_open = row.workspace.is_some();
        // Deleting needs the repository that owns the worktree, and git will
        // not remove the repository's own checkout.
        let delete = (!row.is_main)
            .then(|| row.repository.clone())
            .flatten()
            .map(|repository| (repository, row.name.clone()));
        // What a click does: go to the worktree if the window has it open,
        // otherwise open it.
        let activate = row.workspace.clone();
        let open = row
            .root
            .clone()
            .filter(|_| !is_open)
            .map(|root| (row.key.clone(), root));
        let open_name = row.name.clone();
        // Only the repository's own checkout: it is where the branch everyone
        // else starts from lives, and keeping it level with its upstream is
        // the chore. A worktree's branch is pushed when its work is done.
        // Not on a remote host, where the sync's git would have to run.
        let is_local = row.key.host().is_none();
        let sync = match (&row.root, row.status.ahead_behind) {
            (Some(root), Some((ahead, behind)))
                if is_local && row.is_main && (ahead > 0 || behind > 0) =>
            {
                Some((root.clone(), ahead, behind))
            }
            _ => None,
        };
        let is_syncing = row.root.as_ref().is_some_and(|root| {
            cx.try_global::<ProjectScans>()
                .is_some_and(|scans| scans.syncing.contains(root))
        });

        let sync_button = sync.map(|(root, ahead, behind)| {
            if is_syncing {
                Icon::new(IconName::ArrowCircle)
                    .size(IconSize::XSmall)
                    .color(Color::Muted)
                    .with_rotate_animation(2)
                    .into_any_element()
            } else {
                IconButton::new(("sync", index), IconName::ArrowCircle)
                    .icon_size(IconSize::XSmall)
                    .icon_color(Color::Accent)
                    .tooltip(Tooltip::text(sync_description(ahead, behind)))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        cx.stop_propagation();
                        this.sync_worktree(root.clone(), ahead > 0, behind > 0, window, cx);
                    }))
                    .into_any_element()
            }
        });

        worktree_card(row, project, index, sync_button, cx)
            .ml_3()
            .mr_1p5()
            .when_some(
                row.root.clone().filter(|_| !row.is_main).zip(siblings),
                |this, (root, siblings)| {
                    let dragged = DraggedWorktree {
                        root: root.clone(),
                        name: row.name.clone(),
                        siblings,
                    };
                    let hovered = root.clone();
                    this.on_drag(dragged, |dragged, _, _, cx| {
                        cx.new(|_| DragPreview(dragged.name.clone()))
                    })
                    .drag_over::<DraggedWorktree>(move |style, dragged, _, cx| {
                        if dragged.siblings.contains(&hovered) {
                            style.border_color(cx.theme().colors().border_focused)
                        } else {
                            style
                        }
                    })
                    .on_drop(cx.listener(
                        move |this, dragged: &DraggedWorktree, _, cx| {
                            this.move_worktree(dragged, &root, cx)
                        },
                    ))
                },
            )
            .when_some(row.root.clone(), |this, root| {
                let issue = row.issue.as_ref().map(|issue| issue.identifier.clone());
                this.on_mouse_down(
                    gpui::MouseButton::Right,
                    cx.listener(move |this, event: &gpui::MouseDownEvent, window, cx| {
                        cx.stop_propagation();
                        this.deploy_row_menu(
                            root.clone(),
                            issue.clone(),
                            delete.clone(),
                            event.position,
                            window,
                            cx,
                        );
                    }),
                )
            })
            .on_click(cx.listener(move |this, _, window, cx| {
                match (activate.clone(), open.clone()) {
                    (Some(workspace), _) => this.activate(workspace, window, cx),
                    (None, Some((key, root))) => {
                        this.open_worktree(key, root, open_name.clone(), None, window, cx)
                    }
                    (None, None) => {}
                }
            }))
    }
}

impl WorktreePanel {
    /// Moves a dragged project to the place of the one it was dropped on.
    fn move_project(
        &mut self,
        dragged: &DraggedProject,
        target: &ProjectGroupKey,
        cx: &mut Context<Self>,
    ) {
        let Some(from) = dragged
            .order
            .iter()
            .position(|key| key.matches(&dragged.key))
        else {
            return;
        };
        let Some(to) = dragged.order.iter().position(|key| key.matches(target)) else {
            return;
        };
        if from == to {
            return;
        }
        let mut order = dragged.order.to_vec();
        let moved = order.remove(from);
        order.insert(to, moved);
        if let Some(multi_workspace) = self.multi_workspace.upgrade() {
            multi_workspace.update(cx, |multi_workspace, cx| {
                multi_workspace.reorder_project_groups(&order, cx)
            });
        }
        use_manual_order(cx);
    }

    /// Moves a dragged worktree to the place of the one it was dropped on,
    /// and stores the project's whole order: the order on screen may have come
    /// from a sort, and the moved worktree has to stay where it was dropped
    /// when the sort is left.
    fn move_worktree(&mut self, dragged: &DraggedWorktree, target: &Path, cx: &mut Context<Self>) {
        let Some(from) = dragged
            .siblings
            .iter()
            .position(|root| *root == dragged.root)
        else {
            return;
        };
        let Some(to) = dragged.siblings.iter().position(|root| root == target) else {
            return;
        };
        if from == to {
            return;
        }
        let mut order = dragged.siblings.to_vec();
        let moved = order.remove(from);
        order.insert(to, moved);
        WorktreeMetadataStore::global(cx).update(cx, |store, cx| {
            for (position, root) in order.iter().enumerate() {
                let position = u32::try_from(position).unwrap_or(u32::MAX);
                if store.get(root, cx).order != Some(position) {
                    store.update(root, |metadata| metadata.order = Some(position), cx);
                }
            }
        });
        use_manual_order(cx);
    }

    /// Pulls the commits the worktree's branch is behind by, then pushes the
    /// ones it is ahead by. Pulling only fast-forwards: a branch that has
    /// gone its own way needs a merge or a rebase, and which is not for a
    /// button to decide, so git's refusal is shown instead.
    fn sync_worktree(
        &mut self,
        root: PathBuf,
        push: bool,
        pull: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let started = cx
            .default_global::<ProjectScans>()
            .syncing
            .insert(root.clone());
        if !started {
            return;
        }
        cx.refresh_windows();
        cx.spawn_in(window, async move |_, cx| {
            let result = cx
                .background_spawn(sync_with_upstream(root.clone(), push, pull))
                .await;
            let refused = cx.update(|window, cx| {
                record_scan(cx, |scans| {
                    scans.syncing.remove(&root);
                    // Due again, so the counts the sync changed are asked for
                    // on the next draw. A refresh already in flight started
                    // before the sync and would land with the old counts.
                    if let Some(StatusScan::Found {
                        checked, _refresh, ..
                    }) = scans.statuses.get_mut(&root)
                    {
                        if let Some(due) = Instant::now().checked_sub(STATUS_REFRESH) {
                            *checked = due;
                        }
                        *_refresh = None;
                    }
                });
                result.err().map(|error| {
                    log::warn!("could not sync {}: {error:#}", root.display());
                    window.prompt(
                        gpui::PromptLevel::Warning,
                        "Could not sync with the upstream branch.",
                        Some(&git_reason(&error)),
                        &["OK"],
                        cx,
                    )
                })
            })?;
            if let Some(refused) = refused {
                refused.await?;
            }
            anyhow::Ok(())
        })
        .detach_and_log_err(cx);
    }

    /// Asks for a worktree's title, starting from the one it has. Opened on
    /// the workspace the window is showing, which is the one whose panel was
    /// clicked, and deferred for the reason given on [`Self::activate`].
    fn edit_title(&mut self, root: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        let multi_workspace = self.multi_workspace.clone();
        let title = WorktreeMetadataStore::global(cx)
            .read(cx)
            .get(&root, cx)
            .title
            .unwrap_or_default();
        window.defer(cx, move |window, cx| {
            let Some(workspace) = multi_workspace
                .upgrade()
                .map(|multi_workspace| multi_workspace.read(cx).workspace().clone())
            else {
                return;
            };
            workspace.update(cx, |workspace, cx| {
                workspace.toggle_modal(window, cx, move |window, cx| {
                    EditTitle::new(root, &title, window, cx)
                });
            });
        });
    }

    /// Opens an issue's tab in the worktree the window is showing. Deferred
    /// for the reason given on [`Self::activate`]: focusing the tab walks the
    /// docks, and a click handler holds this panel's lease.
    fn open_issue(
        &mut self,
        identifier: SharedString,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let multi_workspace = self.multi_workspace.clone();
        window.defer(cx, move |window, cx| {
            let Some(workspace) = multi_workspace
                .upgrade()
                .map(|multi_workspace| multi_workspace.read(cx).workspace().clone())
            else {
                return;
            };
            workspace.update(cx, |workspace, cx| {
                linear::open_issue(workspace, identifier, window, cx);
            });
        });
    }
}

/// A worktree as a card: what it is for above, which worktree it is below.
///
/// Shared by the panel and the worktree switcher so that both draw a worktree
/// the same way. What a click does, and the right-click menu, are the caller's.
/// `project` is named on the card when the card is not under its project's
/// row: grouped any other way, which project a worktree is in is not said
/// anywhere else.
/// A project row being dragged to another place in the panel.
struct DraggedProject {
    key: ProjectGroupKey,
    name: SharedString,
    /// Every project in the order the panel shows them, which is the order the
    /// drop is applied to: the window's own order may differ from what the
    /// sort has put on screen.
    order: Arc<[ProjectGroupKey]>,
}

/// A worktree card being dragged to another place in its project.
struct DraggedWorktree {
    root: PathBuf,
    name: SharedString,
    /// The roots of the project's worktrees as the panel shows them, the
    /// repository's own checkout left out: it stays first.
    siblings: Arc<[PathBuf]>,
}

/// What follows the pointer while something is dragged.
struct DragPreview(SharedString);

impl Render for DragPreview {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = cx.theme().colors();
        div()
            .px_2()
            .py_1()
            .rounded_md()
            .border_1()
            .border_color(colors.border)
            .bg(colors.elevated_surface_background)
            .child(Label::new(self.0.clone()).single_line())
    }
}

fn worktree_card(
    row: &WorktreeRow,
    project: Option<&SharedString>,
    index: usize,
    sync_button: Option<AnyElement>,
    cx: &App,
) -> Stateful<Div> {
    let is_open = row.workspace.is_some();
    let name = match &row.issue {
        Some(issue) => name_without_identifier(&row.name, &issue.identifier),
        None => row.name.clone(),
    };
    let (heading, subheading) = match row.title.clone() {
        Some(title) => (title, Some(name)),
        // Without a title the name leads, and the line under it names the
        // branch — which says something only when it is not the name
        // again: the repository's own checkout switched to a feature
        // branch, or a worktree whose branch was renamed. When the branch
        // doesn't diverge there is nothing else to say there, so it shows
        // the worktree's filesystem path instead of sitting empty.
        None => {
            let branch = row.branch.clone().filter(|branch| *branch != name);
            let subheading = branch.or_else(|| {
                row.root
                    .as_deref()
                    .map(|root| SharedString::from(root.display().to_string()))
            });
            (name, subheading)
        }
    };
    let subheading = match (project, subheading) {
        (Some(project), Some(subheading)) => Some(format!("{project} · {subheading}").into()),
        (Some(project), None) => Some(project.clone()),
        (None, subheading) => subheading,
    };
    let text_color = if is_open {
        Color::Default
    } else {
        Color::Muted
    };
    let colors = cx.theme().colors();
    let is_quiet = is_quiet(row, SystemTime::now());

    v_flex()
        .id(("worktree", index))
        .my_0p5()
        .px_2()
        .py_1p5()
        .gap_0p5()
        .rounded_md()
        .border_1()
        .cursor_pointer()
        .map(|card| {
            if row.is_active {
                card.border_color(colors.border_selected)
                    .bg(colors.ghost_element_selected)
            } else {
                card.border_color(colors.border_variant)
                    .bg(colors.ghost_element_background)
                    .when(is_quiet, |card| card.opacity(QUIET_OPACITY))
                    // Brought back up under the pointer, so that the card
                    // about to be clicked is the one that stands out.
                    .hover(|card| card.bg(colors.ghost_element_hover).opacity(1.))
            }
        })
        .when_some(row_tooltip(row), |this, tooltip| {
            this.tooltip(Tooltip::text(tooltip))
        })
        .child(
            h_flex()
                .w_full()
                .min_w_0()
                .gap_1p5()
                .child(Icon::new(IconName::GitBranch).size(IconSize::Small).color(
                    if row.is_active {
                        // The worktree the window is showing. One
                        // accented icon says which of them you are in
                        // from across the tree.
                        Color::Accent
                    } else if is_open {
                        Color::Muted
                    } else {
                        // A worktree that exists but is not open in
                        // this window: the card is there to be
                        // clicked, and should not read as one of the
                        // window's own.
                        Color::Ignored
                    },
                ))
                .child(
                    h_flex()
                        .flex_1()
                        .min_w_0()
                        .gap_1()
                        .child(
                            // Truncated: a long title would otherwise
                            // widen the card past the panel.
                            div().min_w_0().child(
                                Label::new(heading)
                                    .single_line()
                                    .truncate()
                                    .color(text_color),
                            ),
                        )
                        .children(sync_button),
                )
                .children(row.status.last_edit.and_then(|at| {
                    let ago = SystemTime::now().duration_since(at).ok()?;
                    Some(
                        Label::new(edited_ago(ago))
                            .size(LabelSize::XSmall)
                            .color(Color::Muted)
                            .flex_none(),
                    )
                }))
                .children(render_processes(index, &row.processes))
                .children(render_agents(index, &row.agents))
                .children(row.models.iter().enumerate().map(|(position, model)| {
                    let active = row.agents.working + row.agents.needs_input > 0;
                    model.badge(("worktree-model", index * 8 + position), active)
                })),
        )
        // Always drawn, empty or not, so that every card is the same
        // height: a card with nothing more to say — the repository's own
        // checkout, usually — would otherwise sit shorter than the rest.
        .child(
            h_flex()
                .w_full()
                .min_w_0()
                .h_5()
                .gap_1p5()
                // Holds the icon's room, so the name sits under the
                // title rather than under the icon.
                .child(div().flex_none().size(IconSize::Small.rems()))
                .child(div().flex_1().min_w_0().children(subheading.map(|name| {
                    Label::new(name)
                        .size(LabelSize::Small)
                        .color(Color::Muted)
                        .single_line()
                        .truncate()
                })))
                .children(render_changes(index, row.status.changes))
                .children(
                    row.status
                        .ahead_behind
                        .and_then(|(ahead, behind)| render_ahead_behind(index, ahead, behind)),
                )
                .children(
                    row.pull_request
                        .map(|state| render_pull_request(state, index)),
                )
                .children(row.issue.as_deref().map(render_issue_pill)),
        )
}

/// A Linear issue's state, as Linear draws it: its group's icon in the colour
/// the team gave the state.
fn render_issue_state(issue: &Issue) -> Icon {
    Icon::new(issue.state.kind.icon())
        .size(IconSize::Small)
        .map(|icon| match issue.state.color() {
            Some(color) => icon.color(Color::Custom(color)),
            None => icon.color(Color::Muted),
        })
}

/// What became of the pull request opened from a worktree's branch. At the end
/// of the row, with the agents: both are what is happening to the worktree,
/// where the icon at the start says what it is.
fn render_pull_request(state: PullRequestState, index: usize) -> impl IntoElement {
    div()
        .id(("pull-request", index))
        .child(
            Icon::new(IconName::PullRequest)
                .size(IconSize::XSmall)
                .color(pull_request_color(state)),
        )
        .tooltip(Tooltip::text(format!("Pull request: {}", state.label())))
}

/// What a worktree row says on hover: the branch in full, since a linked row
/// shows it shortened, and the issue it is for.
fn row_tooltip(row: &WorktreeRow) -> Option<String> {
    let issue = row.issue.as_ref()?;
    let branch = row.branch.as_ref().unwrap_or(&row.name);
    Some(format!(
        "{branch}\n{} · {}: {}",
        issue.identifier, issue.state.name, issue.title
    ))
}

/// A linked worktree's name with the issue identifier it starts with taken
/// off, since the row already shows the identifier: `RB-146-connect-extras`
/// is `connect-extras`, and so is `dev-rb-146-connect-extras`, whose
/// directory name flattened a `dev/` branch prefix. A name that is nothing but
/// the identifier, or does not carry it, is left whole.
fn name_without_identifier(name: &str, identifier: &str) -> SharedString {
    let lowercase_name = name.to_ascii_lowercase();
    let lowercase_identifier = identifier.to_ascii_lowercase();
    let rest = lowercase_name
        .find(&lowercase_identifier)
        .filter(|start| *start == 0 || name[..*start].ends_with(['-', '/']))
        .and_then(|start| name.get(start + identifier.len()..))
        .map(|rest| rest.trim_start_matches(['-', '_', '/']))
        .filter(|rest| !rest.is_empty());
    SharedString::from(rest.unwrap_or(name).to_string())
}

/// The height of a row, project and worktree alike.
///
/// Taller than what the list item's own padding gives it, which is sized for a
/// long list read at a glance. This one is short — a handful of projects and
/// their worktrees — and its rows are click targets you aim at, so they are
/// given the room. In rems, so that it follows the UI font size.
const ROW_HEIGHT: Rems = Rems(2.25);

/// How long the chevron takes to turn. Short enough that expanding still feels
/// like a direct response to the click, long enough to be seen.
const CHEVRON_TURN: Duration = Duration::from_millis(120);

/// The icons a project can be drawn with, by what each one says it is. A few
/// that read as kinds of project rather than the whole icon set, most of which
/// are actions and would make a project look like a button, then the languages
/// and frameworks a project can be written in.
const PROJECT_ICONS: [(IconName, &str); 50] = [
    (IconName::Folder, "Folder"),
    (IconName::Code, "Code"),
    (IconName::Terminal, "Terminal"),
    (IconName::Server, "Server"),
    (IconName::DatabaseZap, "Database"),
    (IconName::Public, "Web"),
    (IconName::Screen, "App"),
    (IconName::Smartphone, "Mobile"),
    (IconName::Box, "Package"),
    (IconName::Blocks, "Library"),
    (IconName::Workflow, "Flow"),
    (IconName::Book, "Docs"),
    (IconName::ToolHammer, "Tools"),
    (IconName::Settings, "Config"),
    (IconName::ChartBar, "Data"),
    (IconName::Sparkle, "AI"),
    (IconName::House, "Home"),
    (IconName::Person, "User"),
    (IconName::Building, "Business"),
    (IconName::Banknote, "Money"),
    (IconName::Wallet, "Wallet"),
    (IconName::Receipt, "Invoice"),
    (IconName::ShoppingCart, "Shop"),
    (IconName::Calendar, "Calendar"),
    (IconName::GraduationCap, "Learning"),
    (IconName::Heart, "Heart"),
    (IconName::Rocket, "Rocket"),
    (IconName::Flame, "Flame"),
    (IconName::Star, "Star"),
    (IconName::LangC, "C"),
    (IconName::LangCpp, "C++"),
    (IconName::LangDart, "Dart / Flutter"),
    (IconName::LangDocker, "Docker"),
    (IconName::LangElixir, "Elixir"),
    (IconName::LangGo, "Go"),
    (IconName::LangHaskell, "Haskell"),
    (IconName::LangJava, "Java"),
    (IconName::LangJavascript, "JavaScript"),
    (IconName::LangKotlin, "Kotlin"),
    (IconName::LangLua, "Lua"),
    (IconName::LangPhp, "PHP"),
    (IconName::LangPython, "Python"),
    (IconName::LangReact, "React"),
    (IconName::LangRuby, "Ruby"),
    (IconName::LangRust, "Rust"),
    (IconName::LangScala, "Scala"),
    (IconName::LangSwift, "Swift"),
    (IconName::LangTypescript, "TypeScript"),
    (IconName::LangVue, "Vue"),
    (IconName::LangZig, "Zig"),
];

/// The icon stored for a project, or the folder when none is, or when the one
/// stored is not an icon Bench has.
fn project_icon(stored: Option<&str>) -> IconName {
    stored
        .and_then(|name| name.parse::<IconName>().ok())
        .unwrap_or(IconName::Folder)
}

fn stored_project_icon(main_root: Option<&Path>, cx: &App) -> IconName {
    let stored = main_root.and_then(|root| {
        WorktreeMetadataStore::try_global(cx).and_then(|store| store.read(cx).get(root, cx).icon)
    });
    project_icon(stored.as_deref())
}

/// That something other than an agent is running in one of the worktree's
/// terminals, with what it is on hover.
fn render_processes(index: usize, processes: &[SharedString]) -> Option<AnyElement> {
    if processes.is_empty() {
        return None;
    }
    let commands = processes
        .iter()
        .map(|command| command.as_ref())
        .collect::<Vec<_>>()
        .join(", ");
    Some(
        div()
            .id(("processes", index))
            .flex_none()
            .child(
                Icon::new(IconName::PlayFilled)
                    .size(IconSize::Small)
                    .color(Color::Success),
            )
            .tooltip(Tooltip::text(format!("Running: {commands}")))
            .into_any_element(),
    )
}

/// Whether an agent is at work in the worktree, and what it is doing: Claude's
/// mark, in the colour of whatever wants you most.
/// How many agents there are is left to the tooltip; the card only needs to
/// say that one is there and whether it is waiting on you.
fn render_agents(index: usize, agents: &AgentSummary) -> Option<AnyElement> {
    let state = agents.state()?;
    let total = agents.total();
    let summary = if agents.needs_input > 0 {
        format!("{} of {total} waiting for you", agents.needs_input)
    } else if agents.working > 0 {
        format!("{} of {total} working", agents.working)
    } else {
        format!("{total} idle")
    };

    // Not animated: a repeating animation requests a frame on every refresh,
    // which redraws the whole window for as long as an agent is working.
    Some(
        div()
            .id(("agents", index))
            .flex_none()
            .child(
                Icon::new(IconName::AiClaude)
                    .size(IconSize::Small)
                    .color(agent_state_color(state)),
            )
            .tooltip(Tooltip::text(format!(
                "{total} agent{}: {summary}",
                if total == 1 { "" } else { "s" }
            )))
            .into_any_element(),
    )
}

/// A worktree's Linear issue: where it stands, as Linear draws it, and its
/// identifier. Plain, with no box around it, because the title above is what
/// the card is about and this is a detail of it.
fn render_issue_pill(issue: &Issue) -> impl IntoElement {
    h_flex()
        .flex_none()
        .gap_0p5()
        .child(render_issue_state(issue).size(IconSize::XSmall))
        .child(
            Label::new(issue.identifier.clone())
                .size(LabelSize::XSmall)
                .color(Color::Muted),
        )
}

/// How many changes a worktree has that are not committed, when it has any.
fn render_changes(index: usize, changes: usize) -> Option<impl IntoElement> {
    (changes > 0).then(|| {
        div()
            .id(("changes", index))
            .flex_none()
            .child(
                Label::new(format!("{changes} changed"))
                    .size(LabelSize::XSmall)
                    .color(Color::Muted),
            )
            .tooltip(Tooltip::text(format!(
                "{changes} uncommitted change{}",
                if changes == 1 { "" } else { "s" }
            )))
    })
}

/// How the branch stands against its upstream, when it is anywhere but level
/// with it: commits to push, and commits to pull as of the last fetch.
fn render_ahead_behind(index: usize, ahead: u32, behind: u32) -> Option<impl IntoElement> {
    if ahead == 0 && behind == 0 {
        return None;
    }
    let mut counts = Vec::new();
    let mut explained = Vec::new();
    if ahead > 0 {
        counts.push(format!("↑{ahead}"));
        explained.push(format!("{ahead} to push"));
    }
    if behind > 0 {
        counts.push(format!("↓{behind}"));
        explained.push(format!("{behind} to pull, as of the last fetch"));
    }
    Some(
        div()
            .id(("ahead-behind", index))
            .flex_none()
            .child(
                Label::new(counts.join(" "))
                    .size(LabelSize::XSmall)
                    .color(Color::Muted),
            )
            .tooltip(Tooltip::text(format!("Commits {}", explained.join("; ")))),
    )
}

/// What the sync button will do, for its tooltip.
fn sync_description(ahead: u32, behind: u32) -> String {
    let commits = |count: u32| format!("{count} commit{}", if count == 1 { "" } else { "s" });
    match (ahead, behind) {
        (0, behind) => format!("Pull {}", commits(behind)),
        (ahead, 0) => format!("Push {}", commits(ahead)),
        (ahead, behind) => format!("Pull {} and push {}", commits(behind), commits(ahead)),
    }
}

/// How long a worktree can sit untouched, by you or its agent, before its card
/// is dimmed. Long enough for lunch or a meeting, short enough that yesterday's
/// worktrees have faded by morning.
const QUIET_AFTER: Duration = Duration::from_secs(6 * 60 * 60);

const QUIET_OPACITY: f32 = 0.5;

/// Whether a worktree's card is dimmed, so the ones being worked on stand out
/// from the ones that are not. Never the one the window is showing, nor one
/// whose agent is busy or waiting on you, however long since anything changed.
fn is_quiet(row: &WorktreeRow, now: SystemTime) -> bool {
    if row.is_active || row.agents.working + row.agents.needs_input > 0 {
        return false;
    }
    // Unknown until git status has answered, and a card should not flicker
    // dim and back while it does.
    let Some(touched) = row.last_active.max(row.status.last_edit) else {
        return false;
    };
    now.duration_since(touched)
        .is_ok_and(|untouched| untouched >= QUIET_AFTER)
}

/// How long ago a worktree was last edited, as briefly as a card has room for.
fn edited_ago(elapsed: Duration) -> String {
    const MINUTE: u64 = 60;
    const HOUR: u64 = 60 * MINUTE;
    const DAY: u64 = 24 * HOUR;
    const WEEK: u64 = 7 * DAY;
    const MONTH: u64 = 30 * DAY;
    const YEAR: u64 = 365 * DAY;

    let seconds = elapsed.as_secs();
    match seconds {
        0..MINUTE => "just now".to_string(),
        MINUTE..HOUR => format!("{}m ago", seconds / MINUTE),
        HOUR..DAY => format!("{}h ago", seconds / HOUR),
        DAY..WEEK => format!("{}d ago", seconds / DAY),
        WEEK..MONTH => format!("{}w ago", seconds / WEEK),
        MONTH..YEAR => format!("{}mo ago", seconds / MONTH),
        _ => format!("{}y ago", seconds / YEAR),
    }
}

/// The button in the panel's header that chooses how its worktrees are
/// grouped and sorted.
fn render_arrangement_menu(
    current: Arrangement,
    projects: Arc<[ProjectChoice]>,
    any_hidden: bool,
) -> impl IntoElement {
    PopoverMenu::new("worktree-arrangement")
        .trigger_with_tooltip(
            IconButton::new("worktree-arrangement-trigger", IconName::Filter)
                .icon_size(IconSize::Small)
                .toggle_state(current != Arrangement::default() || any_hidden),
            Tooltip::text("Group, Sort, and Show"),
        )
        .anchor(gpui::Anchor::TopRight)
        .menu(move |window, cx| {
            let projects = projects.clone();
            Some(ContextMenu::build(window, cx, move |mut menu, _, _| {
                menu = menu.header("Group By");
                for group_by in GroupBy::ALL {
                    menu = menu.toggleable_entry(
                        group_by.label(),
                        current.group_by == group_by,
                        IconPosition::End,
                        None,
                        move |_, cx| {
                            set_arrangement(
                                Arrangement {
                                    group_by,
                                    ..current
                                },
                                cx,
                            );
                        },
                    );
                }
                menu = menu.separator().header("Sort By");
                for sort_by in SortBy::ALL {
                    menu = menu.toggleable_entry(
                        sort_by.label(),
                        current.sort_by == sort_by,
                        IconPosition::End,
                        None,
                        move |_, cx| {
                            set_arrangement(Arrangement { sort_by, ..current }, cx);
                        },
                    );
                }
                if projects.is_empty() {
                    return menu;
                }
                menu.separator()
                    .submenu("Projects", move |mut menu, _, _| {
                        // Open while projects are ticked, so that setting a
                        // few aside is one trip into the menu rather than one
                        // per project.
                        menu = menu.keep_open_on_confirm(true).custom_entry(
                            |_, _| Label::new("Show All").into_any_element(),
                            |_, cx| set_hidden_projects(HiddenProjects::default(), cx),
                        );
                        menu = menu.separator();
                        for project in projects.iter() {
                            let shown_id = project.id.clone();
                            let toggled_id = project.id.clone();
                            let name = project.name.clone();
                            // Drawn from the stored set each time rather than
                            // captured: a submenu cannot be rebuilt, so a
                            // captured tick would stay as it was when opened.
                            menu = menu.custom_entry(
                                move |_, cx| {
                                    let shown = !hidden_projects(cx).contains(&shown_id);
                                    h_flex()
                                        .w_full()
                                        .gap_2()
                                        .justify_between()
                                        .child(Label::new(name.clone()).single_line())
                                        .when(shown, |this| {
                                            this.child(
                                                Icon::new(IconName::Check)
                                                    .size(IconSize::Small)
                                                    .color(Color::Accent),
                                            )
                                        })
                                        .into_any_element()
                                },
                                move |_, cx| {
                                    let hidden = hidden_projects(cx).contains(&toggled_id);
                                    set_project_hidden(&toggled_id, !hidden, cx);
                                },
                            );
                        }
                        menu
                    })
            }))
        })
}

/// The line under the list saying projects are hidden, so that a filtered
/// panel never passes for the whole of it — and whether an agent in one of
/// them is waiting, so setting a project aside does not mean missing it.
fn render_hidden_footer(hidden: usize, waiting: usize, cx: &App) -> impl IntoElement {
    h_flex()
        .w_full()
        .px_2()
        .py_1()
        .gap_1()
        .border_t_1()
        .border_color(cx.theme().colors().border_variant)
        .child(
            Label::new(format!(
                "{hidden} hidden project{}",
                if hidden == 1 { "" } else { "s" }
            ))
            .size(LabelSize::Small)
            .color(Color::Muted),
        )
        .when(waiting > 0, |this| {
            this.child(
                h_flex()
                    .gap_0p5()
                    .child(
                        Icon::new(IconName::AiClaude)
                            .size(IconSize::XSmall)
                            .color(agent_state_color(AgentState::NeedsInput)),
                    )
                    .child(
                        Label::new(format!("{waiting} waiting for you"))
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                    ),
            )
        })
        .child(div().flex_1())
        .child(
            Button::new("show-hidden-projects", "Show All")
                .label_size(LabelSize::Small)
                .on_click(|_, _, cx| set_hidden_projects(HiddenProjects::default(), cx)),
        )
}

/// The disclosure chevron, turning a quarter circle as the repository opens and
/// closes.
///
/// It animates only when `turning` — when this project's own chevron was just
/// clicked. Every other time it is drawn already at rest: `with_animation`
/// replays whenever its element is mounted, and a panel is mounted afresh each
/// time its worktree comes forward, so animating unconditionally made every
/// chevron in the panel spin on every switch between worktrees.
fn render_chevron(index: usize, collapsed: bool, turning: bool, cx: &App) -> AnyElement {
    // Drawn as an `svg` rather than a `ui::Icon` because rotating an `Icon`
    // needs a trait that `ui` keeps to itself, and this needs no upstream
    // change to reach.
    let size = IconSize::XSmall.rems();
    let at_rest = if collapsed { 0. } else { 0.25 };
    let chevron = svg()
        .size(size)
        .path(IconName::ChevronRight.path())
        .text_color(Color::Muted.color(cx));
    if !turning {
        return chevron
            .with_transformation(Transformation::rotate(percentage(at_rest)))
            .into_any_element();
    }
    chevron
        .with_animation(
            // Two ids, one per state, so a toggle remounts the element.
            ("chevron", 2 * index + usize::from(collapsed)),
            Animation::new(CHEVRON_TURN),
            move |chevron, delta| {
                let quarter_turn = if collapsed { 1. - delta } else { delta } * 0.25;
                chevron.with_transformation(Transformation::rotate(percentage(quarter_turn)))
            },
        )
        .into_any_element()
}

/// One group of worktrees as the panel draws it, under a project row or under
/// a heading.
struct Section<'a> {
    id: GroupId,
    /// The project this section is, when the panel is grouped by project.
    project: Option<&'a RepositoryRow>,
    label: SharedString,
    /// Where the section goes among the others, before recency or name;
    /// see [`group_of`].
    rank: usize,
    /// Each worktree with the project it belongs to.
    worktrees: Vec<(&'a RepositoryRow, &'a WorktreeRow)>,
}

/// The tree regrouped and reordered as `arrangement` says.
///
/// Groups with an order of their own — agent status by how much it wants
/// you, phases in the order work goes through them, issue states by how far
/// along they are — keep it whatever the sort. Projects and Linear projects
/// have none, and follow the sort.
fn arrange(tree: &[RepositoryRow], arrangement: Arrangement) -> Vec<Section<'_>> {
    let Arrangement { group_by, sort_by } = arrangement;
    let mut ordered: Vec<&RepositoryRow> = tree.iter().collect();
    // By name so a row does not move when an unrelated worktree is opened or
    // closed. Stable, so that projects of the same name keep their order.
    if sort_by != SortBy::Manual {
        ordered.sort_by(|a, b| a.name.cmp(&b.name));
    }
    let mut sections: Vec<Section<'_>> = Vec::new();
    if group_by == GroupBy::Project {
        sections.extend(ordered.iter().copied().map(|row| {
            Section {
                id: GroupId::Project(row.key.clone()),
                project: Some(row),
                label: row.name.clone(),
                rank: 0,
                worktrees: row
                    .worktrees
                    .iter()
                    .map(|worktree| (row, worktree))
                    .collect(),
            }
        }));
    } else {
        for row in ordered.iter().copied() {
            for worktree in &row.worktrees {
                let (rank, label) = group_of(group_by, worktree);
                match sections.iter_mut().find(|section| section.label == label) {
                    Some(section) => section.worktrees.push((row, worktree)),
                    None => sections.push(Section {
                        id: GroupId::Heading(group_by, label.clone()),
                        project: None,
                        label,
                        rank,
                        worktrees: vec![(row, worktree)],
                    }),
                }
            }
        }
    }

    // Stable sorts throughout, so that whatever recency does not decide stays
    // in the tree's own order: projects by name, and a project's own checkout
    // ahead of its other worktrees.
    match sort_by {
        SortBy::Name => {}
        SortBy::Manual => {
            for section in &mut sections {
                section.worktrees.sort_by_key(|(_, worktree)| {
                    (!worktree.is_main, worktree.order.unwrap_or(u32::MAX))
                });
            }
        }
        SortBy::AgentActivity | SortBy::RecentWork => {
            for section in &mut sections {
                section
                    .worktrees
                    .sort_by_key(|(_, worktree)| std::cmp::Reverse(sort_by.recency(worktree)));
            }
        }
    }
    let by_recency = matches!(sort_by, SortBy::AgentActivity | SortBy::RecentWork)
        && matches!(group_by, GroupBy::Project | GroupBy::LinearProject);
    let latest = |section: &Section| {
        section
            .worktrees
            .iter()
            .filter_map(|(_, worktree)| sort_by.recency(worktree))
            .max()
    };
    sections.sort_by(|a, b| {
        a.rank.cmp(&b.rank).then_with(|| {
            if by_recency {
                latest(b).cmp(&latest(a))
            } else if group_by == GroupBy::LinearProject {
                a.label.cmp(&b.label)
            } else {
                std::cmp::Ordering::Equal
            }
        })
    });
    sections
}

/// The heading a worktree goes under, and where that heading ranks among the
/// others; see [`arrange`].
fn group_of(group_by: GroupBy, worktree: &WorktreeRow) -> (usize, SharedString) {
    let no_agent = || (usize::MAX, SharedString::new_static("No Agent"));
    match group_by {
        GroupBy::Project => (0, SharedString::default()),
        GroupBy::AgentState => match worktree.agents.state() {
            Some(AgentState::NeedsInput) => (0, "Needs Input".into()),
            Some(AgentState::Working) => (1, "Working".into()),
            Some(AgentState::Idle) => (2, "Idle".into()),
            None => no_agent(),
        },
        GroupBy::AgentPhase => match worktree.phase {
            Some(phase) => (
                Phase::ALL
                    .iter()
                    .position(|candidate| *candidate == phase)
                    .unwrap_or(Phase::ALL.len()),
                phase.label().into(),
            ),
            // An agent whose transcript has not said what it is doing yet.
            None if !worktree.agents.is_empty() => (Phase::ALL.len(), "Unknown Phase".into()),
            None => no_agent(),
        },
        GroupBy::LinearProject => match worktree
            .issue
            .as_ref()
            .and_then(|issue| issue.project.as_ref())
        {
            Some(project) => (0, project.name.clone()),
            None => (1, "No Linear Project".into()),
        },
        GroupBy::IssueState => {
            // Furthest from done first, after what is being worked on now:
            // the panel is about work in progress.
            const ORDER: [StateType; 7] = [
                StateType::Started,
                StateType::Unstarted,
                StateType::Triage,
                StateType::Backlog,
                StateType::Completed,
                StateType::Canceled,
                StateType::Other,
            ];
            match &worktree.issue {
                Some(issue) => (
                    ORDER
                        .iter()
                        .position(|kind| *kind == issue.state.kind)
                        .unwrap_or(ORDER.len()),
                    issue.state.kind.label().into(),
                ),
                None => (usize::MAX, "No Issue".into()),
            }
        }
    }
}

/// The path the repository's worktree names are relative to: its own checkout.
///
/// Derived from the common git directory rather than the work directory, so a
/// project opened at a linked worktree still anchors on the repository.
fn repository_anchor(repository: &Entity<Repository>, cx: &App) -> Option<PathBuf> {
    let snapshot = repository.read(cx).snapshot();
    repo_identity_path_if_local(&snapshot.common_dir_abs_path, snapshot.path_style)
        .map(Path::to_path_buf)
}

/// One row of a repository group, decided but not yet dressed in entities.
struct RowPlan {
    /// `None` for a row that has no worktree to take a name from, which is a
    /// workspace the repository's list did not account for.
    name: Option<SharedString>,
    /// The branch this worktree has checked out, which is what a pull request
    /// is keyed by. `None` for a detached head, and for a row git said nothing
    /// about — the directory's name is not a branch name, so guessing one
    /// would colour rows by coincidence.
    branch: Option<SharedString>,
    root: Option<PathBuf>,
    /// Index into the group's open workspaces, when this worktree is one.
    open: Option<usize>,
    /// The repository's own checkout, which git will not let us remove.
    is_main: bool,
}

/// Which rows a repository group has, in the order they are drawn.
///
/// Kept apart from the entities so the decisions are testable on their own:
/// every worktree appears whether or not it is open, an open workspace is never
/// dropped even if it is missing from the list, and the order does not depend
/// on what happens to be open — a row must not move under the pointer because
/// something else was opened.
fn plan_rows(
    linked: &[GitWorktree],
    open_roots: &[Option<PathBuf>],
    anchor: Option<&Path>,
) -> Vec<RowPlan> {
    // The repository's own checkout is usually not in `linked` at all — the
    // snapshot leaves out the worktree the project is open at — so the name
    // anchor falls back to the repository's own path, as the worktree picker's
    // does. Without it every worktree in a `<name>/<repo>` layout is named
    // after the repository instead of after itself.
    let main = linked
        .iter()
        .find(|worktree| worktree.is_main)
        .map(|worktree| worktree.path.clone())
        .or_else(|| anchor.map(Path::to_path_buf));

    let mut plans: Vec<RowPlan> = linked
        .iter()
        .map(|worktree| RowPlan {
            name: Some(worktree_display_name(worktree, main.as_deref())),
            branch: worktree_branch(worktree),
            root: Some(worktree.path.clone()),
            open: open_roots
                .iter()
                .position(|root| root.as_deref() == Some(worktree.path.as_path())),
            // The repository's own checkout is the one git will not remove.
            // It is normally absent from `linked`, but a repository opened at
            // a linked worktree does list it.
            is_main: worktree.is_main || Some(worktree.path.as_path()) == anchor,
        })
        .collect();

    // Anything open but absent from the repository's list still belongs in the
    // panel: a workspace with no git repository at all, or one whose root does
    // not match a worktree path. Hiding what the window is actually showing
    // would be worse than an unexplained row.
    for (index, root) in open_roots.iter().enumerate() {
        if plans.iter().any(|plan| plan.open == Some(index)) {
            continue;
        }
        plans.push(RowPlan {
            name: None,
            branch: None,
            // The row the snapshot leaves out is the checkout the project is
            // open at, so this is where the repository's own worktree usually
            // lands — undeletable, and first in the list.
            is_main: root.as_deref().is_some() && root.as_deref() == anchor,
            root: root.clone(),
            open: Some(index),
        });
    }

    // A project the panel knows only as a path — one git reported no worktrees
    // for, because it is not a repository or could not be asked — is still a
    // checkout the user can open.
    if let Some(anchor) = anchor
        && !plans
            .iter()
            .any(|plan| plan.root.as_deref() == Some(anchor))
    {
        plans.push(RowPlan {
            name: None,
            branch: None,
            root: Some(anchor.to_path_buf()),
            open: None,
            is_main: true,
        });
    }

    // By name, then the repository's own checkout first: opening or closing a
    // worktree never reorders the rest.
    plans.sort_by(|a, b| a.name.cmp(&b.name));
    if let Some(main_row) = plans
        .iter()
        .position(|plan| plan.root.is_some() && plan.root == main)
    {
        let main_row = plans.remove(main_row);
        plans.insert(0, main_row);
    }
    plans
}

/// Asks for the name of a new worktree, and which Linear issue it is for.
///
/// The name is the whole answer: it names the directory the worktree is created
/// in and the branch that is created with it. Where it goes is shown rather
/// than asked; see [`worktrees_directory`].
///
/// A description can be typed in place of a name. It becomes the worktree's
/// title, and the name is made from it; see [`name_from_description`].
///
/// With Linear connected and a Linear team set on the project, an issue of
/// that team can be linked first, and linking one names the worktree after the
/// branch Linear suggests for it. A project with no team offers only the name. The name stays
/// editable — the issue is linked through the branch name, so a name that no
/// longer carries the identifier is a worktree Linear will not find, but that
/// is the user's call to make.
struct NameWorktree {
    name: Entity<InputField>,
    /// The project's worktree directory, shown so that the layout Bench
    /// imposes is visible before the worktree is made.
    directory: PathBuf,
    /// Absent when Linear is not connected or the project has no team, and the
    /// modal is just the name.
    issue_search: Option<IssueSearch>,
    linked: Option<Arc<Issue>>,
    confirm:
        Box<dyn Fn(SharedString, Option<SharedString>, Option<Arc<Issue>>, &mut Window, &mut App)>,
}

struct IssueSearch {
    linear: Entity<Linear>,
    /// Linear's id of the team the search is limited to.
    team: SharedString,
    field: Entity<InputField>,
    results: Vec<Arc<Issue>>,
    selected: usize,
    searching: bool,
    error: Option<SharedString>,
    _search: Task<()>,
    _subscription: gpui::Subscription,
}

/// How often, and for how long, a project that was just opened is asked for
/// its repository.
const REPOSITORY_RETRY: Duration = Duration::from_millis(100);
const REPOSITORY_ATTEMPTS: usize = 50;

/// How many issues the picker lists. It is a picker, not the panel: past a
/// handful, typing is quicker than scrolling.
const ISSUE_RESULTS: usize = 6;

/// How long typing has to pause before the picker searches.
const ISSUE_SEARCH_DEBOUNCE: Duration = Duration::from_millis(200);

impl NameWorktree {
    fn new(
        directory: PathBuf,
        team: Option<LinearTeam>,
        issue: Option<Arc<Issue>>,
        window: &mut Window,
        cx: &mut Context<Self>,
        confirm: impl Fn(SharedString, Option<SharedString>, Option<Arc<Issue>>, &mut Window, &mut App)
        + 'static,
    ) -> Self {
        let name = cx.new(|cx| InputField::new(window, cx, "Worktree name"));
        if let Some(issue) = &issue {
            name.read(cx)
                .editor()
                .clone()
                .set_text(&issue.branch_name, window, cx);
        }

        let issue_search = Linear::global(cx)
            .filter(|linear| linear.read(cx).is_connected())
            .zip(team)
            .map(|(linear, team)| {
                let field = cx.new(|cx| {
                    InputField::new(window, cx, &format!("Link a {} issue…", team.key))
                        .start_icon(IconName::MagnifyingGlass)
                });
                let modal = cx.entity().downgrade();
                let editor = field.read(cx).editor().clone();
                let subscription = editor.subscribe(
                    Box::new(move |event, _window, cx| {
                        if event == ui_input::ErasedEditorEvent::BufferEdited {
                            modal
                                .update(cx, |modal, cx| modal.search_issues(true, cx))
                                .ok();
                        }
                    }),
                    window,
                    cx,
                );
                IssueSearch {
                    linear,
                    team: team.id.into(),
                    field,
                    results: Vec::new(),
                    selected: 0,
                    searching: false,
                    error: None,
                    _search: Task::ready(()),
                    _subscription: subscription,
                }
            });

        let mut this = Self {
            name,
            directory,
            issue_search,
            linked: issue,
            confirm: Box::new(confirm),
        };
        if this.linked.is_none() {
            this.search_issues(false, cx);
        }
        this
    }

    /// Asks Linear for issues matching the search box. Empty, that is your own
    /// unfinished issues, so the likeliest ones are there before anything is
    /// typed.
    fn search_issues(&mut self, debounce: bool, cx: &mut Context<Self>) {
        let Some(search) = &mut self.issue_search else {
            return;
        };
        let query = search.field.read(cx).text(cx);
        search.searching = true;
        search._search = cx.spawn(async move |this, cx| {
            if debounce {
                cx.background_executor().timer(ISSUE_SEARCH_DEBOUNCE).await;
            }
            let Ok(found) = this.update(cx, |this, cx| {
                this.issue_search.as_ref().map(|search| {
                    search
                        .linear
                        .read(cx)
                        .search(&query, Some(&search.team), cx)
                })
            }) else {
                return;
            };
            let Some(found) = found else {
                return;
            };
            let found = found.await;
            this.update(cx, |this, cx| {
                let Some(search) = &mut this.issue_search else {
                    return;
                };
                search.searching = false;
                search.selected = 0;
                match found {
                    Ok(mut issues) => {
                        issues.truncate(ISSUE_RESULTS);
                        search.results = issues;
                        search.error = None;
                    }
                    Err(error) => {
                        search.results.clear();
                        search.error = Some(format!("{error:#}").into());
                    }
                }
                cx.notify();
            })
            .ok();
        });
        cx.notify();
    }

    /// Links the worktree to `issue` and names it after the issue's branch,
    /// then moves on to the name, which is the one thing left to confirm.
    fn link(&mut self, issue: Arc<Issue>, window: &mut Window, cx: &mut Context<Self>) {
        let editor = self.name.read(cx).editor().clone();
        editor.set_text(&issue.branch_name, window, cx);
        self.linked = Some(issue);
        window.focus(&editor.focus_handle(cx), cx);
        cx.notify();
    }

    fn unlink(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.linked = None;
        if let Some(search) = &self.issue_search {
            window.focus(&search.field.focus_handle(cx), cx);
        }
        cx.notify();
    }

    /// Whether the issue search is where the keyboard is, which is when Enter
    /// and the arrow keys are about its results rather than the name.
    fn searching_issues(&self, window: &Window, cx: &App) -> bool {
        self.linked.is_none()
            && self
                .issue_search
                .as_ref()
                .is_some_and(|search| search.field.focus_handle(cx).contains_focused(window, cx))
    }

    fn confirm(&mut self, _: &menu::Confirm, window: &mut Window, cx: &mut Context<Self>) {
        if self.searching_issues(window, cx) {
            let selected = self
                .issue_search
                .as_ref()
                .and_then(|search| search.results.get(search.selected).cloned());
            if let Some(issue) = selected {
                self.link(issue, window, cx);
            }
            return;
        }

        let typed = self.name.read(cx).text(cx).trim().to_owned();
        let (name, description) = if is_branch_name(&typed) {
            (typed, None)
        } else {
            (name_from_description(&typed), Some(typed.into()))
        };
        // Nothing to do with a name git would refuse but wait for a better one.
        if !is_branch_name(&name) {
            return;
        }
        (self.confirm)(name.into(), description, self.linked.clone(), window, cx);
        cx.emit(DismissEvent);
    }

    fn cancel(&mut self, _: &menu::Cancel, _window: &mut Window, cx: &mut Context<Self>) {
        cx.emit(DismissEvent);
    }

    fn select_next(&mut self, _: &menu::SelectNext, window: &mut Window, cx: &mut Context<Self>) {
        self.move_selection(1, window, cx);
    }

    fn select_previous(
        &mut self,
        _: &menu::SelectPrevious,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.move_selection(-1, window, cx);
    }

    fn move_selection(&mut self, by: isize, window: &mut Window, cx: &mut Context<Self>) {
        if !self.searching_issues(window, cx) {
            cx.propagate();
            return;
        }
        let Some(search) = &mut self.issue_search else {
            return;
        };
        let count = search.results.len();
        if count == 0 {
            return;
        }
        search.selected = (search.selected as isize + by).rem_euclid(count as isize) as usize;
        cx.notify();
    }

    fn render_linked(&self, issue: &Issue, cx: &mut Context<Self>) -> impl IntoElement {
        h_flex()
            .w_full()
            .min_w_0()
            .gap_1p5()
            .px_2()
            .py_1()
            .rounded_md()
            .border_1()
            .border_color(cx.theme().colors().border_variant)
            .child(render_issue_state(issue))
            .child(
                Label::new(issue.identifier.clone())
                    .size(LabelSize::Small)
                    .color(Color::Muted),
            )
            .child(
                div().flex_1().min_w_0().child(
                    Label::new(issue.title.clone())
                        .size(LabelSize::Small)
                        .single_line()
                        .truncate(),
                ),
            )
            .child(
                IconButton::new("unlink-issue", IconName::Close)
                    .icon_size(IconSize::Small)
                    .tooltip(Tooltip::text("Unlink Issue"))
                    .on_click(cx.listener(|this, _, window, cx| this.unlink(window, cx))),
            )
    }

    fn render_search(&self, search: &IssueSearch, cx: &mut Context<Self>) -> impl IntoElement {
        let status = if let Some(error) = &search.error {
            Some(Label::new(error.clone()).color(Color::Error))
        } else if search.results.is_empty() {
            Some(
                Label::new(if search.searching {
                    "Searching…"
                } else {
                    "No issues found"
                })
                .color(Color::Muted),
            )
        } else {
            None
        };

        v_flex()
            .gap_1()
            .child(search.field.clone())
            .children(status.map(|status| div().px_2().child(status.size(LabelSize::Small))))
            .children(search.results.iter().enumerate().map(|(index, issue)| {
                let chosen = issue.clone();
                ListItem::new(("issue-result", index))
                    .spacing(ListItemSpacing::Sparse)
                    .toggle_state(index == search.selected)
                    .start_slot(render_issue_state(issue))
                    .child(
                        h_flex()
                            .min_w_0()
                            .gap_1p5()
                            .child(
                                Label::new(issue.identifier.clone())
                                    .size(LabelSize::Small)
                                    .color(Color::Muted),
                            )
                            .child(
                                Label::new(issue.title.clone())
                                    .size(LabelSize::Small)
                                    .single_line()
                                    .truncate(),
                            ),
                    )
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.link(chosen.clone(), window, cx);
                    }))
            }))
    }
}

impl Focusable for NameWorktree {
    /// Where the modal opens: on the issue search when there is an issue to
    /// pick, otherwise on the name.
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        match &self.issue_search {
            Some(search) if self.linked.is_none() => search.field.focus_handle(cx),
            _ => self.name.focus_handle(cx),
        }
    }
}

impl EventEmitter<DismissEvent> for NameWorktree {}

impl ModalView for NameWorktree {}

impl Render for NameWorktree {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let issue_section = match (&self.linked, &self.issue_search) {
            (Some(issue), _) => Some(self.render_linked(issue, cx).into_any_element()),
            (None, Some(search)) => Some(self.render_search(search, cx).into_any_element()),
            (None, None) => None,
        };
        v_flex()
            .key_context("NameWorktree")
            .on_action(cx.listener(Self::confirm))
            .on_action(cx.listener(Self::cancel))
            .on_action(cx.listener(Self::select_next))
            .on_action(cx.listener(Self::select_previous))
            .elevation_3(cx)
            .w(rems(34.))
            .p_3()
            .gap_2()
            .child(Label::new("New Worktree"))
            .children(issue_section)
            .child(self.name.clone())
            .child(
                Label::new(format!("{}/<name>", self.directory.display()))
                    .size(LabelSize::XSmall)
                    .color(Color::Muted),
            )
    }
}

/// Asks for the title a worktree's card leads with. What it is given is stored
/// as it is, empty included: an empty title is one the issue's title is not
/// put back into, and the card shows the worktree's name.
struct EditTitle {
    root: PathBuf,
    title: Entity<InputField>,
}

impl EditTitle {
    fn new(root: PathBuf, title: &str, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let field = cx.new(|cx| InputField::new(window, cx, "Title"));
        field.read(cx).editor().clone().set_text(title, window, cx);
        Self { root, title: field }
    }

    fn confirm(&mut self, _: &menu::Confirm, _window: &mut Window, cx: &mut Context<Self>) {
        let title = self.title.read(cx).text(cx).trim().to_owned();
        let root = self.root.clone();
        WorktreeMetadataStore::global(cx).update(cx, |store, cx| {
            store.update(&root, |metadata| metadata.title = Some(title), cx);
        });
        cx.emit(DismissEvent);
    }

    fn cancel(&mut self, _: &menu::Cancel, _window: &mut Window, cx: &mut Context<Self>) {
        cx.emit(DismissEvent);
    }
}

impl Focusable for EditTitle {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.title.focus_handle(cx)
    }
}

impl EventEmitter<DismissEvent> for EditTitle {}

impl ModalView for EditTitle {}

impl Render for EditTitle {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .key_context("EditWorktreeTitle")
            .on_action(cx.listener(Self::confirm))
            .on_action(cx.listener(Self::cancel))
            .elevation_3(cx)
            .w(rems(34.))
            .p_3()
            .gap_2()
            .child(Label::new("Worktree Title"))
            .child(self.title.clone())
            .child(
                Label::new("Leave it empty to show the worktree's name instead.")
                    .size(LabelSize::XSmall)
                    .color(Color::Muted),
            )
    }
}

/// Asks whether to delete a worktree, and whether to close its Linear issue
/// along with it.
///
/// Answered through `answer`: sending `true` or `false` is a yes, with or
/// without closing the issue. Any other way out drops the sender, which is a
/// no.
struct DeleteWorktree {
    name: SharedString,
    detail: String,
    /// What deleting discards for good, from [`uncommitted_work`].
    uncommitted: Option<String>,
    /// The worktree's issue, when it is one still open and there is a Linear
    /// to close it in.
    issue: Option<Arc<Issue>>,
    close_issue: bool,
    answer: Option<futures::channel::oneshot::Sender<bool>>,
    focus_handle: FocusHandle,
}

impl DeleteWorktree {
    fn new(
        name: SharedString,
        detail: String,
        uncommitted: Option<String>,
        issue: Option<Arc<Issue>>,
        answer: futures::channel::oneshot::Sender<bool>,
        cx: &mut Context<Self>,
    ) -> Self {
        Self {
            name,
            detail,
            uncommitted,
            issue,
            // Deleting the worktree is usually the end of the work, and an
            // issue left open after it is one nobody will come back to.
            close_issue: true,
            answer: Some(answer),
            focus_handle: cx.focus_handle(),
        }
    }

    fn confirm(&mut self, _: &menu::Confirm, _window: &mut Window, cx: &mut Context<Self>) {
        if let Some(answer) = self.answer.take() {
            answer.send(self.issue.is_some() && self.close_issue).ok();
        }
        cx.emit(DismissEvent);
    }

    fn cancel(&mut self, _: &menu::Cancel, _window: &mut Window, cx: &mut Context<Self>) {
        cx.emit(DismissEvent);
    }
}

impl Focusable for DeleteWorktree {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl EventEmitter<DismissEvent> for DeleteWorktree {}

impl ModalView for DeleteWorktree {}

impl Render for DeleteWorktree {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let close_issue = self.close_issue;
        v_flex()
            .key_context("DeleteWorktree")
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(Self::confirm))
            .on_action(cx.listener(Self::cancel))
            .elevation_3(cx)
            .w(rems(34.))
            .p_3()
            .gap_2()
            .child(Label::new(format!("Delete the worktree “{}”?", self.name)))
            .child(
                Label::new(self.detail.clone())
                    .size(LabelSize::Small)
                    .color(Color::Muted),
            )
            .children(self.uncommitted.as_ref().map(|uncommitted| {
                Label::new(uncommitted.clone())
                    .size(LabelSize::Small)
                    .color(Color::Warning)
            }))
            .children(self.issue.as_ref().map(|issue| {
                h_flex()
                    .gap_2()
                    .child(
                        Checkbox::new(
                            "close-issue",
                            if close_issue {
                                ToggleState::Selected
                            } else {
                                ToggleState::Unselected
                            },
                        )
                        .on_click(cx.listener(
                            |this, state: &ToggleState, _, cx| {
                                this.close_issue = state.selected();
                                cx.notify();
                            },
                        )),
                    )
                    .child(
                        Label::new(format!("Close {} in Linear", issue.identifier))
                            .size(LabelSize::Small),
                    )
                    .child(
                        div().flex_1().min_w_0().child(
                            Label::new(issue.title.clone())
                                .size(LabelSize::Small)
                                .color(Color::Muted)
                                .single_line()
                                .truncate(),
                        ),
                    )
            }))
            .child(
                h_flex()
                    .justify_end()
                    .gap_1()
                    .child(Button::new("cancel-delete", "Cancel").on_click(
                        cx.listener(|this, _, window, cx| this.cancel(&menu::Cancel, window, cx)),
                    ))
                    .child(
                        Button::new("confirm-delete", "Delete")
                            .style(ButtonStyle::Tinted(TintColor::Error))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.confirm(&menu::Confirm, window, cx)
                            })),
                    ),
            )
    }
}

/// A project a worktree can be made in, for [`ChooseProject`].
struct ProjectTarget {
    name: SharedString,
    icon: IconName,
    /// A workspace showing the project and its repository, which only an open
    /// project has; see [`WorktreePanel::add_worktree_to_closed_project`] for
    /// the rest.
    open: Option<(Entity<Workspace>, Entity<Repository>)>,
    key: ProjectGroupKey,
}

/// Asks which project a worktree for a Linear issue goes in. An issue does
/// not say which repository its work happens in, and a window can hold
/// several.
struct ChooseProject {
    issue: Arc<Issue>,
    targets: Vec<ProjectTarget>,
    selected: usize,
    focus_handle: FocusHandle,
    choose: Box<dyn Fn(ProjectTarget, &mut Window, &mut App)>,
}

impl ChooseProject {
    fn new(
        targets: Vec<ProjectTarget>,
        issue: Arc<Issue>,
        cx: &mut Context<Self>,
        choose: impl Fn(ProjectTarget, &mut Window, &mut App) + 'static,
    ) -> Self {
        Self {
            issue,
            targets,
            selected: 0,
            focus_handle: cx.focus_handle(),
            choose: Box::new(choose),
        }
    }

    fn choose_index(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        if index >= self.targets.len() {
            return;
        }
        let target = self.targets.remove(index);
        cx.emit(DismissEvent);
        (self.choose)(target, window, cx);
    }

    fn confirm(&mut self, _: &menu::Confirm, window: &mut Window, cx: &mut Context<Self>) {
        self.choose_index(self.selected, window, cx);
    }

    fn cancel(&mut self, _: &menu::Cancel, _window: &mut Window, cx: &mut Context<Self>) {
        cx.emit(DismissEvent);
    }

    fn select_next(&mut self, _: &menu::SelectNext, _window: &mut Window, cx: &mut Context<Self>) {
        self.selected = (self.selected + 1) % self.targets.len().max(1);
        cx.notify();
    }

    fn select_previous(
        &mut self,
        _: &menu::SelectPrevious,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let count = self.targets.len().max(1);
        self.selected = (self.selected + count - 1) % count;
        cx.notify();
    }
}

impl Focusable for ChooseProject {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl EventEmitter<DismissEvent> for ChooseProject {}

impl ModalView for ChooseProject {}

impl Render for ChooseProject {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .key_context("ChooseProject")
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(Self::confirm))
            .on_action(cx.listener(Self::cancel))
            .on_action(cx.listener(Self::select_next))
            .on_action(cx.listener(Self::select_previous))
            .elevation_3(cx)
            .w(rems(34.))
            .p_3()
            .gap_2()
            .child(Label::new(format!(
                "Create a worktree for {} in…",
                self.issue.identifier
            )))
            .children(self.targets.iter().enumerate().map(|(index, target)| {
                ListItem::new(("project-target", index))
                    .spacing(ListItemSpacing::Sparse)
                    .toggle_state(index == self.selected)
                    .start_slot(
                        Icon::new(target.icon)
                            .size(IconSize::Small)
                            .color(Color::Muted),
                    )
                    .child(Label::new(target.name.clone()).single_line().truncate())
                    // The same project is often both a local checkout and one
                    // on an SSH host, under the same name.
                    .when_some(target.key.host(), |this, host| {
                        this.end_slot(
                            h_flex()
                                .gap_1()
                                .child(
                                    Icon::new(IconName::Server)
                                        .size(IconSize::XSmall)
                                        .color(Color::Muted),
                                )
                                .child(
                                    Label::new(host.display_name())
                                        .size(LabelSize::Small)
                                        .color(Color::Muted),
                                ),
                        )
                    })
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.choose_index(index, window, cx);
                    }))
            }))
    }
}

/// What the window shows while a worktree opens; see
/// [`WorktreePanel::open_worktree`]. It is a modal so that it holds the
/// keyboard: what you type while a worktree opens must not go to the one you
/// are leaving.
struct OpeningWorktree {
    name: SharedString,
    focus_handle: FocusHandle,
}

impl OpeningWorktree {
    fn new(name: SharedString, cx: &mut Context<Self>) -> Self {
        Self {
            name,
            focus_handle: cx.focus_handle(),
        }
    }

    fn cancel(&mut self, _: &menu::Cancel, _window: &mut Window, cx: &mut Context<Self>) {
        cx.emit(DismissEvent);
    }
}

impl Focusable for OpeningWorktree {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl EventEmitter<DismissEvent> for OpeningWorktree {}

impl ModalView for OpeningWorktree {}

impl Render for OpeningWorktree {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        h_flex()
            .key_context("OpeningWorktree")
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(Self::cancel))
            .elevation_3(cx)
            .w(rems(34.))
            .p_3()
            .gap_2()
            .child(
                Icon::new(IconName::LoadCircle)
                    .size(IconSize::Small)
                    .color(Color::Muted)
                    .with_rotate_animation(2),
            )
            .child(
                v_flex()
                    .min_w_0()
                    .child(
                        Label::new(format!("Opening {}…", self.name))
                            .single_line()
                            .truncate(),
                    )
                    .child(
                        Label::new("The worktree shows here once it has loaded.")
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                    ),
            )
    }
}

/// Where a new worktree goes and what it checks out: a directory named after it
/// under the project's worktree directory, on a new branch of the same name off
/// whatever the repository has checked out.
fn new_worktree(key: &ProjectGroupKey, home: &Path, name: &str) -> (PathBuf, CreateWorktreeTarget) {
    (
        worktrees_directory(key, home).join(worktree_directory_name(name)),
        CreateWorktreeTarget::NewBranch {
            branch_name: name.to_owned(),
            base_sha: None,
        },
    )
}

/// The directory a worktree of this name lives in.
///
/// A branch name carries its own hierarchy — `feature/foo` is one name with a
/// prefix, not a path — and a directory of that name would put the worktree a
/// level below every other one of the project's, in a directory named after a
/// prefix it shares with others. The branch keeps the name it was given; the
/// directory flattens it, so every worktree of a project stays one directory
/// deep and is still named after its branch.
fn worktree_directory_name(name: &str) -> String {
    name.replace('/', "-")
}

/// Whether git will take this as a branch name, by the rules of
/// `git check-ref-format --branch`.
///
/// All of them, because what is not a branch name is taken as a description
/// and a name is made from it; see [`name_from_description`]. `/` is allowed —
/// it is what makes `feature/foo` one name — but not at either end, and not
/// doubled, which are the forms git rejects.
fn is_branch_name(name: &str) -> bool {
    !name.is_empty()
        && name != "@"
        && !name.starts_with('-')
        && !name.ends_with('.')
        && !name.contains("..")
        && !name.contains("@{")
        && !name.chars().any(|character| {
            character.is_ascii_control()
                || matches!(character, ' ' | '~' | '^' | ':' | '?' | '*' | '[' | '\\')
        })
        && name.split('/').all(|component| {
            !component.is_empty() && !component.starts_with('.') && !component.ends_with(".lock")
        })
}

/// How long a name made from a description may be. A description can be a
/// sentence, and the name is also a directory, which a filesystem limits.
const DESCRIBED_NAME_LENGTH: usize = 60;

/// The name of a worktree that was described rather than named: the
/// description's words, in lowercase, joined by hyphens.
///
/// Empty when the description has no letters or digits to make a name of.
fn name_from_description(description: &str) -> String {
    let mut name = String::new();
    let words = description
        .split(|character: char| !character.is_alphanumeric())
        .filter(|word| !word.is_empty());
    for word in words {
        let word = word.to_lowercase();
        let length = name.chars().count() + word.chars().count() + 1;
        if !name.is_empty() && length > DESCRIBED_NAME_LENGTH {
            break;
        }
        if !name.is_empty() {
            name.push('-');
        }
        name.extend(word.chars().take(DESCRIBED_NAME_LENGTH));
    }
    name
}

/// Where Bench keeps one project's worktrees: `~/bench/<project>`, in the home
/// directory of the host the project is on.
///
/// One fixed place, rather than beside the repository as git defaults to and as
/// `git.worktree_directory` configures. A project's worktrees are then a
/// directory listing rather than a search, they are all in one place whatever
/// the repository's own path is, and a repository directory stays a checkout
/// instead of becoming a container of checkouts.
fn worktrees_directory(key: &ProjectGroupKey, home: &Path) -> PathBuf {
    let project = project_root(key)
        .as_deref()
        .and_then(directory_name)
        .unwrap_or_else(|| "project".into());
    home.join(WORKTREES_DIRECTORY).join(project.as_str())
}

/// The home directory of the host `workspace`'s project is on, which is where
/// its new worktrees go; see [`worktrees_directory`].
fn worktrees_home(workspace: &Entity<Workspace>, cx: &App) -> Option<PathBuf> {
    match workspace.read(cx).project().read(cx).remote_client() {
        Some(remote_client) => remote_client.read(cx).home_dir().map(PathBuf::from),
        None => Some(home_dir().clone()),
    }
}

/// Why [`worktrees_home`] came back empty. On a remote project it is nearly
/// always that the connection is down, since the host's home directory is
/// what the connection found when it was made.
fn no_worktrees_home_message(workspace: &Entity<Workspace>, cx: &App) -> String {
    match workspace.read(cx).project().read(cx).remote_client() {
        Some(remote_client) => format!(
            "Bench is not connected to {}, so it cannot make a worktree there. Reconnect and try again.",
            remote_client.read(cx).connection_options().display_name()
        ),
        None => "Could not find the home directory to put the worktree in.".to_string(),
    }
}

/// Opens `root` as a workspace of project group `key`, connecting to the
/// group's host first when it is a remote one.
fn find_or_create_workspace_in_group(
    multi_workspace: &mut MultiWorkspace,
    root: PathBuf,
    key: ProjectGroupKey,
    open_mode: OpenMode,
    window: &mut Window,
    cx: &mut Context<MultiWorkspace>,
) -> Task<anyhow::Result<Entity<Workspace>>> {
    let host = key.host();
    let connect_from = multi_workspace.workspace().clone();
    multi_workspace.find_or_create_workspace(
        PathList::new(&[root]),
        host,
        Some(key),
        move |options, window, cx| {
            remote_connection::connect_with_modal(&connect_from, options, window, cx)
        },
        None,
        open_mode,
        None,
        window,
        cx,
    )
}

/// The directory under `$HOME` that every project's worktrees go in.
const WORKTREES_DIRECTORY: &str = "bench";

/// The repository a project group's new worktrees are made in: the one behind
/// an open workspace of the group, preferring the one rooted where the group
/// itself is.
fn group_repository(
    key: &ProjectGroupKey,
    open_worktrees: &[OpenWorktree],
    cx: &App,
) -> Option<Entity<Repository>> {
    let anchor = project_root(key);
    let repositories: Vec<Entity<Repository>> = open_worktrees
        .iter()
        .filter_map(|open| workspace_repository(open, cx))
        .collect();
    repositories
        .iter()
        .find(|repository| anchor.is_some() && repository_anchor(repository, cx) == anchor)
        .or_else(|| repositories.first())
        .cloned()
}

/// Drops the worktrees that live inside a worktree of another project.
///
/// A project that keeps clones of other repositories inside it — a
/// `repos/` folder listed in a manifest — gets a copy of each clone inside
/// every one of its worktrees, and each copy is a git worktree of that clone.
/// Once the clone is a project of its own, every one of those copies is in
/// its worktree list, all named after the folder they sit in. They are part
/// of the worktree that holds them, not worktrees to switch to, so they are
/// not rows.
///
/// Only when the checkout directly holding it is another *project's*: a
/// repository that keeps its worktrees inside its own checkout, such as
/// `.worktrees/`, lists them as usual. The repository's own checkout and anything the window has open stay
/// listed, as they do for the settings.
fn hide_worktrees_inside_other_checkouts(rows: &mut [RepositoryRow]) {
    let checkouts: Vec<(usize, PathBuf)> = rows
        .iter()
        .enumerate()
        .flat_map(|(project, row)| {
            row.worktrees
                .iter()
                .filter_map(move |worktree| Some((project, worktree.root.clone()?)))
        })
        .collect();
    for (project, row) in rows.iter_mut().enumerate() {
        row.worktrees.retain(|worktree| {
            let Some(root) = worktree.root.as_deref() else {
                return true;
            };
            // The checkout it is directly inside. A clone inside a project
            // can keep worktrees in its own checkout too, and those are inside
            // the outer project's checkout as well; the nearest one decides.
            let holder = checkouts
                .iter()
                .filter(|(_, checkout)| root != checkout && root.starts_with(checkout))
                .max_by_key(|(_, checkout)| checkout.components().count());
            worktree.is_main
                || worktree.workspace.is_some()
                || holder.is_none_or(|(holder, _)| *holder == project)
        });
    }
}

/// A worktree of another repository that lives inside a worktree being
/// deleted: a clone under `repos/`, checked out for this worktree.
#[derive(Clone, Debug)]
struct NestedWorktree {
    path: PathBuf,
    /// The `.git` directory of the repository it is a worktree of.
    common_dir: PathBuf,
}

impl NestedWorktree {
    /// How the prompts name it: its path inside the worktree, which is what
    /// tells two clones apart.
    fn label(&self, root: &Path) -> String {
        self.path
            .strip_prefix(root)
            .unwrap_or(&self.path)
            .to_string_lossy()
            .into_owned()
    }
}

/// How deep below a worktree nested repositories are looked for. `repos/x`
/// is two; a little more covers layouts that group them further.
const NESTED_DEPTH: usize = 3;

/// Directories never worth descending into when looking for nested
/// repositories: they are large, and what is in them is built or fetched, not
/// checked out.
const SKIPPED_DIRECTORIES: &[&str] = &[
    ".git",
    "node_modules",
    "target",
    "build",
    "dist",
    ".dart_tool",
    "Pods",
    ".gradle",
];

/// What is checked out inside a worktree being deleted.
#[derive(Clone, Debug, Default)]
struct NestedWorktrees {
    linked: Vec<NestedWorktree>,
    /// Checkouts their repository no longer has, which git refuses to remove,
    /// forced or not. They are only files in the outer worktree now, and go
    /// with it.
    orphaned: Vec<PathBuf>,
}

/// What a directory's `.git` file makes it.
enum Checkout {
    /// Not a linked worktree at all.
    Unlinked,
    /// A worktree of the repository whose `.git` directory this is.
    Linked(PathBuf),
    Orphaned,
}

/// The linked worktrees of other repositories inside `root`.
///
/// A linked worktree is a directory whose `.git` is a file pointing at
/// `<repository>/.git/worktrees/<name>`; a clone of its own has a `.git`
/// directory and is left alone, since deleting it is deleting the clone.
/// The search stops at each one it finds — what is inside a nested repository
/// is that repository's business — and does not go deep, because a worktree
/// can hold hundreds of thousands of files.
async fn nested_worktrees(fs: Arc<dyn Fs>, root: PathBuf) -> NestedWorktrees {
    use futures::StreamExt as _;

    let mut found = NestedWorktrees::default();
    let mut level = vec![root];
    for _ in 0..NESTED_DEPTH {
        let mut next = Vec::new();
        for directory in level {
            let Ok(mut children) = fs.read_dir(&directory).await else {
                continue;
            };
            while let Some(child) = children.next().await {
                let Ok(child) = child else {
                    continue;
                };
                let skipped = child
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| SKIPPED_DIRECTORIES.contains(&name));
                if skipped || !fs.is_dir(&child).await {
                    continue;
                }
                match linked_checkout(fs.as_ref(), &child).await {
                    Checkout::Linked(common_dir) => found.linked.push(NestedWorktree {
                        path: child,
                        common_dir,
                    }),
                    Checkout::Orphaned => found.orphaned.push(child),
                    Checkout::Unlinked => {
                        if !fs.is_dir(&child.join(".git")).await {
                            next.push(child);
                        }
                    }
                }
            }
        }
        level = next;
    }
    found.linked.sort_by(|a, b| a.path.cmp(&b.path));
    found.orphaned.sort();
    found
}

/// What `directory` is, from its `.git` file: `gitdir:
/// <repository>/.git/worktrees/<name>`, whose `commondir` names the
/// repository's `.git`.
async fn linked_checkout(fs: &dyn Fs, directory: &Path) -> Checkout {
    let Ok(dot_git) = fs.load(&directory.join(".git")).await else {
        return Checkout::Unlinked;
    };
    let Some(gitdir) = dot_git.strip_prefix("gitdir:") else {
        return Checkout::Unlinked;
    };
    let gitdir = PathBuf::from(gitdir.trim());
    let gitdir = if gitdir.is_relative() {
        directory.join(gitdir)
    } else {
        gitdir
    };
    // A checkout whose git directory is gone — pruned, or removed by hand —
    // is no longer a worktree of anything. Neither is one whose git directory
    // belongs to someone else: git reuses a pruned `<name>` for the next
    // worktree, and leaves the old checkout's `.git` pointing at it.
    if !fs.is_dir(&gitdir).await || !gitdir_belongs_to(fs, &gitdir, directory).await {
        return Checkout::Orphaned;
    }
    match fs.load(&gitdir.join("commondir")).await {
        Ok(common_dir) => {
            let common_dir = PathBuf::from(common_dir.trim());
            Checkout::Linked(if common_dir.is_relative() {
                normalize(&gitdir.join(common_dir))
            } else {
                common_dir
            })
        }
        // `<repository>/.git/worktrees/<name>` is two levels below it.
        Err(_) => match gitdir.parent().and_then(Path::parent) {
            Some(common_dir) => Checkout::Linked(common_dir.to_path_buf()),
            None => Checkout::Orphaned,
        },
    }
}

/// Whether the `gitdir` file in a worktree's git directory, which names the
/// checkout that owns it, names `directory`.
async fn gitdir_belongs_to(fs: &dyn Fs, gitdir: &Path, directory: &Path) -> bool {
    let Ok(owner) = fs.load(&gitdir.join("gitdir")).await else {
        return false;
    };
    let owner = PathBuf::from(owner.trim());
    let owner = if owner.is_relative() {
        normalize(&gitdir.join(owner))
    } else {
        owner
    };
    let dot_git = directory.join(".git");
    // Git writes the path it was given, which a symlink can make differ from
    // the one found by walking down from the worktree.
    owner == dot_git
        || matches!(
            (fs.canonicalize(&owner).await, fs.canonicalize(&dot_git).await),
            (Ok(owner), Ok(dot_git)) if owner == dot_git
        )
}

/// `a/b/../c` as `a/c`, without asking the filesystem: git writes
/// `commondir` relative to the worktree's own git directory.
fn normalize(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::ParentDir => {
                normalized.pop();
            }
            std::path::Component::CurDir => {}
            component => normalized.push(component),
        }
    }
    normalized
}

/// Removes a nested worktree through the repository it belongs to, the way
/// `git worktree remove` in that repository would.
async fn remove_nested(
    fs: &Arc<dyn Fs>,
    git: Option<&Path>,
    nested: &NestedWorktree,
    force: bool,
) -> anyhow::Result<()> {
    let repository = fs.open_repo(&nested.common_dir, git)?;
    repository.remove_worktree(nested.path.clone(), force).await
}

/// How many uncommitted files the question about deleting names before
/// counting the rest: it is a dialog, not a report.
const LISTED_UNCOMMITTED_FILES: usize = 20;

/// The files in `checkout` git would refuse to delete without `--force`.
async fn uncommitted_files(
    fs: &Arc<dyn Fs>,
    git: Option<&Path>,
    checkout: &Path,
) -> anyhow::Result<Vec<PathBuf>> {
    let repository = fs.open_repo(&checkout.join(".git"), git)?;
    let status = repository
        .status(&[RepoPath::from_rel_path(RelPath::empty())])
        .await?;
    Ok(status
        .entries
        .iter()
        .filter(|(_, status)| !status.is_ignored())
        .map(|(path, _)| checkout.join(path.as_std_path()))
        .collect())
}

/// What deleting `root` throws away that no commit holds, for the question
/// that asks: once it is answered nothing else stops the deletion. `None` when
/// there is nothing to warn about.
async fn uncommitted_work(
    fs: Arc<dyn Fs>,
    git: Option<PathBuf>,
    root: PathBuf,
    nested: NestedWorktrees,
) -> Option<String> {
    let mut files = Vec::new();
    let mut unchecked: Vec<String> = nested
        .orphaned
        .iter()
        .map(|path| {
            path.strip_prefix(&root)
                .unwrap_or(path)
                .display()
                .to_string()
        })
        .collect();
    match uncommitted_files(&fs, git.as_deref(), &root).await {
        // To the outer repository the nested ones can be untracked files, but
        // what matters is what is in them, which they answer for themselves.
        Ok(outer) => files.extend(outer.into_iter().filter(|file| {
            !nested
                .linked
                .iter()
                .any(|nested| file.starts_with(&nested.path))
                && !nested
                    .orphaned
                    .iter()
                    .any(|orphaned| file.starts_with(orphaned))
        })),
        Err(error) => {
            log::warn!("checking {} for changes: {error:#}", root.display());
            unchecked.insert(0, "the worktree itself".to_string());
        }
    }
    for nested in &nested.linked {
        match uncommitted_files(&fs, git.as_deref(), &nested.path).await {
            Ok(nested) => files.extend(nested),
            Err(error) => {
                log::warn!("checking {} for changes: {error:#}", nested.path.display());
                unchecked.push(nested.label(&root));
            }
        }
    }
    files.sort();

    let mut warning = Vec::new();
    if !files.is_empty() {
        warning.push("Not committed, and deleted with it:".to_string());
        warning.extend(files.iter().take(LISTED_UNCOMMITTED_FILES).map(|file| {
            file.strip_prefix(&root)
                .unwrap_or(file)
                .display()
                .to_string()
        }));
        if files.len() > LISTED_UNCOMMITTED_FILES {
            let rest = files.len() - LISTED_UNCOMMITTED_FILES;
            warning.push(format!("…and {rest} more"));
        }
    }
    if !unchecked.is_empty() {
        warning.push(format!(
            "Could not be checked for uncommitted files, and deleted with it: {}",
            unchecked.join(", ")
        ));
    }
    (!warning.is_empty()).then(|| warning.join("\n"))
}

/// Git's own reason for refusing, which is the part worth reading: the last
/// line that says something, without the "Git command failed" wrapping.
fn git_reason(error: &anyhow::Error) -> String {
    let message = format!("{error:#}");
    message
        .lines()
        .map(str::trim)
        .rfind(|line| !line.is_empty() && !line.starts_with("Git command failed"))
        .map(|line| line.trim_start_matches("fatal: ").to_owned())
        .unwrap_or(message)
}

/// Closes every workspace showing `root` or anything inside it. Resolves to
/// whether they all closed — one can stop to ask about unsaved changes.
///
/// A workspace whose project is the worktree itself — as a worktree is while
/// git has not yet told its project which repository it belongs to — is
/// closed along with its project. Keeping the project would reopen the very
/// worktree being deleted.
fn close_workspaces_inside(
    multi_workspace: &mut MultiWorkspace,
    root: &Path,
    window: &mut Window,
    cx: &mut Context<MultiWorkspace>,
) -> Task<anyhow::Result<bool>> {
    let doomed = workspaces_inside(multi_workspace, root, cx);
    if doomed.is_empty() {
        return Task::ready(Ok(true));
    }
    let own_project = doomed
        .iter()
        .any(|workspace| is_inside(&workspace.read(cx).project_group_key(cx), root));
    let intent = if own_project {
        RemovalIntent::CloseProject
    } else {
        RemovalIntent::KeepProject
    };
    multi_workspace.remove(doomed, intent, window, cx)
}

/// After `root` is deleted: closes whatever still shows it and removes any
/// project made of it. See [`WorktreePanel::delete_worktree`] for why there
/// can be any.
fn clear_deleted(
    multi_workspace: &mut MultiWorkspace,
    root: &Path,
    window: &mut Window,
    cx: &mut Context<MultiWorkspace>,
) {
    let leftovers = workspaces_inside(multi_workspace, root, cx);
    if !leftovers.is_empty() {
        log::info!(
            "closing {} workspace(s) still showing the deleted {}",
            leftovers.len(),
            root.display()
        );
        multi_workspace
            .remove(leftovers, RemovalIntent::CloseProject, window, cx)
            .detach_and_log_err(cx);
    }
    let groups: Vec<ProjectGroupKey> = multi_workspace
        .project_group_keys()
        .into_iter()
        .filter(|key| is_inside(key, root))
        .collect();
    for key in groups {
        log::info!(
            "removing the project made of the deleted {}",
            root.display()
        );
        multi_workspace
            .remove_project_group(&key, window, cx)
            .detach_and_log_err(cx);
    }
}

fn workspaces_inside(
    multi_workspace: &MultiWorkspace,
    root: &Path,
    cx: &App,
) -> Vec<Entity<Workspace>> {
    multi_workspace
        .workspaces()
        .filter(|workspace| {
            workspace_root(workspace, cx)
                .is_some_and(|workspace_root| workspace_root.starts_with(root))
        })
        .cloned()
        .collect()
}

/// Whether a project is made of `root` or of something inside it.
fn is_inside(key: &ProjectGroupKey, root: &Path) -> bool {
    let mut paths = key.path_list().ordered_paths().peekable();
    paths.peek().is_some() && paths.all(|path| path.starts_with(root))
}

/// The directory a project group stands for: the main worktree of the
/// repository it was keyed on. A group with several roots is named by the
/// first, which is the one the panel's worktree rows hang off.
fn project_root(key: &ProjectGroupKey) -> Option<PathBuf> {
    key.path_list().ordered_paths().next().cloned()
}

/// The name of the remote host a project is on, or `None` for this machine.
fn host_name(key: &ProjectGroupKey) -> Option<SharedString> {
    key.host().map(|host| host.display_name().into())
}

/// Whether a workspace is showing nothing at all, which is the state a window
/// opened without a folder starts in.
fn is_empty_workspace(workspace: &Entity<Workspace>, cx: &App) -> bool {
    workspace
        .read(cx)
        .project()
        .read(cx)
        .visible_worktrees(cx)
        .next()
        .is_none()
}

/// The worktrees of a repository nothing is open for, asked of git.
///
/// Every failure is one row's worth of missing detail rather than an error to
/// raise: a project can be a plain directory, or one whose repository has gone
/// away since it was added, and neither is something to interrupt the user
/// over. Logged, because a git that cannot be run at all is worth finding in a
/// log.
async fn worktrees_on_disk(fs: Arc<dyn Fs>, root: PathBuf) -> Vec<GitWorktree> {
    if discover_root_repo_common_dir(&root, fs.as_ref())
        .await
        .is_none()
    {
        return Vec::new();
    }

    let git = which::which("git").ok();
    let repository = match fs.open_repo(&root.join(".git"), git.as_deref()) {
        Ok(repository) => repository,
        Err(error) => {
            log::warn!("opening the repository at {}: {error:#}", root.display());
            return Vec::new();
        }
    };
    match repository.worktrees().await {
        Ok(worktrees) => worktrees,
        Err(error) => {
            log::warn!("listing the worktrees of {}: {error:#}", root.display());
            Vec::new()
        }
    }
}

/// [`worktrees_on_disk`] for a project on a remote host, asked with a
/// `git worktree list` over ssh, along with the host's home directory. Only
/// ssh hosts can be asked this way; the others are listed once they are open.
async fn worktrees_on_host(
    host: RemoteConnectionOptions,
    root: PathBuf,
) -> (Vec<GitWorktree>, Option<PathBuf>) {
    let RemoteConnectionOptions::Ssh(options) = host else {
        return (Vec::new(), None);
    };
    match list_worktrees_over_ssh(&options, &root).await {
        Ok(found) => found,
        Err(error) => {
            log::warn!(
                "listing the worktrees of {} on {}: {error:#}",
                root.display(),
                options.connection_string()
            );
            (Vec::new(), None)
        }
    }
}

async fn list_worktrees_over_ssh(
    options: &SshConnectionOptions,
    root: &Path,
) -> anyhow::Result<(Vec<GitWorktree>, Option<PathBuf>)> {
    let root = root
        .to_str()
        .with_context(|| format!("{} is not valid UTF-8", root.display()))?;
    let root = ShellKind::Posix
        .try_quote(root)
        .context("quoting the project path")?;
    let mut command = util::command::new_command("ssh");
    command
        .kill_on_drop(true)
        .stdin(util::command::Stdio::null())
        .args(options.additional_args_for_scp())
        // Nobody is at a terminal to answer a password or host key prompt;
        // a host that needs one is listed once it is open instead.
        .args(["-o", "BatchMode=yes"])
        .args(["-o", "ConnectTimeout=10"]);
    if let Some(port) = options.port {
        command.args(["-p", &port.to_string()]);
    }
    let output = command
        .args(options.ssh_destination_args())
        .arg(format!(
            "printf '%s\\n' \"$HOME\" && git -C {root} worktree list --porcelain"
        ))
        .output()
        .await?;
    anyhow::ensure!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let (home, listing) = stdout.split_once('\n').unwrap_or((&stdout, ""));
    let home = (!home.is_empty()).then(|| PathBuf::from(home));
    // Git lists the main worktree first.
    let main = listing
        .lines()
        .next()
        .and_then(|line| line.strip_prefix("worktree "))
        .map(PathBuf::from);
    Ok((
        git::repository::parse_worktrees_from_str(listing, main.as_deref()),
        home,
    ))
}

/// What git says about a worktree, from one `git status`: its changes, its
/// branch against its upstream, and when a file last changed.
///
/// The last edit is the newest of the changed files, or the last commit when
/// nothing has changed. Git's word rather than a walk of the directory, which
/// would visit every build artefact and dependency, and whose newest file is
/// as likely to be a cache written by a language server as anything anyone
/// edited. Everything is left at its default when git cannot say: not a
/// repository, no commits, no git.
/// The commit a new worktree's branch starts from: the tip of the
/// repository's default branch as the remote has it, fetched first, or the
/// local default branch when the remote cannot say.
///
/// Not `HEAD`: the repository a worktree is made in can be another worktree,
/// whose `HEAD` is that worktree's own branch, and the main checkout's branch
/// is only as recent as its last pull. A commit rather than `origin/main`,
/// because a branch started from a remote branch tracks it, and pushing it
/// would then aim at the default branch.
async fn new_branch_base(
    git_directory: Arc<dyn GitRepository>,
    work_directory: PathBuf,
) -> Option<String> {
    fetch_upstream(&work_directory).await.log_err();
    for include_remote_name in [true, false] {
        let Some(branch) = git_directory
            .default_branch(include_remote_name)
            .await
            .log_err()
            .flatten()
        else {
            continue;
        };
        let commit = git_directory
            .revparse_batch(vec![branch.to_string()])
            .await
            .log_err()
            .and_then(|commits| commits.into_iter().next().flatten());
        if commit.is_some() {
            return commit;
        }
    }
    None
}

/// [`new_branch_base`] for a repository on a remote host, asked through the
/// repository rather than of a git directory this machine cannot open. Not
/// fetched first: a fetch there would need its credentials answered here.
async fn remote_new_branch_base(
    repository: &Entity<Repository>,
    cx: &mut gpui::AsyncWindowContext,
) -> Option<String> {
    for include_remote_name in [true, false] {
        let branch = repository
            .update(cx, |repository, _| {
                repository.default_branch(include_remote_name)
            })
            .await
            .ok()?
            .log_err()
            .flatten();
        let Some(branch) = branch else {
            continue;
        };
        let commit = repository
            .update(cx, |repository, _| repository.show(branch.to_string()))
            .await
            .ok()?
            .log_err();
        if let Some(commit) = commit {
            return Some(commit.sha.to_string());
        }
    }
    None
}

/// `git fetch` in the worktree at `root`, quietly: it runs in the background,
/// with nobody to answer a credentials prompt.
async fn fetch_upstream(root: &Path) -> anyhow::Result<()> {
    let git = which::which("git").map_err(|_| anyhow::anyhow!("git is not installed"))?;
    let output = util::command::new_command(&git)
        .current_dir(root)
        .env("GIT_TERMINAL_PROMPT", "0")
        .kill_on_drop(true)
        .args(["fetch", "--quiet"])
        .output()
        .await?;
    anyhow::ensure!(
        output.status.success(),
        "git fetch in {} failed:\n{}",
        root.display(),
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

/// `git pull --ff-only`, then `git push`, as asked, in the worktree at `root`.
async fn sync_with_upstream(root: PathBuf, push: bool, pull: bool) -> anyhow::Result<()> {
    let git = which::which("git").map_err(|_| anyhow::anyhow!("git is not installed"))?;
    let run = |args: &'static [&'static str]| {
        let mut command = util::command::new_command(&git);
        command
            .current_dir(&root)
            // Nobody is at a terminal to answer a credentials prompt, and
            // waiting for one would leave the button spinning forever.
            .env("GIT_TERMINAL_PROMPT", "0")
            .args(args);
        async move {
            let output = command.output().await?;
            anyhow::ensure!(
                output.status.success(),
                "git {} failed:\n{}",
                args.join(" "),
                String::from_utf8_lossy(&output.stderr)
            );
            anyhow::Ok(())
        }
    };
    if pull {
        run(&["pull", "--ff-only"]).await?;
    }
    if push {
        run(&["push"]).await?;
    }
    Ok(())
}

async fn worktree_status(fs: Arc<dyn Fs>, root: PathBuf) -> WorktreeStatus {
    let Some(git) = which::which("git").ok() else {
        return WorktreeStatus::default();
    };
    let run = |args: &'static [&'static str]| {
        let mut command = util::command::new_command(&git);
        command.current_dir(&root).kill_on_drop(true).args(args);
        async move {
            let output = command.output().await.log_err()?;
            output.status.success().then_some(output.stdout)
        }
    };

    let committed = run(&["log", "-1", "--format=%ct"])
        .await
        .and_then(|stdout| String::from_utf8(stdout).ok()?.trim().parse::<u64>().ok())
        .map(|seconds| SystemTime::UNIX_EPOCH + Duration::from_secs(seconds));

    // Without optional locks: a plain `git status` refreshes the index, and
    // the lock it takes to do that can make an agent's own git command in the
    // same worktree fail.
    let output = run(&[
        "--no-optional-locks",
        "status",
        "--porcelain=v1",
        "--branch",
        "-z",
        "--untracked-files=normal",
    ])
    .await
    .unwrap_or_default();
    let parsed = parse_status(&output);

    // A new worktree's HEAD is the commit it branched from, which can be
    // days old. The `.git` file git writes into a linked worktree when it is
    // made dates the worktree itself. Not the main checkout's `.git`
    // directory, whose time moves with whatever git last did there.
    let created = fs
        .metadata(&root.join(".git"))
        .await
        .ok()
        .flatten()
        .filter(|metadata| !metadata.is_dir)
        .map(|metadata| metadata.mtime.timestamp_for_user());

    let mut last_edit = committed.max(created);
    for path in &parsed.paths {
        // A deleted file has no time of its own, and is not what anyone
        // means by the last edit.
        let Some(metadata) = fs.metadata(&root.join(path)).await.ok().flatten() else {
            continue;
        };
        let modified = metadata.mtime.timestamp_for_user();
        if last_edit.is_none_or(|newest| modified > newest) {
            last_edit = Some(modified);
        }
    }
    WorktreeStatus {
        last_edit,
        changes: parsed.paths.len(),
        ahead_behind: parsed.ahead_behind,
    }
}

/// [`worktree_status`] for an open worktree on a remote host, from what its
/// repository already knows rather than from running git here. The last edit
/// is its last commit, since the host's file times are not to hand, and the
/// counts are as of the host's last fetch.
fn remote_worktree_status(open: &OpenWorktree, cx: &App) -> Option<WorktreeStatus> {
    let repository = workspace_repository(open, cx)?;
    let snapshot = repository.read(cx).snapshot();
    let ahead_behind = snapshot
        .branch
        .as_ref()
        .and_then(|branch| branch.upstream.as_ref())
        .and_then(|upstream| match &upstream.tracking {
            git::repository::UpstreamTracking::Tracked(status) => {
                Some((status.ahead, status.behind))
            }
            git::repository::UpstreamTracking::Gone => None,
        });
    let last_edit = snapshot.head_commit.as_ref().and_then(|commit| {
        let seconds = u64::try_from(commit.commit_timestamp).ok()?;
        SystemTime::UNIX_EPOCH.checked_add(Duration::from_secs(seconds))
    });
    Some(WorktreeStatus {
        last_edit,
        changes: snapshot.status_summary().count,
        ahead_behind,
    })
}

struct ParsedStatus<'a> {
    paths: Vec<&'a str>,
    ahead_behind: Option<(u32, u32)>,
}

/// `git status --porcelain=v1 --branch -z`: first a `## ` entry naming the
/// branch and its upstream, then each changed path as two status letters, a
/// space and the path. A rename or copy is followed by an entry of its own
/// holding the path it came from, which is skipped.
fn parse_status(status: &[u8]) -> ParsedStatus<'_> {
    let mut parsed = ParsedStatus {
        paths: Vec::new(),
        ahead_behind: None,
    };
    let mut entries = status.split(|byte| *byte == 0);
    while let Some(entry) = entries.next() {
        let Ok(entry_text) = std::str::from_utf8(entry) else {
            continue;
        };
        if let Some(branch) = entry_text.strip_prefix("## ") {
            parsed.ahead_behind = ahead_behind(branch);
            continue;
        }
        let Some(path) = entry_text.get(3..).filter(|path| !path.is_empty()) else {
            continue;
        };
        parsed.paths.push(path);
        if matches!(entry.first(), Some(b'R' | b'C')) {
            entries.next();
        }
    }
    parsed
}

/// The ahead and behind counts out of the branch line of `git status
/// --branch`: `main...origin/main [ahead 2, behind 5]`, with either count left
/// out when it is zero, and no brackets when both are. A branch whose line
/// names no upstream — no `...` — has none to be ahead of, and neither does
/// one whose upstream is `[gone]`.
fn ahead_behind(branch: &str) -> Option<(u32, u32)> {
    let (_, tracking) = branch.split_once("...")?;
    let counts = match tracking.split_once(" [") {
        Some((_, counts)) => counts.strip_suffix(']')?,
        None => return Some((0, 0)),
    };
    let mut ahead = 0;
    let mut behind = 0;
    for count in counts.split(", ") {
        match count.split_once(' ') {
            Some(("ahead", number)) => ahead = number.parse().ok()?,
            Some(("behind", number)) => behind = number.parse().ok()?,
            _ => return None,
        }
    }
    Some((ahead, behind))
}

/// Where the panel's one width is kept.
///
/// A dock's size is stored per workspace — the key is `<workspace>:<panel>` —
/// and Bench has one workspace per worktree, so what a worktree remembers is
/// the width it was last left at. Drag the edge in one worktree, switch to one
/// that was closed at the time, and the panel jumps. The width belongs to the
/// panel, so it is kept once, here, under no workspace at all.
pub(crate) const WIDTH_NAMESPACE: &str = "worktree_panel";
const WIDTH_KEY: &str = "width";

/// The width every worktree's panel is using, for as long as the app is
/// running.
///
/// In memory as well as on disk because [`WorktreePanel::match_shared_width`]
/// asks on every draw, and a panel redrawing is not a reason to read the
/// database.
#[derive(Clone, Copy, Default)]
struct SharedWidth(Option<PanelSizeState>);

impl Global for SharedWidth {}

fn shared_width(cx: &mut App) -> Option<PanelSizeState> {
    if let Some(width) = cx.try_global::<SharedWidth>() {
        return width.0;
    }
    // First ask of the session: what the last one left behind.
    let width = stored_width(cx);
    cx.set_global(SharedWidth(width));
    width
}

fn set_shared_width(width: PanelSizeState, cx: &mut App) {
    if shared_width(cx) == Some(width) {
        return;
    }
    cx.set_global(SharedWidth(Some(width)));
    store_width(width, cx);
}

fn stored_width(cx: &App) -> Option<PanelSizeState> {
    db::kvp::KeyValueStore::global(cx)
        .scoped(WIDTH_NAMESPACE)
        .read(WIDTH_KEY)
        .log_err()
        .flatten()
        .and_then(|width| serde_json::from_str::<PanelSizeState>(&width).log_err())
}

fn store_width(width: PanelSizeState, cx: &mut App) {
    let Some(width) = serde_json::to_string(&width).log_err() else {
        return;
    };
    let store = db::kvp::KeyValueStore::global(cx);
    cx.background_spawn(async move {
        store
            .scoped(WIDTH_NAMESPACE)
            .write(WIDTH_KEY.to_owned(), width)
            .await
            .log_err();
    })
    .detach();
}

/// Whether a row's name matches what was typed in the filter box.
///
/// A subsequence match, the same shape as every other fuzzy filter: `dh`
/// finds `data-hub`, `fjl` finds `fix-job-log`. Scoring and ranking are what
/// a fuzzy *picker* needs; this is a filter over a list that is already in the
/// order the user wants, so the only question is in or out.
fn matches_filter(name: &str, filter: &str) -> bool {
    let name = name.to_lowercase();
    let mut name = name.chars();
    filter
        .to_lowercase()
        .chars()
        .all(|wanted| name.any(|character| character == wanted))
}

/// The last component of a path, as a row label.
fn directory_name(path: &Path) -> Option<SharedString> {
    Some(SharedString::from(
        path.file_name()?.to_string_lossy().into_owned(),
    ))
}

/// The root directory of the worktree a workspace is showing.
/// Which of two workspaces open at the same worktree its row stands for.
///
/// The window can hold more than one: reconnecting to a remote project opens
/// a new workspace beside the one whose connection dropped. A row per
/// workspace would list the checkout twice under one name, and the dead copy
/// shows a stale branch and fails at anything that needs the host, so the
/// row is the one that can still reach its files, and among those the one on
/// screen.
fn is_better_workspace(
    candidate: &Entity<Workspace>,
    held: &Entity<Workspace>,
    active: &Entity<Workspace>,
    cx: &App,
) -> bool {
    let rank = |workspace: &Entity<Workspace>| {
        let is_connected = workspace
            .read(cx)
            .project()
            .read(cx)
            .remote_client()
            .is_none_or(|client| client.read(cx).remote_connection().is_some());
        (is_connected, workspace == active)
    };
    rank(candidate) > rank(held)
}

pub(crate) fn workspace_root(workspace: &Entity<Workspace>, cx: &App) -> Option<PathBuf> {
    workspace
        .read(cx)
        .project()
        .read(cx)
        .worktree_paths(cx)
        .ordered_pairs()
        .next()
        .map(|(_, own)| own.clone())
}

/// Every worktree of the repositories behind a group's open workspaces.
///
/// Taken from the repository snapshot rather than asked of git, so the panel
/// stays a pure derivation. Worktrees of one repository are the same list
/// whichever of its checkouts is asked, so this dedupes by path: a group with
/// four worktrees open would otherwise report each of them four times.
fn linked_worktrees(
    open_worktrees: &[OpenWorktree],
    cx: &App,
) -> Vec<(GitWorktree, Entity<Repository>)> {
    let mut linked: Vec<(GitWorktree, Entity<Repository>)> = Vec::new();
    for open in open_worktrees {
        let Some(repository) = workspace_repository(open, cx) else {
            continue;
        };
        for worktree in repository.read(cx).snapshot().linked_worktrees.iter() {
            if !linked
                .iter()
                .any(|(listed, _)| listed.path == worktree.path)
            {
                linked.push((worktree.clone(), repository.clone()));
            }
        }
    }
    linked
}

/// The repository a workspace's own checkout belongs to.
///
/// A project holds a repository for every git directory it finds, and that
/// includes repositories nested inside the checkout — clones kept under a
/// `repos/` folder, or package managers' checkouts under `build/`. Their
/// worktrees are not the project's, so only the innermost repository at or
/// above the workspace root counts; anything below it is someone else's.
fn workspace_repository(open: &OpenWorktree, cx: &App) -> Option<Entity<Repository>> {
    let root = open.root.as_deref()?;
    let project = open.workspace.read(cx).project().read(cx);
    project
        .repositories(cx)
        .values()
        .filter(|repository| {
            root.starts_with(&repository.read(cx).snapshot().work_directory_abs_path)
        })
        .max_by_key(|repository| {
            repository
                .read(cx)
                .snapshot()
                .work_directory_abs_path
                .components()
                .count()
        })
        .cloned()
}

/// The panel's label for a worktree: its own directory name, or `main` for the
/// repository's original checkout.
///
/// `directory_name` says "main worktree" there, which is a sentence rather than
/// a name; the panel's rows are names.
/// What `gh` says about one project's branches, as the state of each branch's
/// pull request.
///
/// A project it cannot answer for — not a GitHub remote, no `gh`, not signed
/// in — has no pull requests as far as this panel is concerned. A worktree row
/// has nowhere to explain itself, and the git panel's Pull Requests tab is
/// where the reason is shown; here it is logged and the icons stay plain.
async fn pull_requests_by_branch(root: PathBuf) -> HashMap<SharedString, PullRequestState> {
    match github_cli::pull_requests(
        github_cli::Repository::Local(&root),
        None,
        github_cli::DEFAULT_LIMIT,
    )
    .await
    {
        Ok(pull_requests) => by_branch(pull_requests),
        Err(unavailable) => {
            log::debug!(
                "listing the pull requests of {}: {}",
                root.display(),
                unavailable.message()
            );
            HashMap::new()
        }
    }
}

/// One state per branch, out of a list that can hold several for the same one.
///
/// `gh` answers newest first, and a branch carries every pull request ever
/// opened from it. The newest is the one the row is about — except that an
/// open one outranks an older merged one, because a branch with something
/// still open on it is open.
fn by_branch(pull_requests: Vec<PullRequest>) -> HashMap<SharedString, PullRequestState> {
    let mut by_branch: HashMap<SharedString, PullRequestState> = HashMap::new();
    for pull_request in pull_requests {
        let first = !by_branch.contains_key(&pull_request.head_ref);
        let still_open = matches!(
            pull_request.state,
            PullRequestState::Open | PullRequestState::Draft
        );
        if first || still_open {
            by_branch.insert(pull_request.head_ref, pull_request.state);
        }
    }
    by_branch
}

/// The branch a worktree has checked out, as a pull request names it.
///
/// `refs/heads/feature/thing` is the branch `feature/thing`: the ref is what
/// git reports and the short name is what a pull request's head is. A worktree
/// with a detached head has no branch, and so can have no pull request.
fn worktree_branch(worktree: &GitWorktree) -> Option<SharedString> {
    let ref_name = worktree.ref_name.as_ref()?;
    Some(SharedString::from(
        ref_name
            .strip_prefix("refs/heads/")
            .unwrap_or(ref_name)
            .to_string(),
    ))
}

fn worktree_display_name(worktree: &GitWorktree, main: Option<&Path>) -> SharedString {
    if worktree.is_main {
        return "main".into();
    }
    SharedString::from(worktree.directory_name(main))
}

impl Render for WorktreePanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.match_shared_width(window, cx);

        let closed = self.closed_project_roots(cx);
        self.discover(&closed, cx);
        let tree = self.tree(cx);
        let filter = self.filter(cx);
        // The scans run git and `gh` in the worktree's directory on this
        // machine, which a project on a remote host does not have.
        let local_rows = || tree.iter().filter(|row| row.key.host().is_none());
        let roots: Vec<PathBuf> = local_rows()
            .filter_map(|row| project_root(&row.key))
            .collect();
        self.scan_pull_requests(&roots, cx);
        let worktree_roots: Vec<(PathBuf, bool)> = local_rows()
            .flat_map(|row| row.worktrees.iter())
            .filter_map(|worktree| Some((worktree.root.clone()?, worktree.is_main)))
            .collect();
        self.scan_statuses(&worktree_roots, cx);
        // A worktree whose issue Linear has now named, and which has no title
        // yet, takes the issue's: one made before titles were stored, or for
        // a branch named after an issue. After this draw, since storing it
        // tells every panel to draw again.
        let untitled: Vec<(PathBuf, SharedString)> = tree
            .iter()
            .flat_map(|row| row.worktrees.iter())
            .filter(|worktree| worktree.title.is_none())
            .filter_map(|worktree| {
                Some((
                    worktree.root.clone()?,
                    worktree.issue.as_ref()?.title.clone(),
                ))
            })
            .collect();
        if !untitled.is_empty() {
            cx.defer(move |cx| {
                WorktreeMetadataStore::global(cx).update(cx, |store, cx| {
                    for (root, title) in &untitled {
                        store.fill_title(root, title, cx);
                    }
                });
            });
        }
        if let Some(linear) = Linear::global(cx) {
            let branches: Vec<SharedString> = tree
                .iter()
                .flat_map(|row| row.worktrees.iter())
                .filter_map(|worktree| worktree.branch.clone())
                .collect();
            let ids: Vec<String> = tree
                .iter()
                .flat_map(|row| row.worktrees.iter())
                .filter_map(|worktree| worktree.linked_issue.as_ref())
                .map(|linked| linked.id.clone())
                .collect();
            linear.update(cx, |linear, cx| {
                linear.look_up_ids(ids.iter().map(String::as_str), cx);
                linear.look_up_branches(branches.iter().map(|branch| branch.as_ref()), cx);
            });
        }
        let mut choices: Vec<ProjectChoice> = tree
            .iter()
            .map(|row| ProjectChoice {
                id: project_id(&row.key),
                name: row.name.clone(),
            })
            .collect();
        choices.sort_by(|a, b| a.name.cmp(&b.name));
        let hidden = hidden_projects(cx);
        let any_hidden = choices.iter().any(|choice| hidden.contains(&choice.id));
        let has_projects = !tree.is_empty();
        let (tree, hidden_rows) = split_hidden(tree, &hidden);
        let waiting_in_hidden: usize = hidden_rows
            .iter()
            .flat_map(|row| row.worktrees.iter())
            .map(|worktree| worktree.agents.needs_input)
            .sum();
        let mut worktree_index = 0;
        let scroll = cx.default_global::<PanelView>().scroll.clone();
        let arrangement = arrangement(cx);
        let sections = arrange(&tree, arrangement);
        let project_order: Arc<[ProjectGroupKey]> = sections
            .iter()
            .filter_map(|section| Some(section.project?.key.clone()))
            .collect();

        v_flex()
            .key_context("WorktreePanel")
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(|this, _: &FocusFilter, window, cx| {
                window.focus(&this.filter.focus_handle(cx), cx);
                this.filter.select_all(window, cx);
            }))
            .size_full()
            .bg(cx.theme().colors().panel_background)
            .child(
                h_flex()
                    .w_full()
                    .px_1p5()
                    .py_1()
                    .gap_1()
                    .border_b_1()
                    .border_color(cx.theme().colors().border_variant)
                    .child(
                        Icon::new(IconName::MagnifyingGlass)
                            .size(IconSize::XSmall)
                            .color(Color::Muted),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(self.filter.render(window, cx)),
                    )
                    .child(render_arrangement_menu(
                        arrangement,
                        choices.into(),
                        any_hidden,
                    ))
                    .child(
                        IconButton::new("add-project", IconName::FolderAdd)
                            .icon_size(IconSize::Small)
                            .tooltip(Tooltip::text("Add Project"))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.add_project(window, cx);
                            })),
                    ),
            )
            .child(
                v_flex()
                    .id("worktree-tree")
                    .track_scroll(&scroll)
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .when(!has_projects, |this| {
                        this.child(
                            v_flex().p_4().gap_1().child(
                                Label::new("No projects added")
                                    .size(LabelSize::Small)
                                    .color(Color::Muted),
                            ),
                        )
                    })
                    .children(sections.iter().enumerate().map(|(index, section)| {
                        let siblings: Option<Arc<[PathBuf]>> = section.project.map(|_| {
                            section
                                .worktrees
                                .iter()
                                .filter(|(_, worktree)| !worktree.is_main)
                                .filter_map(|(_, worktree)| worktree.root.clone())
                                .collect()
                        });
                        let section_matches = filter.as_ref().is_none_or(|filter| {
                            section.project.is_some() && matches_filter(&section.label, filter)
                        });
                        // While filtering, a group is shown open whatever its
                        // collapsed state: hiding a match behind a chevron makes the
                        // filter say a thing exists and then refuse to show it.
                        let collapsed = filter.is_none() && self.is_collapsed(&section.id, cx);
                        let worktrees: Vec<_> = if collapsed {
                            Vec::new()
                        } else {
                            section
                                .worktrees
                                .iter()
                                .filter(|(project, worktree)| match &filter {
                                    // A worktree whose project's name matches is
                                    // kept: you asked for the project.
                                    Some(filter) => {
                                        matches_filter(&project.name, filter)
                                            || matches_filter(&worktree.name, filter)
                                    }
                                    None => true,
                                })
                                .map(|(project, worktree)| {
                                    // Under its project's own row the project
                                    // goes without saying.
                                    let project =
                                        section.project.is_none().then_some(&project.name);
                                    let element = self.render_worktree(
                                        worktree,
                                        project,
                                        siblings.clone(),
                                        worktree_index,
                                        cx,
                                    );
                                    worktree_index += 1;
                                    element.into_any_element()
                                })
                                .collect()
                        };
                        // A group with nothing left under it is only in the way,
                        // unless it is itself what was asked for.
                        if !section_matches && worktrees.is_empty() && filter.is_some() {
                            return div().into_any_element();
                        }
                        let header = match section.project {
                            Some(row) => {
                                let dragged = DraggedProject {
                                    key: row.key.clone(),
                                    name: row.name.clone(),
                                    order: project_order.clone(),
                                };
                                let target = row.key.clone();
                                div()
                                    .id(("project", index))
                                    .on_drag(dragged, |dragged, _, _, cx| {
                                        cx.new(|_| DragPreview(dragged.name.clone()))
                                    })
                                    .drag_over::<DraggedProject>(|style, _, _, cx| {
                                        style.bg(cx.theme().colors().drop_target_background)
                                    })
                                    .on_drop(cx.listener(
                                        move |this, dragged: &DraggedProject, _, cx| {
                                            this.move_project(dragged, &target, cx)
                                        },
                                    ))
                                    .child(self.render_repository(row, index, cx))
                                    .into_any_element()
                            }
                            None => self.render_heading(section, index, cx).into_any_element(),
                        };
                        v_flex()
                            // Worktree cards are spaced like group rows, so without
                            // a gap the next group reads as one more worktree.
                            .when(index > 0, |this| this.mt_3())
                            .child(header)
                            .children(worktrees)
                            .into_any_element()
                    })),
            )
            .when(!hidden_rows.is_empty(), |this| {
                this.child(render_hidden_footer(
                    hidden_rows.len(),
                    waiting_in_hidden,
                    cx,
                ))
            })
            .children(self.context_menu.as_ref().map(|(menu, position, _)| {
                gpui::deferred(
                    gpui::anchored()
                        .position(*position)
                        .anchor(gpui::Anchor::TopLeft)
                        .child(menu.clone()),
                )
                .with_priority(1)
            }))
    }
}

impl Focusable for WorktreePanel {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl EventEmitter<PanelEvent> for WorktreePanel {}

impl Panel for WorktreePanel {
    fn persistent_name() -> &'static str {
        "WorktreePanel"
    }

    fn activation_focus_handle(&self, cx: &App) -> FocusHandle {
        self.filter.focus_handle(cx)
    }

    fn panel_key() -> &'static str {
        "WorktreePanel"
    }

    fn position(&self, _window: &Window, _cx: &App) -> DockPosition {
        DockPosition::Left
    }

    fn position_is_valid(&self, position: DockPosition) -> bool {
        matches!(position, DockPosition::Left | DockPosition::Right)
    }

    fn set_position(
        &mut self,
        _position: DockPosition,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) {
    }

    fn default_size(&self, _window: &Window, _cx: &App) -> Pixels {
        px(240.)
    }

    /// The shared width, applied before the panel's first draw rather than
    /// after it. Correcting the width a frame later is a flicker on every
    /// switch into a worktree whose panel is new.
    fn initial_size_state(&self, _window: &Window, cx: &App) -> PanelSizeState {
        cx.try_global::<SharedWidth>()
            .and_then(|shared| shared.0)
            .or_else(|| stored_width(cx))
            .unwrap_or_default()
    }

    /// The dock calls this when the user has finished resizing. The width
    /// they chose becomes the width every worktree uses; see
    /// [`Self::match_shared_width`].
    ///
    /// Deferred, and this one is not optional: the dock calls it from inside
    /// its own update, so reading the dock here — which is the only way to
    /// learn the width it just settled on — is a double lease and a panic. It
    /// crashed on every drag.
    fn size_state_changed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let workspace = self.workspace.clone();
        let panel = cx.entity();
        window.defer(cx, move |_window, cx| {
            let Some(workspace) = workspace.upgrade() else {
                return;
            };
            let dock = workspace
                .read(cx)
                .dock_at_position(DockPosition::Left)
                .clone();
            let Some(width) = dock.read(cx).stored_panel_size_state(&panel) else {
                return;
            };
            set_shared_width(width, cx);
        });
    }

    /// Whether the dock opens on this panel as the workspace is built, which is
    /// what keeps the panel on screen across a switch of worktree.
    ///
    /// A dock's open state belongs to a workspace, and Bench has one workspace
    /// per worktree, so a worktree the window has not held before starts with
    /// every dock shut. That is the panel disappearing at the moment it is
    /// used: creating a worktree from the panel, or clicking a worktree that
    /// has never been open, ends in a window with no panel in it.
    ///
    /// So it follows the window rather than the worktree — out in one worktree
    /// is out in the next, which is the same reason a resize in one is copied
    /// to the others; see [`Self::share_width_across_worktrees`]. A panel the
    /// user has closed everywhere stays closed, and the first worktree of a
    /// fresh window has no sibling to take after, so neither case is disturbed.
    fn starts_open(&self, _window: &Window, cx: &App) -> bool {
        self.showing_in_another_worktree(cx)
    }

    fn icon(&self, _window: &Window, cx: &App) -> Option<IconName> {
        Some(if self.is_showing(cx) {
            IconName::ThreadsSidebarLeftOpen
        } else {
            IconName::ThreadsSidebarLeftClosed
        })
    }

    fn icon_tooltip(&self, _window: &Window, _cx: &App) -> Option<&'static str> {
        Some("Worktree Panel")
    }

    fn toggle_action(&self) -> Box<dyn gpui::Action> {
        Box::new(ToggleFocus)
    }

    /// Ahead of the project panel: which worktree you are in is the choice that
    /// decides what the file tree is even showing.
    ///
    /// `0` is also the agent panel's, and the left dock is where that one goes
    /// by default — two panels in one dock with the same priority is an
    /// assertion failure in debug builds, which is to say the app does not
    /// start. Bench does not dock the agent panel (`zed::AGENT_PANEL`), so the
    /// number is free; putting it back means giving this one another.
    fn activation_priority(&self) -> u32 {
        0
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use gpui::{TestAppContext, VisualTestContext};
    use project::project_settings::ProjectSettings;
    use project::{FakeFs, Project, WorktreeSettings};
    use serde_json::json;
    use settings::SettingsStore;
    use std::cell::RefCell;
    use std::rc::Rc;
    use std::sync::Arc;
    use workspace::ProjectGroup;
    use workspace::dock::PanelSizeState;

    /// Activating a workspace ends in `Workspace::fallback_focus_handle`,
    /// which reads every panel in every dock — this one included. Any caller
    /// that still holds this panel's lease at that point panics with "cannot
    /// read WorktreePanel while it is already being updated", and a lease is
    /// what every `cx.listener` click handler has.
    ///
    /// This drives `activate` from inside an update, which is the lease a
    /// click gives, so it fails exactly where a click would.
    #[gpui::test]
    async fn activating_a_row_does_not_double_lease_the_panel(cx: &mut TestAppContext) {
        let (_fs, multi_workspace, workspaces, panels, mut cx) = worktree_panels(cx, 1).await;
        let workspace = workspaces[0].clone();
        let panel = panels[0].clone();

        workspace.read_with(&mut cx, |workspace, cx| {
            let dock = workspace.dock_at_position(DockPosition::Left).read(cx);
            assert!(dock.is_open(), "the dock has to be open to be walked");
            assert!(
                dock.active_panel().is_some_and(
                    |active| active.persistent_name() == WorktreePanel::persistent_name()
                ),
                "and this panel has to be the active one"
            );
        });

        panel.update_in(&mut cx, |panel, window, cx| {
            panel.activate(workspace.clone(), window, cx);
        });
        cx.run_until_parked();

        multi_workspace.read_with(&mut cx, |multi_workspace, _| {
            assert_eq!(multi_workspace.workspace(), &workspace);
        });
    }

    /// A window with `count` worktrees open, each workspace carrying its own
    /// `WorktreePanel` in an open left dock — which is what the panel's docked
    /// behaviour needs in order to be exercised at all.
    pub(crate) async fn worktree_panels(
        cx: &mut TestAppContext,
        count: usize,
    ) -> (
        Arc<FakeFs>,
        Entity<MultiWorkspace>,
        Vec<Entity<Workspace>>,
        Vec<Entity<WorktreePanel>>,
        VisualTestContext,
    ) {
        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            // The filter box is an `InputField`, which needs the editor the
            // application registers at startup; see `editor::init`.
            editor::init(cx);
            ProjectSettings::register(cx);
            WorktreeSettings::register(cx);
        });

        let fs = FakeFs::new(cx.executor());
        // Opening a project the window has only a row for goes through
        // `Workspace::new_local`, which reads the filesystem off the app.
        cx.update(|cx| <dyn Fs>::set_global(fs.clone(), cx));
        let mut projects = Vec::new();
        for index in 0..count {
            let root = format!("/repo-{index}");
            fs.create_dir(root.as_ref()).await.expect("worktree dir");
            fs.insert_file(format!("{root}/file.txt"), b"hi".to_vec())
                .await;
            projects.push(Project::test(fs.clone(), [root.as_ref()], cx).await);
        }

        // A window always holds a workspace, so with no projects asked for it
        // holds one with no folder in it.
        let first = if projects.is_empty() {
            Project::test(fs.clone(), [], cx).await
        } else {
            projects.remove(0)
        };
        let window = cx.add_window(|window, cx| MultiWorkspace::test_new(first, window, cx));
        let multi_workspace = window.root(cx).expect("the window has a multi workspace");
        let mut cx = VisualTestContext::from_window(window.into(), cx);

        let mut workspaces = vec![multi_workspace.read_with(&mut cx, |multi_workspace, _| {
            multi_workspace.workspace().clone()
        })];
        for project in projects {
            workspaces.push(
                multi_workspace.update_in(&mut cx, |multi_workspace, window, cx| {
                    multi_workspace.test_add_workspace(project, window, cx)
                }),
            );
        }

        // In the dock *and* open: a panel merely registered is never read by
        // `fallback_focus_handle`, and never drawn.
        let panels = cx.update(|window, cx| {
            workspaces
                .iter()
                .map(|workspace| {
                    let panel = cx.new(|cx| {
                        WorktreePanel::new(
                            workspace.downgrade(),
                            multi_workspace.downgrade(),
                            window,
                            cx,
                        )
                    });
                    workspace.update(cx, |workspace, cx| {
                        workspace.add_panel(panel.clone(), window, cx);
                        workspace.open_panel::<WorktreePanel>(window, cx);
                    });
                    panel
                })
                .collect()
        });
        cx.run_until_parked();

        (fs, multi_workspace, workspaces, panels, cx)
    }

    /// A closed panel is only its button, so the button has to say the panel is
    /// closed — which is what Zed's own sidebar icon does, and why this borrows
    /// it rather than drawing a branch that never changes.
    #[gpui::test]
    async fn the_panel_button_says_whether_the_panel_is_open(cx: &mut TestAppContext) {
        let (_fs, _multi_workspace, workspaces, panels, mut cx) = worktree_panels(cx, 1).await;

        let icon = |cx: &mut VisualTestContext| {
            cx.update(|window, cx| panels[0].read(cx).icon(window, cx))
        };
        assert_eq!(icon(&mut cx), Some(IconName::ThreadsSidebarLeftOpen));

        workspaces[0].update_in(&mut cx, |workspace, window, cx| {
            workspace.close_panel::<WorktreePanel>(window, cx);
        });
        cx.run_until_parked();

        assert_eq!(icon(&mut cx), Some(IconName::ThreadsSidebarLeftClosed));
    }

    /// Opening a worktree the window has not held before builds a workspace,
    /// and a workspace is built with its docks shut — so the panel the user
    /// opened the worktree *from* was gone the moment they used it, which is
    /// worst for the one route that always lands in a new workspace: creating
    /// a worktree.
    #[gpui::test]
    async fn a_worktree_opened_next_keeps_the_panel_out(cx: &mut TestAppContext) {
        let (fs, multi_workspace, _workspaces, _panels, mut cx) = worktree_panels(cx, 1).await;

        let opened = open_worktree_workspace(&fs, &multi_workspace, &mut cx).await;

        opened.read_with(&mut cx, |workspace, cx| {
            let dock = workspace.dock_at_position(DockPosition::Left).read(cx);
            assert!(dock.is_open(), "the new worktree opens with the panel out");
            assert!(
                dock.active_panel().is_some_and(
                    |panel| panel.persistent_name() == WorktreePanel::persistent_name()
                ),
                "and it is this panel that is out, not another of the dock's"
            );
        });
    }

    /// The other half of it: the panel follows the window, so a user who has
    /// closed it is not given it back by opening a worktree.
    #[gpui::test]
    async fn a_worktree_opened_next_keeps_the_panel_closed(cx: &mut TestAppContext) {
        let (fs, multi_workspace, workspaces, _panels, mut cx) = worktree_panels(cx, 1).await;
        workspaces[0].update_in(&mut cx, |workspace, window, cx| {
            workspace.close_panel::<WorktreePanel>(window, cx);
        });
        cx.run_until_parked();

        let opened = open_worktree_workspace(&fs, &multi_workspace, &mut cx).await;

        opened.read_with(&mut cx, |workspace, cx| {
            assert!(
                !workspace
                    .dock_at_position(DockPosition::Left)
                    .read(cx)
                    .is_open(),
                "the panel is closed in the window, so it stays closed"
            );
        });
    }

    /// A worktree opened as another workspace of the window, panel added the
    /// way `initialize_panels` adds it — added, and nothing more. Whether the
    /// dock then opens is the panel's own answer, which is what is under test.
    async fn open_worktree_workspace(
        fs: &Arc<FakeFs>,
        multi_workspace: &Entity<MultiWorkspace>,
        cx: &mut VisualTestContext,
    ) -> Entity<Workspace> {
        fs.create_dir("/opened".as_ref())
            .await
            .expect("worktree dir");
        fs.insert_file("/opened/file.txt", b"hi".to_vec()).await;
        let project = Project::test(fs.clone(), ["/opened".as_ref()], cx).await;

        let workspace = multi_workspace.update_in(cx, |multi_workspace, window, cx| {
            multi_workspace.test_add_workspace(project, window, cx)
        });
        cx.update(|window, cx| {
            let panel = cx.new(|cx| {
                WorktreePanel::new(
                    workspace.downgrade(),
                    multi_workspace.downgrade(),
                    window,
                    cx,
                )
            });
            workspace.update(cx, |workspace, cx| {
                workspace.add_panel(panel, window, cx);
            });
        });
        cx.run_until_parked();

        workspace
    }

    /// Before anything is opened, the window holds a workspace with no folder
    /// in it. Nobody added it, so the panel has nothing to list until someone
    /// does — an "Empty Workspace" row with a worktree under it is the panel
    /// describing the window rather than the user's projects.
    #[gpui::test]
    async fn a_window_with_nothing_open_lists_nothing(cx: &mut TestAppContext) {
        let (_fs, _multi_workspace, _workspaces, panels, mut cx) = worktree_panels(cx, 0).await;

        let rows = panels[0].read_with(&mut cx, |panel, cx| panel.tree(cx).len());

        assert_eq!(rows, 0);
    }

    /// The panel lists projects, not open workspaces. A project the window has
    /// no workspace for — added in an earlier session and brought back as a
    /// row, or added here without being opened — is one the user added, and it
    /// stays listed until the user removes it.
    ///
    /// Its worktrees cannot come off a repository snapshot, because the window
    /// holds no repository for it, so they come off git.
    #[gpui::test]
    async fn a_project_with_nothing_open_still_lists_its_worktrees(cx: &mut TestAppContext) {
        let (fs, multi_workspace, _workspaces, panels, mut cx) = worktree_panels(cx, 1).await;
        fs.create_dir("/closed".as_ref()).await.expect("repo dir");
        fs.create_dir("/closed/.git".as_ref()).await.expect(".git");
        fs.add_linked_worktree_for_repo(
            Path::new("/closed/.git"),
            false,
            worktree("/closed-fix", "fix", false),
        )
        .await;

        let closed = ProjectGroupKey::new(None, PathList::new(&[PathBuf::from("/closed")]));
        multi_workspace.update(&mut cx, |multi_workspace, _| {
            multi_workspace.test_add_project_group(ProjectGroup {
                key: closed,
                workspaces: Vec::new(),
                expanded: true,
            });
        });

        let panel = panels[0].clone();
        panel.update(&mut cx, |panel, cx| {
            let roots = panel.closed_project_roots(cx);
            assert_eq!(
                roots,
                vec![(None, PathBuf::from("/closed"))],
                "the project with no workspace open is the one to scan"
            );
            panel.discover(&roots, cx);
        });
        cx.run_until_parked();

        let rows = panel.read_with(&mut cx, |panel, cx| {
            panel
                .tree(cx)
                .into_iter()
                .map(|row| {
                    let worktrees: Vec<String> = row
                        .worktrees
                        .iter()
                        .map(|worktree| worktree.name.to_string())
                        .collect();
                    (row.name.to_string(), row.is_open, worktrees)
                })
                .collect::<Vec<_>>()
        });

        assert_eq!(
            rows,
            vec![
                (
                    "closed".to_owned(),
                    false,
                    vec!["main".to_owned(), "closed-fix".to_owned()]
                ),
                ("repo-0".to_owned(), true, vec!["main".to_owned()]),
            ]
        );
    }

    /// A Bench worktree of a project that keeps clones under `repos/`: the
    /// outer repository `/outer` with a worktree at `/wt/fix`, and inside it
    /// a worktree of the clone `/inner`, as its manifest checks one out for
    /// every worktree. `/wt/fix` is open, and the window is showing it.
    async fn worktree_with_a_nested_repository(
        cx: &mut TestAppContext,
    ) -> (
        Arc<FakeFs>,
        Entity<MultiWorkspace>,
        Entity<Workspace>,
        Entity<WorktreePanel>,
        VisualTestContext,
    ) {
        let (fs, multi_workspace, _workspaces, _panels, mut cx) = worktree_panels(cx, 0).await;
        fs.insert_tree("/outer", json!({ ".git": {}, "file.txt": "hi" }))
            .await;
        fs.insert_tree("/inner", json!({ ".git": {}, "file.txt": "hi" }))
            .await;
        fs.add_linked_worktree_for_repo(
            Path::new("/outer/.git"),
            false,
            worktree("/wt/fix", "fix", false),
        )
        .await;
        fs.with_git_state(Path::new("/outer/.git"), false, |state| {
            state.branches.insert("fix".into());
        })
        .expect("the outer repository");
        fs.insert_file("/wt/fix/file.txt", b"hi".to_vec()).await;
        fs.add_linked_worktree_for_repo(
            Path::new("/inner/.git"),
            false,
            worktree("/wt/fix/repos/inner", "fix-inner", false),
        )
        .await;
        fs.insert_file("/wt/fix/repos/inner/file.txt", b"hi".to_vec())
            .await;

        let main_project = Project::test(fs.clone(), ["/outer".as_ref()], &mut cx).await;
        let fix_project = Project::test(fs.clone(), ["/wt/fix".as_ref()], &mut cx).await;
        multi_workspace.update_in(&mut cx, |multi_workspace, window, cx| {
            multi_workspace.test_add_workspace(main_project, window, cx)
        });
        let fix = multi_workspace.update_in(&mut cx, |multi_workspace, window, cx| {
            multi_workspace.test_add_workspace(fix_project, window, cx)
        });
        cx.run_until_parked();
        multi_workspace.update_in(&mut cx, |multi_workspace, window, cx| {
            multi_workspace.activate(fix.clone(), None, window, cx);
        });
        let panel = cx.update(|window, cx| {
            let panel = cx.new(|cx| {
                WorktreePanel::new(fix.downgrade(), multi_workspace.downgrade(), window, cx)
            });
            fix.update(cx, |workspace, cx| {
                workspace.add_panel(panel.clone(), window, cx);
                workspace.open_panel::<WorktreePanel>(window, cx);
            });
            panel
        });
        cx.run_until_parked();
        (fs, multi_workspace, fix, panel, cx)
    }

    /// Says yes to the dialog `delete_worktree` opens.
    fn confirm_delete(cx: &mut VisualTestContext) {
        cx.run_until_parked();
        cx.dispatch_action(menu::Confirm);
    }

    fn delete_fix(panel: &Entity<WorktreePanel>, cx: &mut VisualTestContext) {
        let row = panel.read_with(cx, |panel, cx| {
            panel
                .tree(cx)
                .into_iter()
                .flat_map(|row| row.worktrees)
                .find(|worktree| worktree.root.as_deref() == Some(Path::new("/wt/fix")))
                .expect("a row for the worktree")
        });
        panel.update_in(cx, |panel, window, cx| {
            panel
                .delete_worktree(
                    row.repository.clone().expect("a repository"),
                    row.root.clone().expect("a root"),
                    "fix".into(),
                    window,
                    cx,
                )
                .detach_and_log_err(cx);
        });
        cx.run_until_parked();
    }

    fn assert_nothing_left_of_fix(
        multi_workspace: &Entity<MultiWorkspace>,
        cx: &mut VisualTestContext,
    ) {
        multi_workspace.read_with(cx, |multi_workspace, cx| {
            for workspace in multi_workspace.workspaces() {
                assert!(
                    !workspace_root(workspace, cx).is_some_and(|root| root.starts_with("/wt/fix")),
                    "no workspace still shows the deleted folder"
                );
            }
            for key in multi_workspace.project_group_keys() {
                assert!(
                    !is_inside(&key, Path::new("/wt/fix")),
                    "the deleted folder is not a project: {key:?}"
                );
            }
        });
    }

    #[gpui::test]
    async fn finds_the_worktrees_of_other_repositories_inside_a_worktree(cx: &mut TestAppContext) {
        let (fs, _multi_workspace, _fix, _panel, _cx) = worktree_with_a_nested_repository(cx).await;
        // A clone of its own, and a folder that is only big: neither is a
        // worktree of another repository.
        fs.insert_tree(
            "/wt/fix/vendor/own-clone",
            json!({ ".git": {}, "file.txt": "hi" }),
        )
        .await;
        fs.insert_tree("/wt/fix/node_modules/pkg", json!({ ".git": "gitdir: /x" }))
            .await;
        // A checkout whose repository no longer has it: git refuses to remove
        // it, so it has to go with the outer worktree as plain files.
        fs.insert_tree(
            "/wt/fix/repos/orphan",
            json!({ ".git": "gitdir: /inner/.git/worktrees/gone", "file.txt": "hi" }),
        )
        .await;
        // And one whose git directory was reused for another checkout, which
        // git refuses just the same.
        fs.insert_tree(
            "/wt/fix/repos/reused",
            json!({ ".git": "gitdir: /inner/.git/worktrees/fix-inner", "file.txt": "hi" }),
        )
        .await;

        let nested = nested_worktrees(fs.clone(), PathBuf::from("/wt/fix")).await;
        assert_eq!(
            nested.orphaned,
            vec![
                PathBuf::from("/wt/fix/repos/orphan"),
                PathBuf::from("/wt/fix/repos/reused")
            ]
        );
        let found: Vec<(PathBuf, PathBuf)> = nested
            .linked
            .into_iter()
            .map(|nested| (nested.path, nested.common_dir))
            .collect();
        assert_eq!(
            found,
            vec![(
                PathBuf::from("/wt/fix/repos/inner"),
                PathBuf::from("/inner/.git")
            )]
        );
    }

    /// Deleting a worktree whose PRs are merged: one question, and everything
    /// goes — the nested worktree through its own repository, so the clone's
    /// repository does not keep a worktree that no longer exists.
    #[gpui::test]
    async fn a_worktree_with_nested_repositories_deletes_cleanly(cx: &mut TestAppContext) {
        let (fs, multi_workspace, _fix, panel, mut cx) =
            worktree_with_a_nested_repository(cx).await;
        cx.update(|_, cx| {
            WorktreeMetadataStore::global(cx).update(cx, |store, cx| {
                store.update(Path::new("/wt/fix"), |metadata| metadata.hue = Some(4), cx)
            });
        });

        delete_fix(&panel, &mut cx);
        let detail = multi_workspace.update(&mut cx, |multi_workspace, cx| {
            multi_workspace
                .workspace()
                .read(cx)
                .active_modal::<DeleteWorktree>(cx)
                .expect("the question")
                .read(cx)
                .detail
                .clone()
        });
        assert!(detail.contains("repos/inner"), "{detail}");
        assert!(
            detail.contains("Its branch “fix” is deleted too."),
            "{detail}"
        );
        confirm_delete(&mut cx);
        cx.run_until_parked();

        assert!(
            !cx.has_pending_prompt(),
            "nothing refused, so nothing more to ask"
        );
        let branches = fs
            .with_git_state(Path::new("/outer/.git"), false, |state| {
                state.branches.clone()
            })
            .expect("the outer repository");
        assert!(
            !branches.contains("fix"),
            "the branch goes with the worktree"
        );
        cx.update(|_, cx| {
            let store = WorktreeMetadataStore::global(cx);
            assert_eq!(
                store.read(cx).get(Path::new("/wt/fix"), cx),
                Default::default(),
                "what was stored about it goes with it"
            );
        });
        assert!(!fs.is_dir(Path::new("/wt/fix")).await);
        assert!(
            !fs.is_dir(Path::new("/inner/.git/worktrees/fix-inner"))
                .await,
            "the clone's repository no longer holds the nested worktree"
        );
        assert_nothing_left_of_fix(&multi_workspace, &mut cx);
    }

    /// The branch goes with the worktree even when git does not see it as
    /// merged, without a second question.
    #[gpui::test]
    async fn an_unmerged_branch_is_deleted_with_its_worktree(cx: &mut TestAppContext) {
        let (fs, multi_workspace, _fix, panel, mut cx) =
            worktree_with_a_nested_repository(cx).await;
        fs.with_git_state(Path::new("/outer/.git"), false, |state| {
            state.branches_requiring_force_delete.insert("fix".into());
        })
        .expect("the outer repository");

        delete_fix(&panel, &mut cx);
        confirm_delete(&mut cx);
        cx.run_until_parked();

        assert!(!cx.has_pending_prompt(), "nothing more to ask");
        assert!(!fs.is_dir(Path::new("/wt/fix")).await);
        let branches = fs
            .with_git_state(Path::new("/outer/.git"), false, |state| {
                state.branches.clone()
            })
            .expect("the outer repository");
        assert!(
            !branches.contains("fix"),
            "the branch goes with the worktree"
        );
        assert_nothing_left_of_fix(&multi_workspace, &mut cx);
    }

    /// A caller outside the panel, such as the MCP server, hears what the user
    /// answered the dialog.
    #[gpui::test]
    async fn deleting_from_outside_the_panel_reports_the_answer(cx: &mut TestAppContext) {
        let (fs, _multi_workspace, _fix, panel, mut cx) =
            worktree_with_a_nested_repository(cx).await;

        let declined = panel.update_in(&mut cx, |panel, window, cx| {
            panel.delete_worktree_at(Path::new("/wt/fix"), None, window, cx)
        });
        cx.run_until_parked();
        cx.dispatch_action(menu::Cancel);
        assert_eq!(
            declined.await.expect("asking succeeds"),
            WorktreeDeletion::Declined
        );
        assert!(fs.is_dir(Path::new("/wt/fix")).await, "a no keeps it");

        let deleted = panel.update_in(&mut cx, |panel, window, cx| {
            panel.delete_worktree_at(Path::new("/wt/fix"), None, window, cx)
        });
        confirm_delete(&mut cx);
        assert_eq!(
            deleted.await.expect("deleting succeeds"),
            WorktreeDeletion::Deleted
        );
        assert!(!fs.is_dir(Path::new("/wt/fix")).await);
    }

    #[gpui::test]
    async fn the_main_checkout_cannot_be_deleted_from_outside_the_panel(
        cx: &mut TestAppContext,
    ) {
        let (_fs, _multi_workspace, _fix, panel, mut cx) =
            worktree_with_a_nested_repository(cx).await;

        let refused = panel.update_in(&mut cx, |panel, window, cx| {
            panel.delete_worktree_at(Path::new("/outer"), None, window, cx)
        });
        assert!(refused.await.is_err());
    }

    fn delete_question(
        multi_workspace: &Entity<MultiWorkspace>,
        cx: &mut VisualTestContext,
    ) -> Option<String> {
        cx.run_until_parked();
        multi_workspace.update(cx, |multi_workspace, cx| {
            multi_workspace
                .workspace()
                .read(cx)
                .active_modal::<DeleteWorktree>(cx)
                .expect("the question")
                .read(cx)
                .uncommitted
                .clone()
        })
    }

    /// What git would refuse over is named in the one question, and saying yes
    /// to it is enough: git is not given the chance to refuse.
    #[gpui::test]
    async fn uncommitted_files_are_named_in_the_only_question(cx: &mut TestAppContext) {
        let (fs, multi_workspace, _fix, panel, mut cx) =
            worktree_with_a_nested_repository(cx).await;
        fs.insert_file("/wt/fix/repos/inner/notes.md", b"mine".to_vec())
            .await;
        fs.insert_file("/wt/fix/plan.md", b"mine".to_vec()).await;
        fs.with_git_state(Path::new("/inner/.git"), false, |state| {
            state
                .worktrees_requiring_force_delete
                .insert(PathBuf::from("/wt/fix/repos/inner"));
        })
        .expect("the clone's repository");
        fs.with_git_state(Path::new("/outer/.git"), false, |state| {
            state
                .worktrees_requiring_force_delete
                .insert(PathBuf::from("/wt/fix"));
        })
        .expect("the outer repository");

        delete_fix(&panel, &mut cx);
        let uncommitted = delete_question(&multi_workspace, &mut cx).expect("a warning");
        assert!(uncommitted.contains("\nplan.md"), "{uncommitted}");
        assert!(
            uncommitted.contains("\nrepos/inner/notes.md"),
            "{uncommitted}"
        );
        assert_eq!(
            uncommitted.matches("repos/inner/notes.md").count(),
            1,
            "the outer repository does not name what the nested one does: {uncommitted}"
        );
        confirm_delete(&mut cx);
        cx.run_until_parked();

        assert!(!cx.has_pending_prompt(), "one question, already answered");
        assert!(!fs.is_dir(Path::new("/wt/fix")).await);
        assert!(
            !fs.is_dir(Path::new("/inner/.git/worktrees/fix-inner"))
                .await
        );
        assert_nothing_left_of_fix(&multi_workspace, &mut cx);
    }

    /// A checkout whose git directory now belongs to another worktree cannot
    /// be removed through git or checked for changes, and removing it must
    /// not touch the worktree that took the directory over.
    #[gpui::test]
    async fn a_checkout_that_lost_its_git_directory_goes_with_the_worktree(
        cx: &mut TestAppContext,
    ) {
        let (fs, multi_workspace, _fix, panel, mut cx) =
            worktree_with_a_nested_repository(cx).await;
        fs.add_linked_worktree_for_repo(
            Path::new("/inner/.git"),
            false,
            worktree("/wt/other/repos/inner", "reused", false),
        )
        .await;
        fs.insert_tree(
            "/wt/fix/repos/stale",
            json!({ ".git": "gitdir: /inner/.git/worktrees/reused", "file.txt": "hi" }),
        )
        .await;

        delete_fix(&panel, &mut cx);
        let uncommitted = delete_question(&multi_workspace, &mut cx).expect("a warning");
        assert!(
            uncommitted.contains("Could not be checked for uncommitted files"),
            "{uncommitted}"
        );
        assert!(uncommitted.contains("repos/stale"), "{uncommitted}");
        confirm_delete(&mut cx);
        cx.run_until_parked();

        assert!(!cx.has_pending_prompt());
        assert!(!fs.is_dir(Path::new("/wt/fix")).await);
        assert!(
            fs.is_dir(Path::new("/inner/.git/worktrees/reused")).await,
            "the other worktree keeps its git directory"
        );
        assert_nothing_left_of_fix(&multi_workspace, &mut cx);
    }

    #[gpui::test]
    async fn a_long_list_of_uncommitted_files_is_cut_short(cx: &mut TestAppContext) {
        let (fs, multi_workspace, _fix, panel, mut cx) =
            worktree_with_a_nested_repository(cx).await;
        fs.set_head_and_index_for_repo(
            Path::new("/wt/fix/.git"),
            &[("file.txt", "hi".to_string())],
        );
        fs.set_head_and_index_for_repo(
            Path::new("/wt/fix/repos/inner/.git"),
            &[("file.txt", "hi".to_string())],
        );
        for index in 0..LISTED_UNCOMMITTED_FILES + 3 {
            fs.insert_file(format!("/wt/fix/new-{index:02}.md"), b"mine".to_vec())
                .await;
        }

        delete_fix(&panel, &mut cx);
        let uncommitted = delete_question(&multi_workspace, &mut cx).expect("a warning");
        assert_eq!(
            uncommitted.matches("new-").count(),
            LISTED_UNCOMMITTED_FILES
        );
        assert!(uncommitted.ends_with("…and 3 more"), "{uncommitted}");
    }

    /// Whatever else shows the worktree goes with it: a workspace opened at
    /// the nested repository, and a project made of the worktree itself —
    /// what a workspace of a deleted folder turns into.
    #[gpui::test]
    async fn deleting_leaves_no_workspace_or_project_behind(cx: &mut TestAppContext) {
        let (fs, multi_workspace, _fix, panel, mut cx) =
            worktree_with_a_nested_repository(cx).await;
        let nested_project =
            Project::test(fs.clone(), ["/wt/fix/repos/inner".as_ref()], &mut cx).await;
        multi_workspace.update_in(&mut cx, |multi_workspace, window, cx| {
            multi_workspace.test_add_workspace(nested_project, window, cx);
            multi_workspace.test_add_project_group(ProjectGroup {
                key: ProjectGroupKey::new(None, PathList::new(&[PathBuf::from("/wt/fix")])),
                workspaces: Vec::new(),
                expanded: true,
            });
        });
        cx.run_until_parked();

        delete_fix(&panel, &mut cx);
        confirm_delete(&mut cx);
        cx.run_until_parked();

        assert!(!fs.is_dir(Path::new("/wt/fix")).await);
        assert_nothing_left_of_fix(&multi_workspace, &mut cx);
    }

    /// Clicking a worktree that is not open goes straight to it: the window
    /// switches once, to that worktree, never by way of another worktree of
    /// the same repository — the flash that left you in the wrong one — and
    /// the "Opening…" dialog is gone once it has.
    #[gpui::test]
    async fn opening_a_worktree_goes_straight_to_it(cx: &mut TestAppContext) {
        let (fs, multi_workspace, workspaces, panels, mut cx) = worktree_panels(cx, 1).await;
        fs.insert_tree("/outer", json!({ ".git": {}, "file.txt": "hi" }))
            .await;
        fs.add_linked_worktree_for_repo(
            Path::new("/outer/.git"),
            false,
            worktree("/wt/fix", "fix", false),
        )
        .await;
        fs.insert_file("/wt/fix/file.txt", b"hi".to_vec()).await;
        let outer_project = Project::test(fs.clone(), ["/outer".as_ref()], &mut cx).await;
        let outer = multi_workspace.update_in(&mut cx, |multi_workspace, window, cx| {
            multi_workspace.test_add_workspace(outer_project, window, cx)
        });
        cx.run_until_parked();
        // Looking at another project entirely.
        let elsewhere = workspaces[0].clone();
        multi_workspace.update_in(&mut cx, |multi_workspace, window, cx| {
            multi_workspace.activate(elsewhere.clone(), None, window, cx);
        });
        cx.run_until_parked();

        let shown = Rc::new(RefCell::new(Vec::new()));
        let _subscription = cx.update(|_, cx| {
            let shown = shown.clone();
            cx.subscribe(&multi_workspace, move |multi_workspace, event, cx| {
                if let MultiWorkspaceEvent::ActiveWorkspaceChanged { .. } = event {
                    shown
                        .borrow_mut()
                        .push(multi_workspace.read(cx).workspace().clone());
                }
            })
        });

        let key = outer.read_with(&mut cx, |workspace, cx| workspace.project_group_key(cx));
        panels[0].update_in(&mut cx, |panel, window, cx| {
            panel.open_worktree(
                key,
                PathBuf::from("/wt/fix"),
                "fix".into(),
                None,
                window,
                cx,
            );
        });
        cx.run_until_parked();

        let shown = shown.borrow().clone();
        assert_eq!(shown.len(), 1, "one switch, not two");
        let fix = shown.first().cloned().expect("a switch");
        assert_ne!(fix, outer, "not by way of the repository's other worktree");
        fix.read_with(&mut cx, |workspace, cx| {
            assert_eq!(
                workspace
                    .project()
                    .read(cx)
                    .worktree_paths(cx)
                    .ordered_pairs()
                    .next()
                    .map(|(_, own)| own.clone()),
                Some(PathBuf::from("/wt/fix"))
            );
        });
        elsewhere.read_with(&mut cx, |workspace, cx| {
            assert!(
                workspace.active_modal::<OpeningWorktree>(cx).is_none(),
                "the dialog is gone once the worktree is showing"
            );
        });
    }

    /// A worktree asked for with only an issue is named, titled and linked the
    /// way the name dialog does it with that issue linked; text that is not a
    /// branch name becomes the title and a name is made from it.
    #[gpui::test]
    async fn a_worktree_created_from_outside_the_panel_is_named_like_the_dialog_names_it(
        cx: &mut TestAppContext,
    ) {
        let (fs, multi_workspace, _workspaces, panels, mut cx) = worktree_panels(cx, 0).await;
        fs.insert_tree("/outer", json!({ ".git": {}, "file.txt": "hi" }))
            .await;
        let project = Project::test(fs.clone(), ["/outer".as_ref()], &mut cx).await;
        let outer = multi_workspace.update_in(&mut cx, |multi_workspace, window, cx| {
            multi_workspace.test_add_workspace(project, window, cx)
        });
        cx.run_until_parked();
        let key = outer.read_with(&mut cx, |workspace, cx| workspace.project_group_key(cx));

        let created = panels[0].update_in(&mut cx, |panel, window, cx| {
            panel.create_worktree_in_project(
                Path::new("/outer"),
                None,
                None,
                None,
                Some(an_issue("RB-116")),
                false,
                false,
                window,
                cx,
            )
        });
        cx.run_until_parked();
        let path = created.await.expect("the worktree is created");
        let (expected, _) = new_worktree(&key, home_dir(), "dev/rb-116-legal-entities");
        assert_eq!(path, expected, "named after the issue's Linear branch");
        let metadata = cx.update(|_, cx| WorktreeMetadataStore::global(cx).read(cx).get(&path, cx));
        assert_eq!(
            metadata.issue.map(|issue| issue.identifier).as_deref(),
            Some("RB-116")
        );
        assert_eq!(
            metadata.title.as_deref(),
            Some("Legal entities carry their own logo")
        );

        let created = panels[0].update_in(&mut cx, |panel, window, cx| {
            panel.create_worktree_in_project(
                Path::new("/outer"),
                None,
                Some("Fix the login redirect".into()),
                None,
                None,
                false,
                false,
                window,
                cx,
            )
        });
        cx.run_until_parked();
        let path = created.await.expect("the worktree is created");
        let (expected, _) = new_worktree(&key, home_dir(), "fix-the-login-redirect");
        assert_eq!(path, expected, "a description is made into a name");
        let metadata = cx.update(|_, cx| WorktreeMetadataStore::global(cx).read(cx).get(&path, cx));
        assert_eq!(metadata.title.as_deref(), Some("Fix the login redirect"));

        let created = panels[0].update_in(&mut cx, |panel, window, cx| {
            panel.create_worktree_in_project(
                Path::new("/outer"),
                None,
                None,
                None,
                None,
                false,
                false,
                window,
                cx,
            )
        });
        assert!(created.await.is_err(), "nothing to name it after");
    }

    fn an_issue(identifier: &str) -> Arc<Issue> {
        Arc::new(
            serde_json::from_value(json!({
                "id": "3f2b1c4d-0000-4000-8000-00000000abcd",
                "identifier": identifier,
                "title": "Legal entities carry their own logo",
                "url": "https://linear.app/acme/issue/RB-116",
                "branchName": "dev/rb-116-legal-entities",
                "priority": 0,
                "priorityLabel": "No priority",
                "state": { "id": "s", "name": "Todo", "color": "#e2e2e2", "type": "unstarted" },
                "assignee": null,
                "team": { "id": "t", "key": "RB", "name": "Rentbee" },
                "project": null,
                "cycle": null,
                "labels": { "nodes": [] },
            }))
            .expect("an issue"),
        )
    }

    /// Focusing the panel lands in its filter with what is there selected, so
    /// typing replaces the last filter rather than adding to it.
    #[gpui::test]
    async fn focusing_the_panel_selects_its_filter(cx: &mut TestAppContext) {
        let (_fs, _multi_workspace, workspaces, panels, mut cx) = worktree_panels(cx, 0).await;
        cx.update(|window, cx| {
            let filter = panels[0].read(cx).filter.clone();
            filter.set_text("old", window, cx);
            window.blur(cx);
        });
        workspaces[0].update_in(&mut cx, |workspace, window, cx| {
            workspace.toggle_panel_focus::<WorktreePanel>(window, cx);
        });
        cx.run_until_parked();

        let filter_focused = cx.update(|window, cx| {
            panels[0]
                .read(cx)
                .filter
                .focus_handle(cx)
                .is_focused(window)
        });
        assert!(filter_focused, "the filter has focus");
        cx.simulate_input("new");
        let text = cx.update(|_, cx| panels[0].read(cx).filter.text(cx));
        assert_eq!(text, "new");
    }

    /// A worktree named after a branch that already exists asks first, and
    /// using the branch checks it out rather than failing to make a new one.
    #[gpui::test]
    async fn a_worktree_for_an_existing_branch_asks_first(cx: &mut TestAppContext) {
        let (fs, multi_workspace, _workspaces, panels, mut cx) = worktree_panels(cx, 0).await;
        fs.insert_tree("/outer", json!({ ".git": {}, "file.txt": "hi" }))
            .await;
        fs.with_git_state(Path::new("/outer/.git"), false, |state| {
            state.branches.insert("rb-174".into());
        })
        .expect("the outer repository");
        let project = Project::test(fs.clone(), ["/outer".as_ref()], &mut cx).await;
        let outer = multi_workspace.update_in(&mut cx, |multi_workspace, window, cx| {
            multi_workspace.test_add_workspace(project.clone(), window, cx)
        });
        cx.run_until_parked();
        let key = outer.read_with(&mut cx, |workspace, cx| workspace.project_group_key(cx));
        let repository = project.read_with(&mut cx, |project, cx| {
            project.active_repository(cx).expect("the outer repository")
        });

        panels[0].update_in(&mut cx, |panel, window, cx| {
            panel.create_worktree(
                outer.clone(),
                repository,
                key.clone(),
                "rb-174".into(),
                None,
                None,
                false,
                window,
                cx,
            );
        });
        cx.run_until_parked();

        let (title, _) = cx.pending_prompt().expect("a question about the branch");
        assert_eq!(title, "A branch named “rb-174” already exists.");
        cx.simulate_prompt_answer("Use Existing Branch");
        cx.run_until_parked();

        let (path, _) = new_worktree(&key, home_dir(), "rb-174");
        assert!(
            fs.is_dir(&path).await,
            "the worktree was made on the branch"
        );
    }

    /// A new worktree's branch starts from the default branch as the remote
    /// has it, not from whatever the repository it is made in has checked out.
    #[gpui::test]
    async fn a_new_branch_starts_from_the_default_branch(cx: &mut TestAppContext) {
        let (fs, multi_workspace, _workspaces, panels, mut cx) = worktree_panels(cx, 0).await;
        fs.insert_tree("/outer", json!({ ".git": {}, "file.txt": "hi" }))
            .await;
        fs.with_git_state(Path::new("/outer/.git"), false, |state| {
            state.current_branch_name = Some("rb-157".into());
            state.refs.insert("HEAD".into(), "feature-tip".into());
            state
                .refs
                .insert("origin/main".into(), "latest-main".into());
        })
        .expect("the outer repository");
        let project = Project::test(fs.clone(), ["/outer".as_ref()], &mut cx).await;
        let outer = multi_workspace.update_in(&mut cx, |multi_workspace, window, cx| {
            multi_workspace.test_add_workspace(project.clone(), window, cx)
        });
        cx.run_until_parked();
        let key = outer.read_with(&mut cx, |workspace, cx| workspace.project_group_key(cx));
        let repository = project.read_with(&mut cx, |project, cx| {
            project.active_repository(cx).expect("the outer repository")
        });

        panels[0].update_in(&mut cx, |panel, window, cx| {
            panel.create_worktree(
                outer.clone(),
                repository,
                key.clone(),
                "rb-175".into(),
                None,
                None,
                false,
                window,
                cx,
            );
        });
        cx.run_until_parked();

        let start = fs
            .with_git_state(Path::new("/outer/.git"), false, |state| {
                state.refs.get("refs/heads/rb-175").cloned()
            })
            .expect("the outer repository");
        assert_eq!(start.as_deref(), Some("latest-main"));
    }

    /// A worktree made for an issue remembers the issue by Linear's own id,
    /// which outlives the branch name's copy of its identifier, and gets the
    /// colour its project's other worktrees are not using.
    #[gpui::test]
    async fn a_new_worktree_remembers_its_issue_and_gets_its_own_colour(cx: &mut TestAppContext) {
        let (fs, multi_workspace, workspaces, panels, mut cx) = worktree_panels(cx, 0).await;
        fs.insert_tree("/outer", json!({ ".git": {}, "file.txt": "hi" }))
            .await;
        let project = Project::test(fs.clone(), ["/outer".as_ref()], &mut cx).await;
        let outer = multi_workspace.update_in(&mut cx, |multi_workspace, window, cx| {
            multi_workspace.test_add_workspace(project.clone(), window, cx)
        });
        cx.run_until_parked();
        let key = outer.read_with(&mut cx, |workspace, cx| workspace.project_group_key(cx));
        let repository = project.read_with(&mut cx, |project, cx| {
            project.active_repository(cx).expect("the outer repository")
        });

        panels[0].update_in(&mut cx, |panel, window, cx| {
            panel.create_worktree(
                outer.clone(),
                repository,
                key.clone(),
                "dev/rb-116-legal-entities".into(),
                None,
                Some(an_issue("RB-116")),
                false,
                window,
                cx,
            );
        });
        cx.run_until_parked();

        let (path, _) = new_worktree(&key, home_dir(), "dev/rb-116-legal-entities");
        let (metadata, sibling_hue) = cx.update(|_, cx| {
            let store = WorktreeMetadataStore::global(cx);
            let store = store.read(cx);
            let outer = PathBuf::from("/outer");
            (store.get(&path, cx), store.get(&outer, cx).hue_for(&outer))
        });
        assert_eq!(
            metadata.issue,
            Some(LinkedIssue {
                id: "3f2b1c4d-0000-4000-8000-00000000abcd".into(),
                identifier: "RB-116".into(),
            })
        );
        let hue = metadata.hue.expect("a colour chosen when it was made");
        assert_ne!(
            hue, sibling_hue,
            "not the colour the project's main checkout has"
        );

        let linked = panels[0].read_with(&mut cx, |panel, cx| {
            panel
                .tree(cx)
                .into_iter()
                .flat_map(|row| row.worktrees)
                .find(|worktree| worktree.root.as_deref() == Some(path.as_path()))
                .and_then(|worktree| worktree.linked_issue)
        });
        assert_eq!(
            linked.map(|linked| linked.identifier).as_deref(),
            Some("RB-116"),
            "the row knows its issue without reading the branch name"
        );
        drop(workspaces);
    }

    /// Right-clicking a worktree opens its menu, which draws, delete and all.
    #[gpui::test]
    async fn the_row_menu_opens(cx: &mut TestAppContext) {
        let (_fs, _multi_workspace, _fix, panel, mut cx) =
            worktree_with_a_nested_repository(cx).await;
        panel.update_in(&mut cx, |panel, window, cx| {
            let delete = panel
                .tree(cx)
                .into_iter()
                .flat_map(|row| row.worktrees)
                .find(|worktree| worktree.root.as_deref() == Some(Path::new("/wt/fix")))
                .and_then(|worktree| Some((worktree.repository?, worktree.name)));
            assert!(delete.is_some(), "a linked worktree can be deleted");
            panel.deploy_row_menu(
                PathBuf::from("/wt/fix"),
                Some("RB-116".into()),
                delete,
                gpui::point(px(10.), px(10.)),
                window,
                cx,
            );
        });
        cx.run_until_parked();
        panel.read_with(&mut cx, |panel, _| assert!(panel.context_menu.is_some()));
    }

    #[test]
    fn a_project_icon_survives_being_stored_by_name() {
        for (icon, _) in PROJECT_ICONS {
            let name: &'static str = icon.into();
            assert_eq!(project_icon(Some(name)), icon);
        }
        assert_eq!(project_icon(None), IconName::Folder);
        assert_eq!(project_icon(Some("no_such_icon")), IconName::Folder);
    }

    #[test]
    fn git_s_reason_is_what_the_warning_says() {
        let error = anyhow::anyhow!(
            "Git command failed:\nfatal: '/wt/fix' contains modified or untracked files, use --force to delete it\n\n"
        );
        assert_eq!(
            git_reason(&error),
            "'/wt/fix' contains modified or untracked files, use --force to delete it"
        );
    }

    /// Asking git again about a project with nothing open keeps its rows on
    /// screen until the answer lands; dropping them for the length of the scan
    /// is the panel flickering once a minute.
    #[gpui::test]
    async fn a_closed_project_keeps_its_rows_while_it_is_asked_again(cx: &mut TestAppContext) {
        let (fs, multi_workspace, _workspaces, panels, mut cx) = worktree_panels(cx, 1).await;
        fs.insert_tree("/closed", json!({ ".git": {}, "file.txt": "hi" }))
            .await;
        fs.add_linked_worktree_for_repo(
            Path::new("/closed/.git"),
            false,
            worktree("/wt/closed-fix", "closed-fix", false),
        )
        .await;
        let closed = ProjectGroupKey::new(None, PathList::new(&[PathBuf::from("/closed")]));
        multi_workspace.update(&mut cx, |multi_workspace, _| {
            multi_workspace.test_add_project_group(ProjectGroup {
                key: closed.clone(),
                workspaces: Vec::new(),
                expanded: true,
            });
        });
        panels[0].update(&mut cx, |panel, cx| {
            panel.discover(&[(None, PathBuf::from("/closed"))], cx);
        });
        cx.run_until_parked();

        let closed_rows = |panel: &WorktreePanel, cx: &App| {
            panel
                .tree(cx)
                .into_iter()
                .filter(|row| row.key.matches(&closed))
                .map(|row| row.worktrees.len())
                .sum::<usize>()
        };
        let before = panels[0].read_with(&mut cx, |panel, cx| closed_rows(panel, cx));
        assert!(before > 0, "the closed project's worktrees were found");

        panels[0].update(&mut cx, |panel, cx| {
            panel.rediscover(Some(PathBuf::from("/closed")), cx);
            panel.discover(&[(None, PathBuf::from("/closed"))], cx);
        });
        let during = panels[0].read_with(&mut cx, |panel, cx| closed_rows(panel, cx));
        assert_eq!(during, before, "the rows stay while git is asked again");

        cx.run_until_parked();
        let after = panels[0].read_with(&mut cx, |panel, cx| closed_rows(panel, cx));
        assert_eq!(after, before);
    }

    #[gpui::test]
    async fn a_hidden_project_leaves_the_panel_unless_it_is_on_screen(cx: &mut TestAppContext) {
        let (fs, multi_workspace, _workspaces, panels, mut cx) = worktree_panels(cx, 1).await;
        fs.insert_tree("/closed", json!({ ".git": {}, "file.txt": "hi" }))
            .await;
        let closed = ProjectGroupKey::new(None, PathList::new(&[PathBuf::from("/closed")]));
        multi_workspace.update(&mut cx, |multi_workspace, _| {
            multi_workspace.test_add_project_group(ProjectGroup {
                key: closed.clone(),
                workspaces: Vec::new(),
                expanded: true,
            });
        });
        cx.run_until_parked();

        let shown_and_hidden = |hidden: &HiddenProjects, cx: &mut VisualTestContext| {
            panels[0].read_with(cx, |panel, cx| {
                let (shown, hidden) = split_hidden(panel.tree(cx), hidden);
                let names = |rows: Vec<RepositoryRow>| {
                    rows.into_iter()
                        .map(|row| row.key.matches(&closed))
                        .collect::<Vec<_>>()
                };
                (names(shown), names(hidden))
            })
        };

        let (shown, hidden) = shown_and_hidden(&HiddenProjects::default(), &mut cx);
        assert!(shown.contains(&true), "nothing hidden shows every project");
        assert!(hidden.is_empty());

        let (shown, hidden) =
            shown_and_hidden(&HiddenProjects(vec![project_id(&closed)]), &mut cx);
        assert!(!shown.contains(&true), "the hidden project leaves the list");
        assert!(shown.contains(&false), "the others stay");
        assert_eq!(hidden, vec![true]);

        let on_screen = panels[0].read_with(&mut cx, |panel, cx| {
            panel
                .tree(cx)
                .into_iter()
                .find(|row| row.worktrees.iter().any(|worktree| worktree.is_active))
                .map(|row| project_id(&row.key))
        });
        let on_screen = on_screen.expect("the window shows a worktree");
        let (shown, hidden) = shown_and_hidden(&HiddenProjects(vec![on_screen]), &mut cx);
        assert!(hidden.is_empty(), "the project on screen is never hidden");
        assert_eq!(shown.len(), 2);
    }

    /// A worktree of a project with nothing open has no workspace to switch
    /// from, so clicking it opens it as a workspace of its own — under the
    /// project it was clicked in, rather than as a second project.
    #[gpui::test]
    async fn opening_a_worktree_of_a_closed_project_keeps_it_in_that_project(
        cx: &mut TestAppContext,
    ) {
        let (fs, multi_workspace, _workspaces, panels, mut cx) = worktree_panels(cx, 1).await;
        fs.create_dir("/closed".as_ref()).await.expect("repo dir");
        fs.insert_file("/closed/file.txt", b"hi".to_vec()).await;

        let closed = ProjectGroupKey::new(None, PathList::new(&[PathBuf::from("/closed")]));
        multi_workspace.update(&mut cx, |multi_workspace, _| {
            multi_workspace.test_add_project_group(ProjectGroup {
                key: closed.clone(),
                workspaces: Vec::new(),
                expanded: true,
            });
        });

        panels[0].update_in(&mut cx, |panel, window, cx| {
            panel.open_worktree(
                closed.clone(),
                PathBuf::from("/closed"),
                "closed".into(),
                None,
                window,
                cx,
            );
        });
        cx.run_until_parked();

        multi_workspace.read_with(&mut cx, |multi_workspace, cx| {
            let opened = multi_workspace
                .workspaces()
                .any(|workspace| workspace.read(cx).project_group_key(cx).matches(&closed));
            assert!(opened, "the project now has a workspace in the window");
        });
    }

    /// A branch keeps every pull request ever opened from it, so the rows have
    /// to pick one. The newest wins, unless an older one is still open.
    #[gpui::test]
    fn an_open_pull_request_outranks_an_older_merged_one() {
        // Newest first, as `gh` answers.
        let states = by_branch(vec![
            pull_request("feature/reopened", PullRequestState::Merged),
            pull_request("feature/reopened", PullRequestState::Open),
            pull_request("feature/done", PullRequestState::Merged),
            pull_request("feature/done", PullRequestState::Closed),
            pull_request("feature/draft", PullRequestState::Draft),
        ]);

        assert_eq!(
            states.get("feature/reopened"),
            Some(&PullRequestState::Open),
            "a branch with something still open on it is open"
        );
        assert_eq!(
            states.get("feature/done"),
            Some(&PullRequestState::Merged),
            "otherwise the newest is the one the row is about"
        );
        assert_eq!(states.get("feature/draft"), Some(&PullRequestState::Draft));
        assert_eq!(states.get("feature/never"), None);
    }

    /// A panel takes the shared width every time it draws, not once when it is
    /// built: a worktree comes forward long after its panel was made, and that
    /// is exactly the moment it has to agree with the one you just left.
    #[gpui::test]
    async fn a_panel_matches_the_shared_width_on_every_draw(cx: &mut TestAppContext) {
        let (_fs, _multi_workspace, workspaces, panels, mut cx) = worktree_panels(cx, 1).await;

        let width_of = |cx: &mut VisualTestContext| {
            workspaces[0].read_with(cx, |workspace, cx| {
                workspace
                    .dock_at_position(DockPosition::Left)
                    .read(cx)
                    .stored_panel_size_state(&panels[0])
                    .and_then(|state| state.size)
            })
        };

        // The panel has drawn once already, which is what seeds the shared
        // width from whatever the first worktree was wearing.
        let seeded = cx.update(|_window, cx| shared_width(cx));
        assert!(
            seeded.is_some(),
            "the first draw sets the width the rest take"
        );

        // As if the user had dragged another worktree's panel wider.
        let wider = PanelSizeState {
            size: Some(px(420.)),
            flex: None,
        };
        cx.update(|_window, cx| set_shared_width(wider, cx));
        cx.run_until_parked();

        assert_ne!(width_of(&mut cx), Some(px(420.)), "nothing has drawn yet");

        cx.update(|window, cx| {
            panels[0].update(cx, |panel, cx| {
                panel.match_shared_width(window, cx);
            });
        });
        cx.run_until_parked();

        assert_eq!(
            width_of(&mut cx),
            Some(px(420.)),
            "drawing again is what makes this worktree agree with the others"
        );
    }

    /// The dock calls `size_state_changed` from inside its own update, so
    /// anything that reads the dock there is a double lease — which is a
    /// panic, and was a crash on every drag of the panel's edge.
    #[gpui::test]
    async fn resizing_does_not_read_the_dock_that_is_resizing(cx: &mut TestAppContext) {
        let (_fs, _multi_workspace, workspaces, _panels, mut cx) = worktree_panels(cx, 1).await;

        // The real drag: the dock resizes its active panel, which calls back
        // into the panel while the dock is still being updated.
        cx.update(|window, cx| {
            let dock = workspaces[0]
                .read(cx)
                .dock_at_position(DockPosition::Left)
                .clone();
            dock.update(cx, |dock, cx| {
                dock.resize_panel_sizes(Some(px(360.)), None, window, cx);
            });
        });
        cx.run_until_parked();

        assert_eq!(
            cx.update(|_window, cx| shared_width(cx))
                .and_then(|width| width.size),
            Some(px(360.)),
            "the width the drag ended at is the one every worktree takes"
        );
    }

    /// Dragging the edge publishes that width to every other worktree.
    #[gpui::test]
    async fn resizing_the_panel_sets_the_width_every_worktree_takes(cx: &mut TestAppContext) {
        let (_fs, _multi_workspace, workspaces, panels, mut cx) = worktree_panels(cx, 1).await;

        let wider = PanelSizeState {
            size: Some(px(400.)),
            flex: None,
        };
        cx.update(|window, cx| {
            let dock = workspaces[0]
                .read(cx)
                .dock_at_position(DockPosition::Left)
                .clone();
            dock.update(cx, |dock, cx| {
                dock.set_panel_size_state(&panels[0], wider, cx);
            });
            panels[0].update(cx, |panel, cx| {
                panel.size_state_changed(window, cx);
            });
        });
        cx.run_until_parked();

        assert_eq!(
            cx.update(|_window, cx| shared_width(cx)),
            Some(wider),
            "the width the user chose is the one every worktree now takes"
        );
    }

    #[gpui::test]
    fn the_filter_matches_the_way_every_other_fuzzy_filter_does() {
        assert!(matches_filter("data-hub", "dh"), "initials of the words");
        assert!(matches_filter("data-hub", "hub"), "a run of characters");
        assert!(matches_filter("data-hub", "DATA"), "case is ignored");
        assert!(
            matches_filter("fix-inefficient-job-log-insertion", "fjli"),
            "letters in order, anywhere"
        );
        assert!(
            matches_filter("anything", ""),
            "an empty filter is no filter"
        );

        assert!(!matches_filter("data-hub", "hd"), "order matters");
        assert!(!matches_filter("data-hub", "datax"));
    }

    /// The colour comes off the worktree's *branch*, not the name in the row:
    /// a worktree's directory and its branch need not agree — Bench flattens a
    /// slash when it names a directory, and a worktree made by hand can be
    /// called anything — so matching on the row's name would colour by
    /// coincidence. Here the row says `closed-fix` and the branch is `fix`.
    #[gpui::test]
    async fn a_worktree_is_coloured_by_its_branchs_pull_request(cx: &mut TestAppContext) {
        let (fs, multi_workspace, _workspaces, panels, mut cx) = worktree_panels(cx, 1).await;
        fs.create_dir("/closed".as_ref()).await.expect("repo dir");
        fs.create_dir("/closed/.git".as_ref()).await.expect(".git");
        fs.add_linked_worktree_for_repo(
            Path::new("/closed/.git"),
            false,
            worktree("/closed-fix", "fix", false),
        )
        .await;

        let closed = ProjectGroupKey::new(None, PathList::new(&[PathBuf::from("/closed")]));
        multi_workspace.update(&mut cx, |multi_workspace, _| {
            multi_workspace.test_add_project_group(ProjectGroup {
                key: closed,
                workspaces: Vec::new(),
                expanded: true,
            });
        });

        let panel = panels[0].clone();
        panel.update(&mut cx, |panel, cx| {
            let roots = panel.closed_project_roots(cx);
            panel.discover(&roots, cx);
        });
        cx.run_until_parked();

        // What a scan of the project would have left behind.
        cx.update(|_window, cx| {
            record_scan(cx, |scans| {
                scans.pull_requests.insert(
                    PathBuf::from("/closed"),
                    PullRequestScan::Found {
                        by_branch: HashMap::from_iter([(
                            SharedString::from("fix"),
                            PullRequestState::Merged,
                        )]),
                        at: Instant::now(),
                        _refresh: None,
                    },
                );
            });
        });

        let states = panel.read_with(&mut cx, |panel, cx| {
            panel
                .tree(cx)
                .into_iter()
                .flat_map(|row| row.worktrees)
                .map(|worktree| (worktree.name.to_string(), worktree.pull_request))
                .collect::<Vec<_>>()
        });

        assert_eq!(
            states,
            vec![
                ("main".to_owned(), None),
                ("closed-fix".to_owned(), Some(PullRequestState::Merged)),
                ("main".to_owned(), None),
            ],
            "only the worktree on the branch with the pull request is coloured"
        );
    }

    /// A project that keeps other repositories inside it — clones under a
    /// `repos/` folder — lists only its own worktrees. The nested repositories
    /// are still in the project for the editor and language servers, but their
    /// worktrees belong to them, not to the project.
    #[gpui::test]
    async fn repositories_nested_in_a_project_do_not_add_worktrees(cx: &mut TestAppContext) {
        let (fs, multi_workspace, _workspaces, panels, mut cx) = worktree_panels(cx, 0).await;
        fs.insert_tree(
            "/outer",
            json!({
                ".git": {},
                "file.txt": "hi",
                "repos": {
                    "inner": {
                        ".git": {},
                        "file.txt": "hi",
                    },
                },
            }),
        )
        .await;
        fs.add_linked_worktree_for_repo(
            Path::new("/outer/.git"),
            false,
            worktree("/outer-fix", "fix", false),
        )
        .await;
        fs.add_linked_worktree_for_repo(
            Path::new("/outer/repos/inner/.git"),
            false,
            worktree("/inner-fix", "inner-fix", false),
        )
        .await;

        let project = Project::test(fs.clone(), ["/outer".as_ref()], &mut cx).await;
        multi_workspace.update_in(&mut cx, |multi_workspace, window, cx| {
            multi_workspace.test_add_workspace(project.clone(), window, cx)
        });
        cx.run_until_parked();

        let repositories = project.read_with(&mut cx, |project, cx| project.repositories(cx).len());
        assert_eq!(
            repositories, 2,
            "the nested repository is still part of the project"
        );

        let rows = panels[0].read_with(&mut cx, |panel, cx| {
            panel
                .tree(cx)
                .into_iter()
                .map(|row| {
                    let worktrees: Vec<String> = row
                        .worktrees
                        .iter()
                        .map(|worktree| worktree.name.to_string())
                        .collect();
                    (row.name.to_string(), worktrees)
                })
                .collect::<Vec<_>>()
        });

        assert_eq!(
            rows,
            vec![(
                "outer".to_owned(),
                vec!["main".to_owned(), "outer-fix".to_owned()]
            )]
        );
    }

    /// A repository with no linked worktrees has a checkout of its own all
    /// the same, which is where the project's icon is kept.
    #[gpui::test]
    async fn a_repository_without_linked_worktrees_has_its_own_checkout(cx: &mut TestAppContext) {
        let (fs, multi_workspace, _workspaces, panels, mut cx) = worktree_panels(cx, 0).await;
        fs.insert_tree("/solo", json!({ ".git": {}, "file.txt": "hi" }))
            .await;

        let project = Project::test(fs.clone(), ["/solo".as_ref()], &mut cx).await;
        multi_workspace.update_in(&mut cx, |multi_workspace, window, cx| {
            multi_workspace.test_add_workspace(project.clone(), window, cx)
        });
        cx.run_until_parked();

        let rows = panels[0].read_with(&mut cx, |panel, cx| {
            panel
                .tree(cx)
                .into_iter()
                .flat_map(|row| row.worktrees)
                .map(|worktree| (worktree.root, worktree.is_main))
                .collect::<Vec<_>>()
        });
        assert_eq!(rows, vec![(Some(PathBuf::from("/solo")), true)]);
    }

    /// The title is stored as typed, trimmed, and an empty one stays empty.
    #[gpui::test]
    async fn editing_a_title_stores_it(cx: &mut TestAppContext) {
        let (_fs, multi_workspace, _fix, panel, mut cx) =
            worktree_with_a_nested_repository(cx).await;
        panel.update_in(&mut cx, |panel, window, cx| {
            panel.edit_title(PathBuf::from("/wt/fix"), window, cx);
        });
        cx.run_until_parked();
        let modal = multi_workspace.update(&mut cx, |multi_workspace, cx| {
            multi_workspace
                .workspace()
                .read(cx)
                .active_modal::<EditTitle>(cx)
                .expect("the title modal")
        });
        modal.update_in(&mut cx, |modal, window, cx| {
            modal
                .title
                .read(cx)
                .editor()
                .clone()
                .set_text("  Fix the login  ", window, cx);
            modal.confirm(&menu::Confirm, window, cx);
        });
        cx.run_until_parked();
        let stored = cx.update(|_, cx| {
            WorktreeMetadataStore::global(cx)
                .read(cx)
                .get(Path::new("/wt/fix"), cx)
        });
        assert_eq!(stored.title.as_deref(), Some("Fix the login"));
    }

    #[test]
    fn the_last_edit_is_said_briefly() {
        assert_eq!(edited_ago(Duration::from_secs(20)), "just now");
        assert_eq!(edited_ago(Duration::from_secs(5 * 60 + 10)), "5m ago");
        assert_eq!(edited_ago(Duration::from_secs(3 * 3600)), "3h ago");
        assert_eq!(edited_ago(Duration::from_secs(2 * 86400)), "2d ago");
        assert_eq!(edited_ago(Duration::from_secs(15 * 86400)), "2w ago");
        assert_eq!(edited_ago(Duration::from_secs(95 * 86400)), "3mo ago");
        assert_eq!(edited_ago(Duration::from_secs(800 * 86400)), "2y ago");
    }

    #[test]
    fn a_worktree_left_alone_for_hours_is_dimmed() {
        const HOUR: u64 = 3600;
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(100 * HOUR);
        let key = ProjectGroupKey::new(None, PathList::new(&[PathBuf::from("/src/bench")]));
        let mut row = a_worktree_row(&key, "fix", false);

        assert!(!is_quiet(&row, now), "nothing known yet");

        row.status.last_edit = at(90 * HOUR);
        assert!(is_quiet(&row, now));

        row.status.last_edit = at(99 * HOUR);
        assert!(!is_quiet(&row, now), "edited an hour ago");

        row.status.last_edit = at(90 * HOUR);
        row.last_active = at(99 * HOUR);
        assert!(!is_quiet(&row, now), "its agent did something an hour ago");

        row.last_active = None;
        row.agents.needs_input = 1;
        assert!(!is_quiet(&row, now), "its agent is waiting on you");

        row.agents.needs_input = 0;
        row.is_active = true;
        assert!(!is_quiet(&row, now), "the window is showing it");
    }

    #[test]
    fn a_renamed_files_old_path_is_not_a_changed_file() {
        let status =
            b"## main...origin/main [ahead 2]\0 M src/main.rs\0R  new.rs\0old.rs\0?? notes/\0";
        let parsed = parse_status(status);
        assert_eq!(parsed.paths, ["src/main.rs", "new.rs", "notes/"]);
        assert_eq!(parsed.ahead_behind, Some((2, 0)));
        assert!(parse_status(b"").paths.is_empty());
    }

    #[test]
    fn a_branch_is_ahead_or_behind_only_with_an_upstream() {
        assert_eq!(
            ahead_behind("main...origin/main [ahead 2, behind 5]"),
            Some((2, 5))
        );
        assert_eq!(ahead_behind("main...origin/main [behind 1]"), Some((0, 1)));
        assert_eq!(ahead_behind("main...origin/main"), Some((0, 0)));
        assert_eq!(ahead_behind("fix-login"), None, "no upstream");
        assert_eq!(ahead_behind("fix...origin/fix [gone]"), None);
        assert_eq!(ahead_behind("HEAD (no branch)"), None);
    }

    #[test]
    fn a_linked_worktree_is_named_without_its_identifier() {
        for (name, identifier, expected) in [
            (
                "RB-146-connect-extras-and-books-by-group",
                "RB-146",
                "connect-extras-and-books-by-group",
            ),
            (
                "dev-rb-152-connect-location-details",
                "RB-152",
                "connect-location-details",
            ),
            (
                "rb-134-new-rentbee-website-v1",
                "RB-134",
                "new-rentbee-website-v1",
            ),
            ("RB-146", "RB-146", "RB-146"),
            ("fix-login", "RB-146", "fix-login"),
            // Only where an identifier starts: not inside another word.
            ("arb-146-thing", "RB-146", "arb-146-thing"),
        ] {
            assert_eq!(
                name_without_identifier(name, identifier).as_ref(),
                expected,
                "{name}"
            );
        }
    }

    /// A clone kept inside a project gets a copy in each of the project's
    /// worktrees, and each copy is a worktree of the clone. Once the clone is
    /// a project of its own, those copies are part of the outer project's
    /// worktrees, not rows of their own — unless the window has one open.
    /// Worktrees a repository keeps inside its own checkout are still listed.
    #[gpui::test]
    async fn worktrees_inside_another_projects_worktree_are_not_listed(cx: &mut TestAppContext) {
        let (fs, multi_workspace, _workspaces, panels, mut cx) = worktree_panels(cx, 0).await;
        fs.insert_tree(
            "/outer",
            json!({
                ".git": {},
                "file.txt": "hi",
                "repos": { "inner": { ".git": {}, "file.txt": "hi" } },
            }),
        )
        .await;
        fs.insert_tree("/work/fix/repos/inner", json!({ "file.txt": "hi" }))
            .await;
        fs.insert_tree("/work/other/repos/inner", json!({ "file.txt": "hi" }))
            .await;
        for (path, branch) in [("/work/fix", "fix"), ("/work/other", "other")] {
            fs.add_linked_worktree_for_repo(
                Path::new("/outer/.git"),
                false,
                worktree(path, branch, false),
            )
            .await;
        }
        for (path, branch) in [
            ("/work/fix/repos/inner", "inner-fix"),
            ("/work/other/repos/inner", "inner-other"),
            ("/outer/repos/inner/.worktrees/own", "own"),
        ] {
            fs.add_linked_worktree_for_repo(
                Path::new("/outer/repos/inner/.git"),
                false,
                worktree(path, branch, false),
            )
            .await;
        }

        for root in ["/outer", "/work/fix/repos/inner"] {
            let project = Project::test(fs.clone(), [root.as_ref()], &mut cx).await;
            multi_workspace.update_in(&mut cx, |multi_workspace, window, cx| {
                multi_workspace.test_add_workspace(project, window, cx)
            });
        }
        cx.run_until_parked();

        let rows = panels[0].read_with(&mut cx, |panel, cx| {
            panel
                .tree(cx)
                .into_iter()
                .map(|row| {
                    let roots: Vec<PathBuf> = row
                        .worktrees
                        .iter()
                        .filter_map(|worktree| worktree.root.clone())
                        .collect();
                    (row.name.to_string(), roots)
                })
                .collect::<Vec<_>>()
        });

        let inner = rows
            .iter()
            .find(|(name, _)| name == "inner")
            .map(|(_, roots)| roots.clone())
            .expect("the inner clone is a project of its own");
        assert!(inner.contains(&PathBuf::from("/outer/repos/inner")));
        assert!(
            inner.contains(&PathBuf::from("/work/fix/repos/inner")),
            "the copy the window has open stays listed"
        );
        assert!(
            inner.contains(&PathBuf::from("/outer/repos/inner/.worktrees/own")),
            "a worktree inside its own repository's checkout stays listed"
        );
        assert!(
            !inner.contains(&PathBuf::from("/work/other/repos/inner")),
            "a copy inside another project's worktree is not a row"
        );
    }

    /// Worktrees other tools made of the same repository are in its worktree
    /// list too. The settings keep them out, but never the repository's own
    /// checkout or a worktree the window has open.
    #[gpui::test]
    async fn worktrees_outside_the_allowed_directories_are_not_listed(cx: &mut TestAppContext) {
        let (fs, multi_workspace, _workspaces, panels, mut cx) = worktree_panels(cx, 0).await;
        fs.insert_tree("/outer", json!({ ".git": {}, "file.txt": "hi" }))
            .await;
        fs.insert_tree("/elsewhere/opened", json!({ "file.txt": "hi" }))
            .await;
        for (path, branch) in [
            ("/bench/outer-fix", "fix"),
            ("/bench/skipped/outer-skip", "skip"),
            ("/elsewhere/outer-old", "old"),
            ("/elsewhere/opened", "opened"),
        ] {
            fs.add_linked_worktree_for_repo(
                Path::new("/outer/.git"),
                false,
                worktree(path, branch, false),
            )
            .await;
        }
        cx.update(|_window, cx| {
            cx.update_global::<SettingsStore, _>(|store, cx| {
                store.update_user_settings(cx, |content| {
                    content.worktree_panel = Some(settings::WorktreePanelSettingsContent {
                        include: Some(vec!["/bench".to_owned()]),
                        exclude: Some(vec!["/bench/skipped".to_owned()]),
                    });
                });
            });
        });

        let project = Project::test(fs.clone(), ["/outer".as_ref()], &mut cx).await;
        multi_workspace.update_in(&mut cx, |multi_workspace, window, cx| {
            multi_workspace.test_add_workspace(project, window, cx)
        });
        let opened = Project::test(fs.clone(), ["/elsewhere/opened".as_ref()], &mut cx).await;
        multi_workspace.update_in(&mut cx, |multi_workspace, window, cx| {
            multi_workspace.test_add_workspace(opened, window, cx)
        });
        cx.run_until_parked();

        let names = panels[0].read_with(&mut cx, |panel, cx| {
            panel
                .tree(cx)
                .into_iter()
                .flat_map(|row| row.worktrees)
                .map(|worktree| worktree.name.to_string())
                .collect::<Vec<_>>()
        });

        assert_eq!(names, vec!["main", "opened", "outer-fix"]);
    }

    #[test]
    fn a_tilde_in_the_settings_is_the_home_of_the_worktrees_host() {
        let settings = WorktreePanelSettings {
            include: vec!["~/bench".to_owned()],
            exclude: vec!["~/bench/skipped".to_owned()],
        };
        let remote_home = Path::new("/home/user");
        assert!(settings.allows(Path::new("/home/user/bench/project/fix"), Some(remote_home)));
        assert!(!settings.allows(
            Path::new("/Users/user/bench/project/fix"),
            Some(remote_home)
        ));
        assert!(!settings.allows(Path::new("/home/user/bench/skipped/fix"), Some(remote_home)));
        assert!(
            settings.allows(Path::new("/home/user/bench/skipped/fix"), None),
            "a host whose home is not known has nothing hidden"
        );
    }

    fn pull_request(head_ref: &str, state: PullRequestState) -> PullRequest {
        PullRequest {
            number: 1,
            title: "Add the thing".into(),
            url: "https://github.com/o/r/pull/1".into(),
            state,
            author: "octocat".into(),
            head_ref: head_ref.to_owned().into(),
        }
    }

    pub(crate) fn worktree(path: &str, branch: &str, is_main: bool) -> GitWorktree {
        GitWorktree {
            path: PathBuf::from(path),
            ref_name: Some(format!("refs/heads/{branch}").into()),
            sha: "deadbeef".into(),
            is_main,
            is_bare: false,
        }
    }

    /// The point of the panel: a worktree you have not opened is still a row,
    /// so you can see it is there and click it.
    #[test]
    fn every_worktree_is_a_row_whether_open_or_not() {
        let linked = vec![
            worktree("/src/bench", "main", true),
            worktree("/src/bench-fix", "fix", false),
            worktree("/src/bench-spike", "spike", false),
        ];
        // Only the main worktree is open in the window.
        let open_roots = vec![Some(PathBuf::from("/src/bench"))];

        let plans = plan_rows(&linked, &open_roots, None);

        assert_eq!(plans.len(), 3, "every worktree of the repository is a row");
        let names: Vec<_> = plans
            .iter()
            .map(|plan| plan.name.clone().unwrap_or_default())
            .collect();
        assert_eq!(names, vec!["main", "bench-fix", "bench-spike"]);
        assert_eq!(plans[0].open, Some(0), "the open worktree knows it is open");
        assert_eq!(plans[1].open, None);
        assert_eq!(plans[2].open, None);
    }

    /// The end-to-end shape of it: two worktrees, a drag in one, a draw in the
    /// other. Together these are what stops the panel jumping on a switch.
    #[gpui::test]
    async fn a_drag_in_one_worktree_reaches_the_other(cx: &mut TestAppContext) {
        let (_fs, _multi_workspace, workspaces, panels, mut cx) = worktree_panels(cx, 2).await;

        // As if the user had dragged the first worktree's panel wider.
        let wider = PanelSizeState {
            size: Some(px(400.)),
            flex: None,
        };
        cx.update(|window, cx| {
            let dock = workspaces[0]
                .read(cx)
                .dock_at_position(DockPosition::Left)
                .clone();
            dock.update(cx, |dock, cx| {
                dock.set_panel_size_state(&panels[0], wider, cx);
            });
            panels[0].update(cx, |panel, cx| {
                panel.size_state_changed(window, cx);
            });
        });
        cx.run_until_parked();

        // Switching to the second worktree draws its panel, which is where it
        // takes the width.
        cx.update(|window, cx| {
            panels[1].update(cx, |panel, cx| {
                panel.match_shared_width(window, cx);
            });
        });
        cx.run_until_parked();

        let width_of = |index: usize, cx: &mut VisualTestContext| {
            workspaces[index].read_with(cx, |workspace, cx| {
                workspace
                    .dock_at_position(DockPosition::Left)
                    .read(cx)
                    .stored_panel_size_state(&panels[index])
                    .and_then(|state| state.size)
            })
        };
        assert_eq!(width_of(0, &mut cx), Some(px(400.)));
        assert_eq!(
            width_of(1, &mut cx),
            Some(px(400.)),
            "the other worktree's panel should have followed"
        );
    }

    /// Worktrees are commonly laid out as `<worktrees>/<name>/<repo>`, so every
    /// one of them ends in the repository's own directory name. The name that
    /// tells them apart is the parent, and finding it needs an anchor —
    /// without one every row in such a repository reads as the repository.
    ///
    /// The anchor cannot come from the worktree list: the snapshot leaves out
    /// the checkout the project is open at, so nothing in the list is marked
    /// as the main worktree.
    #[test]
    fn worktrees_nested_under_their_name_are_named_after_it() {
        // Exactly the shape `git worktree list` reports for a repository
        // opened at its own checkout.
        let linked = vec![
            worktree(
                "/Developer/worktrees/s1-commons/foo/s1-commons",
                "foo",
                false,
            ),
            worktree(
                "/Developer/worktrees/s1-commons/test/s1-commons",
                "test",
                false,
            ),
        ];
        let anchor = Path::new("/Developer/s1-commons");

        let named = |plans: &[RowPlan]| -> Vec<String> {
            plans
                .iter()
                .filter_map(|plan| Some(plan.name.clone()?.to_string()))
                .collect()
        };

        assert_eq!(
            named(&plan_rows(&linked, &[], Some(anchor))),
            vec!["foo", "test"]
        );
        // And what it looked like before the anchor was passed in.
        assert_eq!(
            named(&plan_rows(&linked, &[], None)),
            vec!["s1-commons", "s1-commons"],
            "without an anchor the rows collapse onto the repository name"
        );
    }

    /// The name the user types is the whole answer: it names the directory the
    /// worktree is created in, under one fixed place per project, and the
    /// branch that is created with it.
    #[test]
    fn a_new_worktree_is_its_name_twice_over() {
        let key = ProjectGroupKey::new(None, PathList::new(&[PathBuf::from("/Developer/bench")]));

        let (path, target) = new_worktree(&key, home_dir(), "fix-login");

        assert_eq!(
            path,
            home_dir().join("bench").join("bench").join("fix-login"),
            "`~/bench/<project>/<worktree>`, wherever the repository itself is"
        );
        assert_eq!(
            target,
            CreateWorktreeTarget::NewBranch {
                branch_name: "fix-login".to_owned(),
                // Off whatever is checked out, rather than a branch the user
                // was never asked to pick.
                base_sha: None,
            }
        );
    }

    /// A branch name has its own hierarchy, and `feature/foo` is a name people
    /// want. The branch keeps it; the directory cannot, or the worktree would
    /// sit a level below the others in a directory named after a prefix.
    #[test]
    fn a_branch_name_with_a_slash_keeps_it_and_the_directory_does_not() {
        let key = ProjectGroupKey::new(None, PathList::new(&[PathBuf::from("/Developer/bench")]));

        let (path, target) = new_worktree(&key, home_dir(), "feature/foo");

        assert_eq!(
            path,
            home_dir().join("bench").join("bench").join("feature-foo")
        );
        assert_eq!(
            target,
            CreateWorktreeTarget::NewBranch {
                branch_name: "feature/foo".to_owned(),
                base_sha: None,
            }
        );
    }

    /// What git refuses as a branch name is refused here, so that it is taken
    /// as a description instead of being sent.
    #[test]
    fn a_name_git_would_refuse_is_not_sent() {
        assert!(is_branch_name("fix-login"));
        assert!(is_branch_name("feature/foo"));
        assert!(is_branch_name("feature/foo/bar"));

        assert!(!is_branch_name(""), "nothing to name it after");
        assert!(
            !is_branch_name("/feature"),
            "a ref cannot begin with a slash"
        );
        assert!(!is_branch_name("feature/"), "nor end with one");
        assert!(!is_branch_name("feature//foo"), "nor double one");
        assert!(
            !is_branch_name("feature\\foo"),
            "a backslash is not a separator"
        );
        assert!(
            !is_branch_name("MCP tools for reconciliation"),
            "nor a space"
        );
        assert!(!is_branch_name("-fix"), "it would be read as an option");
        assert!(!is_branch_name("fix..login"));
        assert!(!is_branch_name("fix.lock"));
        assert!(!is_branch_name(".fix"));
        assert!(!is_branch_name("fix."));
        assert!(!is_branch_name("fix@{1}"));
        assert!(!is_branch_name("@"));
    }

    /// A description is not a branch name, but one is made from it.
    #[test]
    fn a_description_becomes_a_name_git_takes() {
        assert_eq!(
            name_from_description("MCP tools for reconciliation"),
            "mcp-tools-for-reconciliation"
        );
        assert_eq!(
            name_from_description("  Fix: the login/logout flow?  "),
            "fix-the-login-logout-flow"
        );
        assert_eq!(
            name_from_description("?? ~~"),
            "",
            "nothing to name it after"
        );

        let long = name_from_description(&"reconcile the ledger ".repeat(20));
        assert!(long.chars().count() <= DESCRIBED_NAME_LENGTH);
        assert!(is_branch_name(&long), "cut between words: {long}");

        let one_word = name_from_description(&"a".repeat(200));
        assert_eq!(one_word.chars().count(), DESCRIBED_NAME_LENGTH);
    }

    /// A project git says nothing about — one that is not a repository, or one
    /// the scan could not reach — is still a checkout the user can open, so its
    /// own path is a row rather than an empty project.
    #[test]
    fn a_project_git_says_nothing_about_is_still_a_row() {
        let plans = plan_rows(&[], &[], Some(Path::new("/src/notes")));

        assert_eq!(plans.len(), 1);
        assert_eq!(plans[0].root.as_deref(), Some(Path::new("/src/notes")));
        assert!(plans[0].is_main, "there is no repository to remove it from");
        assert!(
            plans[0].name.is_none(),
            "nothing named it, so its own directory does"
        );
    }

    /// The checkout the project is open at is missing from the worktree list,
    /// so its row comes from the open workspace instead — and it still has to
    /// be recognised as the repository's own, which is the row git will not
    /// let us delete.
    #[test]
    fn the_open_checkout_is_still_the_main_worktree() {
        let linked = vec![worktree(
            "/Developer/worktrees/s1-commons/test/s1-commons",
            "test",
            false,
        )];
        let anchor = Path::new("/Developer/s1-commons");
        let open_roots = vec![Some(PathBuf::from("/Developer/s1-commons"))];

        let plans = plan_rows(&linked, &open_roots, Some(anchor));

        assert_eq!(plans[0].root.as_deref(), Some(anchor), "and it leads");
        assert!(plans[0].is_main, "so it offers no delete");
        assert!(!plans[1].is_main);
    }

    /// Git will not remove a repository's own checkout, so the row that stands
    /// for it must not offer to.
    #[test]
    fn the_main_worktree_is_marked_undeletable() {
        let linked = vec![
            worktree("/src/bench", "main", true),
            worktree("/src/bench-fix", "fix", false),
        ];

        let plans = plan_rows(&linked, &[], None);

        assert!(plans[0].is_main, "the repository's own checkout leads");
        assert!(!plans[1].is_main);
    }

    /// The repository's own checkout reads as the root of the group, so it
    /// leads regardless of where its name would sort.
    #[test]
    fn the_main_worktree_leads_its_repository() {
        let linked = vec![
            worktree("/src/aardvark", "wip", false),
            worktree("/src/bench", "main", true),
        ];

        let plans = plan_rows(&linked, &[], None);

        assert_eq!(plans[0].root.as_deref(), Some(Path::new("/src/bench")));
        assert_eq!(plans[1].root.as_deref(), Some(Path::new("/src/aardvark")));
    }

    /// Rows are ordered by what exists, not by what is open, so opening a
    /// worktree must not shuffle the row the pointer is over.
    #[test]
    fn opening_a_worktree_does_not_reorder_the_rows() {
        let linked = vec![
            worktree("/src/bench", "main", true),
            worktree("/src/bench-fix", "fix", false),
            worktree("/src/bench-spike", "spike", false),
        ];

        let roots = |plans: &[RowPlan]| -> Vec<Option<PathBuf>> {
            plans.iter().map(|plan| plan.root.clone()).collect()
        };
        let nothing_open = plan_rows(&linked, &[], None);
        let spike_open = plan_rows(&linked, &[Some(PathBuf::from("/src/bench-spike"))], None);

        assert_eq!(roots(&nothing_open), roots(&spike_open));
    }

    /// A workspace the repository's list does not account for — no git
    /// repository, or a root that matches no worktree — is still open in the
    /// window, and a panel that hides it is lying about what is open.
    #[test]
    fn an_open_workspace_is_never_dropped_from_the_panel() {
        let linked = vec![worktree("/src/bench", "main", true)];
        let open_roots = vec![
            Some(PathBuf::from("/src/bench")),
            Some(PathBuf::from("/elsewhere/notes")),
        ];

        let plans = plan_rows(&linked, &open_roots, None);

        assert_eq!(plans.len(), 2);
        let unlisted = plans
            .iter()
            .find(|plan| plan.root.as_deref() == Some(Path::new("/elsewhere/notes")))
            .expect("the open workspace outside the repository's list still has a row");
        assert_eq!(unlisted.open, Some(1));
        assert!(
            unlisted.name.is_none(),
            "it has no worktree to name it, so the project names it instead"
        );
    }

    /// Every open workspace maps to its own index: the row that says "open"
    /// has to be the workspace that is actually showing that worktree, or
    /// clicking a row activates the wrong one.
    #[test]
    fn each_row_points_at_the_workspace_showing_it() {
        let linked = vec![
            worktree("/src/bench", "main", true),
            worktree("/src/bench-fix", "fix", false),
        ];
        // Deliberately not in row order.
        let open_roots = vec![
            Some(PathBuf::from("/src/bench-fix")),
            Some(PathBuf::from("/src/bench")),
        ];

        let plans = plan_rows(&linked, &open_roots, None);

        assert_eq!(plans[0].root.as_deref(), Some(Path::new("/src/bench")));
        assert_eq!(plans[0].open, Some(1));
        assert_eq!(plans[1].root.as_deref(), Some(Path::new("/src/bench-fix")));
        assert_eq!(plans[1].open, Some(0));
    }

    pub(crate) fn a_worktree_row(key: &ProjectGroupKey, name: &str, is_main: bool) -> WorktreeRow {
        WorktreeRow {
            key: key.clone(),
            workspace: None,
            name: SharedString::from(name.to_string()),
            root: Some(PathBuf::from(format!("/src/{name}"))),
            switch_from: None,
            repository: None,
            is_main,
            is_active: false,
            pull_request: None,
            agents: AgentSummary::default(),
            models: Vec::new(),
            processes: Vec::new(),
            branch: None,
            linked_issue: None,
            issue: None,
            title: None,
            status: WorktreeStatus::default(),
            last_active: None,
            phase: None,
            order: None,
        }
    }

    fn a_project(
        name: &str,
        worktrees: impl FnOnce(&ProjectGroupKey) -> Vec<WorktreeRow>,
    ) -> RepositoryRow {
        let key = ProjectGroupKey::new(
            None,
            PathList::new(&[PathBuf::from(format!("/src/{name}"))]),
        );
        RepositoryRow {
            name: SharedString::from(name.to_string()),
            is_open: false,
            repository: None,
            worktrees: worktrees(&key),
            key,
        }
    }

    pub(crate) fn at(seconds: u64) -> Option<SystemTime> {
        Some(SystemTime::UNIX_EPOCH + Duration::from_secs(seconds))
    }

    fn labels(sections: &[Section]) -> Vec<String> {
        sections
            .iter()
            .map(|section| section.label.to_string())
            .collect()
    }

    fn names(section: &Section) -> Vec<String> {
        section
            .worktrees
            .iter()
            .map(|(_, worktree)| worktree.name.to_string())
            .collect()
    }

    /// The default arrangement is the panel as it always was: projects by
    /// name, each led by its own checkout.
    #[test]
    fn by_default_the_panel_is_projects_by_name() {
        let tree = vec![
            a_project("alpha", |key| {
                let mut fix = a_worktree_row(key, "fix", false);
                fix.last_active = at(50);
                vec![a_worktree_row(key, "alpha", true), fix]
            }),
            a_project("beta", |key| vec![a_worktree_row(key, "beta", true)]),
        ];

        let sections = arrange(&tree, Arrangement::default());

        assert_eq!(labels(&sections), ["alpha", "beta"]);
        assert_eq!(names(&sections[0]), ["alpha", "fix"]);
        assert!(sections.iter().all(|section| section.project.is_some()));
    }

    /// Manual order keeps the tree's own order of projects instead of sorting
    /// them by name, and puts a project's dragged worktrees where they were
    /// put, its own checkout still first.
    #[test]
    fn manual_order_follows_the_tree_and_the_stored_positions() {
        let tree = vec![
            a_project("beta", |key| {
                let mut second = a_worktree_row(key, "second", false);
                second.order = Some(1);
                let mut first = a_worktree_row(key, "first", false);
                first.order = Some(0);
                vec![
                    second,
                    a_worktree_row(key, "unplaced", false),
                    first,
                    a_worktree_row(key, "beta", true),
                ]
            }),
            a_project("alpha", |key| vec![a_worktree_row(key, "alpha", true)]),
        ];

        let sections = arrange(
            &tree,
            Arrangement {
                sort_by: SortBy::Manual,
                ..Arrangement::default()
            },
        );

        assert_eq!(labels(&sections), ["beta", "alpha"]);
        assert_eq!(names(&sections[0]), ["beta", "first", "second", "unplaced"]);
    }

    /// Sorting by agent activity puts the project and the worktree an agent
    /// touched last first, and those with no agent after the rest.
    #[test]
    fn agent_activity_brings_the_busiest_forward() {
        let tree = vec![
            a_project("alpha", |key| {
                let mut fix = a_worktree_row(key, "fix", false);
                fix.last_active = at(10);
                vec![a_worktree_row(key, "alpha", true), fix]
            }),
            a_project("beta", |key| {
                let mut old = a_worktree_row(key, "old", false);
                old.last_active = at(20);
                let mut new = a_worktree_row(key, "new", false);
                new.last_active = at(30);
                vec![a_worktree_row(key, "beta", true), old, new]
            }),
            a_project("gamma", |key| vec![a_worktree_row(key, "gamma", true)]),
        ];

        let sections = arrange(
            &tree,
            Arrangement {
                group_by: GroupBy::Project,
                sort_by: SortBy::AgentActivity,
            },
        );

        assert_eq!(labels(&sections), ["beta", "alpha", "gamma"]);
        assert_eq!(names(&sections[0]), ["new", "old", "beta"]);
    }

    /// Recent work counts a file edited as well as an agent at work.
    #[test]
    fn recent_work_counts_edits_too() {
        let tree = vec![
            a_project("alpha", |key| {
                let mut main = a_worktree_row(key, "alpha", true);
                main.last_active = at(10);
                vec![main]
            }),
            a_project("beta", |key| {
                let mut main = a_worktree_row(key, "beta", true);
                main.status.last_edit = at(20);
                vec![main]
            }),
        ];

        let arranged = |sort_by| {
            labels(&arrange(
                &tree,
                Arrangement {
                    group_by: GroupBy::Project,
                    sort_by,
                },
            ))
        };

        assert_eq!(arranged(SortBy::RecentWork), ["beta", "alpha"]);
        assert_eq!(arranged(SortBy::AgentActivity), ["alpha", "beta"]);
    }

    /// Grouped by agent status, what wants you most comes first and the
    /// worktrees with no agent last, across projects.
    #[test]
    fn agent_status_groups_by_what_wants_you_most() {
        let tree = vec![
            a_project("alpha", |key| {
                let mut working = a_worktree_row(key, "working", false);
                working.agents.working = 1;
                vec![a_worktree_row(key, "alpha", true), working]
            }),
            a_project("beta", |key| {
                let mut asking = a_worktree_row(key, "asking", false);
                asking.agents.needs_input = 1;
                asking.agents.idle = 1;
                let mut idle = a_worktree_row(key, "idle", false);
                idle.agents.idle = 1;
                vec![a_worktree_row(key, "beta", true), asking, idle]
            }),
        ];

        let sections = arrange(
            &tree,
            Arrangement {
                group_by: GroupBy::AgentState,
                sort_by: SortBy::Name,
            },
        );

        assert_eq!(
            labels(&sections),
            ["Needs Input", "Working", "Idle", "No Agent"]
        );
        assert_eq!(names(&sections[3]), ["alpha", "beta"]);
        assert!(sections.iter().all(|section| section.project.is_none()));
    }

    /// Phases go in the order work goes through them, and an agent that has
    /// not said what it is doing is told apart from no agent at all.
    #[test]
    fn agent_phase_groups_in_the_order_work_goes() {
        let tree = vec![a_project("alpha", |key| {
            let mut testing = a_worktree_row(key, "testing", false);
            testing.agents.working = 1;
            testing.phase = Some(Phase::Testing);
            let mut planning = a_worktree_row(key, "planning", false);
            planning.agents.idle = 1;
            planning.phase = Some(Phase::Planning);
            let mut unknown = a_worktree_row(key, "unknown", false);
            unknown.agents.working = 1;
            vec![
                a_worktree_row(key, "alpha", true),
                testing,
                planning,
                unknown,
            ]
        })];

        let sections = arrange(
            &tree,
            Arrangement {
                group_by: GroupBy::AgentPhase,
                sort_by: SortBy::Name,
            },
        );

        assert_eq!(
            labels(&sections),
            ["Planning", "Testing", "Unknown Phase", "No Agent"]
        );
    }

    /// Linear projects are by name with the worktrees that have none last,
    /// and issue statuses lead with what is in progress.
    #[test]
    fn linear_groupings_follow_the_issue() {
        let with_issue = |key: &ProjectGroupKey, name: &str, project: Option<&str>, state: &str| {
            let mut row = a_worktree_row(key, name, false);
            let mut issue = (*an_issue("RB-1")).clone();
            issue.project = project.map(|project| linear::Named {
                id: project.to_string().into(),
                name: project.to_string().into(),
            });
            issue.state.kind = match state {
                "started" => StateType::Started,
                _ => StateType::Unstarted,
            };
            row.issue = Some(Arc::new(issue));
            row
        };
        let tree = vec![a_project("alpha", |key| {
            vec![
                a_worktree_row(key, "alpha", true),
                with_issue(key, "todo", Some("Website"), "unstarted"),
                with_issue(key, "doing", Some("Billing"), "started"),
                with_issue(key, "loose", None, "started"),
            ]
        })];

        let by = |group_by| {
            labels(&arrange(
                &tree,
                Arrangement {
                    group_by,
                    sort_by: SortBy::Name,
                },
            ))
        };

        assert_eq!(
            by(GroupBy::LinearProject),
            ["Billing", "Website", "No Linear Project"]
        );
        assert_eq!(by(GroupBy::IssueState), ["In Progress", "Todo", "No Issue"]);
    }

    /// Collapsing a heading is kept apart from a project of the same name,
    /// and from the same heading under another grouping.
    #[test]
    fn a_heading_is_its_own_group() {
        let project = GroupId::Project(ProjectGroupKey::new(
            None,
            PathList::new(&[PathBuf::from("/src/Idle")]),
        ));
        let idle = GroupId::Heading(GroupBy::AgentState, "Idle".into());

        assert!(idle.matches(&GroupId::Heading(GroupBy::AgentState, "Idle".into())));
        assert!(!idle.matches(&GroupId::Heading(GroupBy::IssueState, "Idle".into())));
        assert!(!idle.matches(&project));
    }
}
