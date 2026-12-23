//! `bench: set up Claude` prepares Claude Code for the agents Bench starts, on
//! this machine and on the SSH hosts Bench's projects are open on, in one step
//! that is safe to repeat.
//!
//! An agent Bench starts in a fresh worktree must not stop at anything a
//! person has to answer before it has even read its task. Claude Code asks
//! whether to trust every folder it has not seen, with "No, exit" selected, so
//! a task pasted into that dialog quits Claude. For a git repository, Claude
//! Code keys trust by the repository's main checkout, and every worktree of it
//! shares that trust, while a trusted folder above the repository counts for
//! nothing. So setup trusts the main checkout of every project open in Bench,
//! which covers each worktree Bench makes of them. What it writes, and how, is
//! in [`claude_files`]; on a host, Bench's server there does the writing.

use std::path::PathBuf;

use anyhow::{Context as _, Result};
use gpui::{App, AppContext as _, AsyncApp, Entity, PromptLevel, TaskExt as _, actions};
use remote::{
    RemoteClient, RemoteConnectionIdentity, RemoteConnectionOptions, SshConnectionOptions,
    mcp_forward,
};
use rpc::proto::{self, REMOTE_SERVER_PROJECT_ID};
use workspace::{MultiWorkspace, Toast, Workspace, notifications::NotificationId};

actions!(
    bench,
    [
        /// Prepares Claude Code for the agents Bench starts, on this machine
        /// and on the SSH hosts projects are open on: trusts the projects open
        /// in Bench and their worktrees, reports agent status to Bench, lets
        /// agents use Bench's MCP server, and installs Bench's skills.
        SetUpClaude,
    ]
);

pub(crate) fn init(cx: &mut App) {
    cx.observe_new(|workspace: &mut Workspace, _, _| {
        workspace.register_action(|_, _: &SetUpClaude, window, cx| {
            let window = window.window_handle();
            cx.spawn(async move |workspace, cx| {
                // Collected outside any window update and after the action
                // handler has returned: until then this window and its
                // workspace are borrowed, and reading them panics.
                let (cli, projects, hosts) =
                    cx.update(|cx| (cli_path(cx), main_checkouts(cx), hosts(cx)));
                let include_hosts = if hosts.is_empty() {
                    false
                } else {
                    let names: Vec<&str> = hosts.iter().map(|host| host.name.as_str()).collect();
                    let answer = window.update(cx, |_, window, cx| {
                        window.prompt(
                            PromptLevel::Info,
                            &format!("Set up Claude Code on {} too?", names.join(", ")),
                            Some(&format!(
                                "On each host, Bench trusts the projects open from it, installs \
                                 the hooks that report agent status, and registers Bench's MCP \
                                 server. {}",
                                mcp_forward::INSTALL_DETAIL
                            )),
                            &["Set Up Everywhere", "Only This Machine", "Cancel"],
                            cx,
                        )
                    })?;
                    match answer.await? {
                        0 => true,
                        1 => false,
                        _ => return anyhow::Ok(()),
                    }
                };
                let local = cx
                    .background_spawn(async move {
                        let mcp = cli.map(|cli| claude_files::McpServer {
                            command: cli.to_string_lossy().into_owned(),
                            args: vec!["--mcp".to_owned()],
                            replace: false,
                        });
                        claude_files::set_up(
                            &claude_files::Paths::for_this_machine(),
                            &projects,
                            mcp,
                        )
                    })
                    .await;
                let mut messages = vec![match local {
                    Ok(outcome) => outcome.summary(),
                    Err(error) => {
                        log::error!("setting up Claude Code: {error:#}");
                        format!("Could not set up Claude Code: {error:#}")
                    }
                }];
                if include_hosts {
                    for host in hosts {
                        messages.push(match set_up_host(&host, cx).await {
                            Ok(summary) => format!("On {}: {summary}", host.name),
                            Err(error) => {
                                log::error!("setting up Claude Code on {}: {error:#}", host.name);
                                format!("Could not set up Claude Code on {}: {error:#}", host.name)
                            }
                        });
                    }
                }
                workspace.update(cx, |workspace, cx| {
                    workspace.show_toast(
                        Toast::new(
                            NotificationId::unique::<SetUpClaude>(),
                            messages.join("\n\n"),
                        ),
                        cx,
                    );
                })
            })
            .detach_and_log_err(cx);
        });
    })
    .detach();
}

/// Whether `bench: set up Claude` has run on this machine since it last gained
/// a step.
pub fn is_set_up() -> bool {
    claude_files::is_set_up(&claude_files::Paths::for_this_machine())
}

