//! Tools for an agent to run a worktree's tasks: the ones in its
//! `.zed/tasks.json` and the global ones. A task runs in a terminal tab of
//! the worktree, on the machine the worktree is on, so the person can watch
//! it and a task on an SSH host runs there.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result};
use context_server::listener::{McpServerTool, ToolContext, ToolResponse};
use context_server::types::ToolAnnotations;
use gpui::{App, AppContext as _, AsyncApp, Entity, EntityId, Global, WeakEntity};
use project::{Project, TaskSourceKind, WorktreeId};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use task::{TaskContext, TaskTemplate, TaskVariables, VariableName};
use terminal::{Terminal, TaskStatus};
use terminal_view::terminal_panel::TerminalPanel;

use crate::{open_worktree, read_only, respond};

/// The longest a call waits for a task, which stays under the time MCP
/// clients give a tool call.
const MAX_WAIT: Duration = Duration::from_secs(50);
const WAIT_POLL: Duration = Duration::from_millis(500);

/// How much of a task's terminal is returned.
const OUTPUT_LINES: usize = 80;
const MAX_OUTPUT_CHARS: usize = 8_000;

/// The tasks the tools started, by the id they gave out.
#[derive(Default)]
struct TaskRuns {
    runs: HashMap<EntityId, Run>,
}

impl Global for TaskRuns {}

struct Run {
    terminal: WeakEntity<Terminal>,
    label: String,
}

fn run_id(terminal: EntityId) -> String {
    format!("task-{terminal}")
}

fn parse_run_id(id: &str) -> Result<EntityId> {
    let id = id
        .strip_prefix("task-")
        .and_then(|id| id.parse::<u64>().ok())
        .with_context(|| format!("“{id}” is not a task id; task ids look like `task-42`"))?;
    Ok(EntityId::from(id))
}

/// What tasks are resolved against: the worktree, as Bench's own task picker
/// does without an editor.
fn worktree_context(root: &Path) -> TaskContext {
    let mut task_variables = TaskVariables::default();
    task_variables.insert(
        VariableName::WorktreeRoot,
        root.to_string_lossy().into_owned(),
    );
    TaskContext {
        cwd: Some(root.to_path_buf()),
        task_variables,
        project_env: HashMap::default(),
    }
}

/// The project's worktree at `root`, or else its first visible one.
fn worktree_id(project: &Project, root: &Path, cx: &App) -> Option<WorktreeId> {
    let worktrees: Vec<_> = project.visible_worktrees(cx).collect();
    worktrees
        .iter()
        .find(|worktree| worktree.read(cx).abs_path().as_ref() == root)
        .or_else(|| worktrees.first())
        .map(|worktree| worktree.read(cx).id())
}

/// The tasks of the worktree open in `project` at `root`.
async fn templates(
    project: &Entity<Project>,
    root: &Path,
    cx: &mut AsyncApp,
) -> Result<Vec<(TaskSourceKind, TaskTemplate)>> {
    let listing = project.read_with(cx, |project, cx| {
        let inventory = project
            .task_store()
            .read(cx)
            .task_inventory()
            .cloned()
            .context("Bench has no tasks for this project")?;
        let worktree = worktree_id(project, root, cx);
        anyhow::Ok(inventory.read(cx).list_tasks(None, None, worktree, cx))
    })?;
    Ok(listing.await)
}

fn command_line(template: &TaskTemplate) -> String {
    std::iter::once(template.command.as_str())
        .chain(template.args.iter().map(String::as_str))
        .collect::<Vec<_>>()
        .join(" ")
}

#[derive(Clone)]
pub(crate) struct ListTasks;

/// Lists the tasks that can be run in a worktree with `run_task`, on this
/// machine or an SSH host: the project's `.zed/tasks.json` and the person's
/// global tasks.
#[derive(Deserialize, JsonSchema)]
pub(crate) struct ListTasksInput {
    /// The worktree's directory, as `list_projects` gives it.
    worktree: String,
    /// The SSH host the worktree is on, as `list_projects` gives it, or
    /// `local` for this machine. Defaults to your own machine.
    #[serde(default)]
    host: Option<String>,
}

#[derive(Serialize, JsonSchema)]
pub(crate) struct ListTasksOutput {
    tasks: Vec<TaskListing>,
}

#[derive(Serialize, JsonSchema)]
pub(crate) struct TaskListing {
    /// Pass it to `run_task`.
    label: String,
    command: String,
    /// Whether it can run without an editor: a task that needs the current
    /// file or selection cannot.
    runnable: bool,
}

impl McpServerTool for ListTasks {
    type Input = ListTasksInput;
    type Output = ListTasksOutput;

    const NAME: &'static str = "list_tasks";

    fn annotations(&self) -> ToolAnnotations {
        read_only()
    }

    async fn run(
        &self,
        input: Self::Input,
        context: ToolContext,
        cx: &mut AsyncApp,
    ) -> Result<ToolResponse<Self::Output>> {
        let root = PathBuf::from(&input.worktree);
        let (_, workspace, _) = open_worktree(&root, input.host.as_deref(), &context, cx).await?;
        let project = workspace.read_with(cx, |workspace, _| workspace.project().clone());
        let task_context = worktree_context(&root);
        let mut tasks: Vec<TaskListing> = Vec::new();
        for (kind, template) in templates(&project, &root, cx).await? {
            if tasks.iter().any(|known| known.label == template.label) {
                continue;
            }
            tasks.push(TaskListing {
                runnable: template
                    .resolve_task(&kind.to_id_base(), &task_context)
                    .is_some(),
                command: command_line(&template),
                label: template.label,
            });
        }
        respond(ListTasksOutput { tasks })
    }
}

#[derive(Clone)]
pub(crate) struct RunTask;

/// Runs one of a worktree's tasks, by its `label` from `list_tasks`, in a
/// terminal tab of the worktree on its machine, and waits up to
/// `timeout_seconds` (at most 50) for it to finish. A task still running then
/// keeps running: use `wait_for_task` with the `task` id to wait more or to
/// read its output. A task whose earlier run is still going waits for that
/// run to end, unless the task allows concurrent runs.
#[derive(Deserialize, JsonSchema)]
pub(crate) struct RunTaskInput {
    /// The worktree's directory, as `list_projects` gives it.
    worktree: String,
    /// The SSH host the worktree is on, as `list_projects` gives it, or
    /// `local` for this machine. Defaults to your own machine.
    #[serde(default)]
    host: Option<String>,
    /// The task's label, as `list_tasks` gives it.
    label: String,
    /// How long to wait for it to finish. 0 returns as soon as it has
    /// started, as for a dev server.
    #[serde(default)]
    timeout_seconds: Option<u64>,
}

#[derive(Serialize, JsonSchema)]
pub(crate) struct TaskRunOutput {
    /// Pass it to `wait_for_task`.
    task: String,
    label: String,
    /// Whether it has finished.
    finished: bool,
    /// Whether it exited successfully, once it has finished and reported
    /// how; null otherwise.
    succeeded: Option<bool>,
    /// The last lines of its terminal.
    output: String,
}

impl McpServerTool for RunTask {
    type Input = RunTaskInput;
    type Output = TaskRunOutput;

    const NAME: &'static str = "run_task";

    fn annotations(&self) -> ToolAnnotations {
        ToolAnnotations {
            title: None,
            read_only_hint: Some(false),
            destructive_hint: Some(false),
            idempotent_hint: Some(false),
            open_world_hint: Some(true),
        }
    }

    async fn run(
        &self,
        input: Self::Input,
        context: ToolContext,
        cx: &mut AsyncApp,
    ) -> Result<ToolResponse<Self::Output>> {
        let root = PathBuf::from(&input.worktree);
        let (window, workspace, _) =
            open_worktree(&root, input.host.as_deref(), &context, cx).await?;
        let (project, panel) = workspace.read_with(cx, |workspace, cx| {
            (
                workspace.project().clone(),
                workspace.panel::<TerminalPanel>(cx),
            )
        });
        let panel = panel.context("The worktree has no terminal panel to run the task in")?;
        let label = input.label.trim();
        let (kind, template) = templates(&project, &root, cx)
            .await?
            .into_iter()
            .find(|(_, template)| template.label == label)
            .with_context(|| {
                format!("{} has no task “{label}”; `list_tasks` lists them", root.display())
            })?;
        let resolved = template
            .resolve_task(&kind.to_id_base(), &worktree_context(&root))
            .with_context(|| {
                format!(
                    "“{label}” needs something only an editor gives it, such as the current \
                     file or selection, so it can't be run from here"
                )
            })?;

        let spawn = cx.update_window(window.into(), |_, window, cx| {
            panel.update(cx, |panel, cx| {
                panel.spawn_task(&resolved.resolved, window, cx)
            })
        })?;
        let spawned = futures::future::select(
            spawn,
            Box::pin(cx.background_executor().timer(MAX_WAIT)),
        )
        .await;
        let terminal = match spawned {
            futures::future::Either::Left((terminal, _)) => terminal?,
            futures::future::Either::Right(_) => anyhow::bail!(
                "An earlier run of “{label}” is still going in its terminal, and this one \
                 starts once that ends"
            ),
        };
        let terminal = terminal
            .upgrade()
            .context("The task's terminal closed as soon as it opened")?;
        let id = terminal.entity_id();
        cx.update(|cx| {
            cx.default_global::<TaskRuns>().runs.insert(
                id,
                Run {
                    terminal: terminal.downgrade(),
                    label: label.to_owned(),
                },
            );
        });
        respond(wait(id, timeout(input.timeout_seconds), cx).await?)
    }
}