/// Whether `bench: set up Claude` has run on the host `client` is connected to
/// since it last gained a step.
pub async fn is_set_up_on_host(client: &Entity<RemoteClient>, cx: &AsyncApp) -> Result<bool> {
    let request = client.read_with(cx, |client, _| {
        client
            .proto_client()
            .request(proto::ClaudeSetUpStatus {
                project_id: REMOTE_SERVER_PROJECT_ID,
            })
    });
    let response = request
        .await
        .context("asking Bench's server on the host; it may be older than this Bench")?;
    Ok(response.set_up)
}

/// An SSH host a project in one of Bench's windows is connected to, with the
/// main checkouts of the repositories open from it.
struct Host {
    name: String,
    client: Entity<RemoteClient>,
    ssh: SshConnectionOptions,
    checkouts: Vec<PathBuf>,
}

async fn set_up_host(host: &Host, cx: &mut AsyncApp) -> Result<String> {
    let server = mcp_forward::forward(&host.client, &host.ssh, &host.name, cx).await?;
    let request = host.client.read_with(cx, |client, _| {
        client.proto_client().request(proto::SetUpClaude {
            project_id: REMOTE_SERVER_PROJECT_ID,
            trust: host
                .checkouts
                .iter()
                .map(|checkout| checkout.to_string_lossy().into_owned())
                .collect(),
            mcp_command: server.command,
            mcp_args: server.args,
        })
    });
    let response = request.await.context(
        "Bench's server on the host could not do it; if it is older than this Bench, \
         reconnect to update it",
    )?;
    Ok(response.summary)
}

/// Every connected SSH host a project in one of Bench's windows is on.
fn hosts(cx: &App) -> Vec<Host> {
    let mut hosts: Vec<(RemoteConnectionIdentity, Host)> = Vec::new();
    for multi_workspace in multi_workspaces(cx) {
        for workspace in multi_workspace.read(cx).workspaces() {
            let project = workspace.read(cx).project().read(cx);
            let Some(client) = project.remote_client() else {
                continue;
            };
            if project.is_disconnected(cx) || client.read(cx).connection().is_none() {
                continue;
            }
            let options = client.read(cx).connection_options();
            let identity = RemoteConnectionIdentity::from(&options);
            let RemoteConnectionOptions::Ssh(ssh) = &options else {
                continue;
            };
            let index = match hosts.iter().position(|(known, _)| *known == identity) {
                Some(index) => index,
                None => {
                    hosts.push((
                        identity,
                        Host {
                            name: options.display_name(),
                            client: client.clone(),
                            ssh: ssh.clone(),
                            checkouts: Vec::new(),
                        },
                    ));
                    hosts.len() - 1
                }
            };
            if let Some((_, host)) = hosts.get_mut(index) {
                for repository in project.repositories(cx).values() {
                    let Some(checkout) = repository.read(cx).common_dir_abs_path.parent() else {
                        continue;
                    };
                    if !host.checkouts.iter().any(|known| known == checkout) {
                        host.checkouts.push(checkout.to_path_buf());
                    }
                }
            }
        }
    }
    hosts
        .into_iter()
        .map(|(_, mut host)| {
            host.checkouts.sort();
            host
        })
        .collect()
}

/// Skips a window that is being updated, which `WindowHandle::entity` would
/// panic on.
fn multi_workspaces(cx: &App) -> Vec<Entity<MultiWorkspace>> {
    cx.windows()
        .into_iter()
        .filter_map(|window| window.downcast::<MultiWorkspace>())
        .filter(|window| window.read(cx).is_ok())
        .filter_map(|window| window.entity(cx).ok())
        .collect()
}

/// The main checkout of every repository open in a local project in any of
/// Bench's windows, which is what Claude Code keys a repository's trust by.
fn main_checkouts(cx: &App) -> Vec<PathBuf> {
    let mut checkouts: Vec<PathBuf> = Vec::new();
    for multi_workspace in multi_workspaces(cx) {
        for workspace in multi_workspace.read(cx).workspaces() {
            let project = workspace.read(cx).project().read(cx);
            if !project.is_local() {
                continue;
            }
            for repository in project.repositories(cx).values() {
                let Some(checkout) = repository.read(cx).common_dir_abs_path.parent() else {
                    continue;
                };
                if !checkouts.iter().any(|known| known == checkout) {
                    checkouts.push(checkout.to_path_buf());
                }
            }
        }
    }
    checkouts.sort();
    checkouts
}

/// The `cli` that `claude mcp` runs as Bench's MCP server. A bundled Bench has
/// it inside the bundle; a development build has it beside the app binary.
fn cli_path(cx: &App) -> Result<PathBuf> {
    if let Ok(path) = cx.path_for_auxiliary_executable("cli") {
        return Ok(path);
    }
    let executable = std::env::current_exe().context("finding Bench's own executable")?;
    let path = executable
        .parent()
        .context("Bench's executable has no parent folder")?
        .join("cli");
    anyhow::ensure!(
        path.exists(),
        "Bench's `cli` is not at {}; build it with `cargo build -p cli`",
        path.display()
    );
    Ok(path)
}