#[derive(Clone)]
pub(crate) struct WaitForTask;

/// Waits up to `timeout_seconds` (at most 50) for a task `run_task` started
/// to finish, and returns the last lines of its terminal. Call it again to
/// keep waiting, or with `timeout_seconds` 0 to read its output now.
#[derive(Deserialize, JsonSchema)]
pub(crate) struct WaitForTaskInput {
    /// The `task` id `run_task` returned, such as `task-42`.
    task: String,
    #[serde(default)]
    timeout_seconds: Option<u64>,
}

impl McpServerTool for WaitForTask {
    type Input = WaitForTaskInput;
    type Output = TaskRunOutput;

    const NAME: &'static str = "wait_for_task";

    fn annotations(&self) -> ToolAnnotations {
        read_only()
    }

    async fn run(
        &self,
        input: Self::Input,
        _context: ToolContext,
        cx: &mut AsyncApp,
    ) -> Result<ToolResponse<Self::Output>> {
        let id = parse_run_id(&input.task)?;
        respond(wait(id, timeout(input.timeout_seconds), cx).await?)
    }
}

fn timeout(seconds: Option<u64>) -> Duration {
    seconds.map_or(MAX_WAIT, Duration::from_secs).min(MAX_WAIT)
}

/// Waits up to `timeout` for the task in terminal `id` to finish.
async fn wait(id: EntityId, timeout: Duration, cx: &mut AsyncApp) -> Result<TaskRunOutput> {
    let started = Instant::now();
    loop {
        let output = cx.update(|cx| {
            let run = cx
                .try_global::<TaskRuns>()
                .and_then(|runs| runs.runs.get(&id))
                .with_context(|| format!("No task {} was started here", run_id(id)))?;
            let terminal = run.terminal.upgrade().with_context(|| {
                format!("The terminal of {} ({}) was closed", run_id(id), run.label)
            })?;
            let terminal = terminal.read(cx);
            let status = terminal.task().map(|task| task.status);
            let output = terminal.last_n_non_empty_lines(OUTPUT_LINES).join("\n");
            anyhow::Ok(TaskRunOutput {
                task: run_id(id),
                label: run.label.clone(),
                finished: status != Some(TaskStatus::Running),
                succeeded: match status {
                    Some(TaskStatus::Completed { success }) => Some(success),
                    _ => None,
                },
                output: last_chars(&output, MAX_OUTPUT_CHARS),
            })
        })?;
        if output.finished || started.elapsed() >= timeout {
            return Ok(output);
        }
        cx.background_executor().timer(WAIT_POLL).await;
    }
}

/// The end of `text`, at most `limit` characters of it.
fn last_chars(text: &str, limit: usize) -> String {
    let count = text.chars().count();
    if count <= limit {
        return text.to_owned();
    }
    let start = text
        .char_indices()
        .nth(count - limit)
        .map_or(0, |(index, _)| index);
    format!("…{}", &text[start..])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn task_ids_round_trip() -> Result<()> {
        let id = EntityId::from(7u64);
        assert_eq!(parse_run_id(&run_id(id))?, id);
        assert!(parse_run_id("terminal-7").is_err());
        Ok(())
    }

    #[test]
    fn long_output_keeps_its_end() {
        assert_eq!(last_chars("short", 10), "short");
        assert_eq!(last_chars("héllo wörld", 5), "…wörld");
    }

    #[test]
    fn a_command_is_shown_with_its_arguments() {
        let template = TaskTemplate {
            label: "Build All".to_owned(),
            command: "rb".to_owned(),
            args: vec!["work".to_owned(), "build".to_owned()],
            ..TaskTemplate::default()
        };
        assert_eq!(command_line(&template), "rb work build");
    }
}
