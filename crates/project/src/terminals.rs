use anyhow::{Context as _, Result};
use collections::HashMap;
use gpui::{App, AppContext as _, Context, Entity, Task, WeakEntity};

use futures::{FutureExt, future::Shared};
use itertools::Itertools as _;
use language::LanguageName;
use remote::{Interactive, RemoteClient};
use rpc::proto;
use settings::{Settings, SettingsLocation};
use std::{
    borrow::Cow,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use task::{Shell, ShellBuilder, ShellKind, SpawnInTerminal};
use terminal::{
    SessionForeground, Terminal, TerminalBuilder, TerminalMode, insert_zed_terminal_env,
    terminal_settings::TerminalSettings,
};
use util::{
    command::new_std_command, get_default_system_shell, get_system_shell, maybe, rel_path::RelPath,
};

use crate::{
    Project, ProjectPath,
    environment::{
        command_in_host_environment, host_computes_environment, without_host_environment,
    },
};

pub struct Terminals {
    pub(crate) local_handles: Vec<WeakEntity<terminal::Terminal>>,
    /// Asks the remote host what its terminal sessions are running, for as
    /// long as the project has terminals whose shells live there.
    pub(crate) remote_sessions_poll: Option<Task<()>>,
}

/// How often the remote host is asked what its terminal sessions are running.
/// A terminal's agent badge and working directory lag by up to this much.
const REMOTE_SESSIONS_POLL_INTERVAL: Duration = Duration::from_secs(2);

impl Project {
    pub fn active_entry_directory(&self, cx: &App) -> Option<PathBuf> {
        let entry_id = self.active_entry()?;
        let worktree = self.worktree_for_entry(entry_id, cx)?;
        let worktree = worktree.read(cx);
        let entry = worktree.entry_for_id(entry_id)?;

        let absolute_path = worktree.absolutize(entry.path.as_ref());
        if entry.is_dir() {
            Some(absolute_path)
        } else {
            absolute_path.parent().map(|p| p.to_path_buf())
        }
    }

    pub fn active_project_directory(&self, cx: &App) -> Option<Arc<Path>> {
        self.active_entry()
            .and_then(|entry_id| self.worktree_for_entry(entry_id, cx))
            .into_iter()
            .chain(self.worktrees(cx))
            .find_map(|tree| tree.read(cx).root_dir())
    }

    pub fn first_project_directory(&self, cx: &App) -> Option<PathBuf> {
        let worktree = self.worktrees(cx).next()?;
        let worktree = worktree.read(cx);
        if worktree.root_entry()?.is_dir() {
            Some(worktree.abs_path().to_path_buf())
        } else {
            None
        }
    }

    pub fn create_terminal_task(
        &mut self,
        spawn_task: SpawnInTerminal,
        cx: &mut Context<Self>,
    ) -> Task<Result<Entity<Terminal>>> {
        let is_via_remote = self.remote_client.is_some();

        let path: Option<Arc<Path>> = if let Some(cwd) = &spawn_task.cwd {
            if is_via_remote {
                Some(Arc::from(cwd.as_ref()))
            } else {
                let cwd = cwd.to_string_lossy();
                let tilde_substituted = shellexpand::tilde(&cwd);
                Some(Arc::from(Path::new(tilde_substituted.as_ref())))
            }
        } else {
            self.active_project_directory(cx)
        };

        let mut settings_location = None;
        if let Some(path) = path.as_ref()
            && let Some((worktree, _)) = self.find_worktree(path, cx)
        {
            settings_location = Some(SettingsLocation {
                worktree_id: worktree.read(cx).id(),
                path: RelPath::empty(),
            });
        }
        let settings = TerminalSettings::get(settings_location, cx).clone();
        let detect_venv = settings.detect_venv.as_option().is_some();

        let terminal_mode = TerminalMode::task(spawn_task.clone());

        let local_path = if is_via_remote { None } else { path.clone() };
        let remote_client = self.remote_client.clone();
        let shell = match &remote_client {
            Some(remote_client) => remote_client
                .read(cx)
                .shell()
                .unwrap_or_else(get_default_system_shell),
            None => get_system_shell(),
        };
        let path_style = self.path_style(cx);
        let shell_kind = ShellKind::new(&shell, path_style.is_windows());
        let host_environment = remote_client
            .as_ref()
            .is_some_and(|remote_client| host_computes_environment(remote_client.read(cx)));

        let env_task = if host_environment {
            Task::ready(None).shared()
        } else {
            self.resolve_directory_environment(&shell, path.clone(), remote_client.clone(), cx)
        };

        // Scope the toolchain lookup to the worktree the terminal is being
        // spawned in. Previously this iterated the active editor's worktree
        // and then every visible worktree, so a Python toolchain persisted
        // for worktree A would leak into a terminal opened in worktree B and
        // inject (e.g.) `conda activate base` into a shell that has no
        // business with conda.
        let project_path_contexts: Vec<ProjectPath> = path
            .as_ref()
            .and_then(|p| self.find_worktree(p, cx))
            .map(|(worktree, relative_path)| ProjectPath {
                worktree_id: worktree.read(cx).id(),
                path: relative_path,
            })
            .into_iter()
            .collect();
        let toolchains = project_path_contexts
            .into_iter()
            .filter(|_| detect_venv)
            .map(|p| self.active_toolchain(p, LanguageName::new_static("Python"), cx))
            .collect::<Vec<_>>();
        let lang_registry = self.languages.clone();
        cx.spawn(async move |project, cx| {
            let mut env = env_task.await.unwrap_or_default();
            env.extend(settings.env);
            env.extend(spawn_task.env.clone());
            if host_environment && let Some(remote_client) = &remote_client {
                let directory = path
                    .as_ref()
                    .map(|path| path.to_string_lossy().into_owned());
                env = cx
                    .update(|cx| without_host_environment(remote_client, directory, env, cx))
                    .await;
            }

            let activation_script = maybe!(async {
                for toolchain in toolchains {
                    let Some(toolchain) = toolchain.await else {
                        continue;
                    };
                    let language = lang_registry
                        .language_for_name(&toolchain.language_name.0)
                        .await
                        .ok();
                    let lister = language?.toolchain_lister()?;
                    let future =
                        cx.update(|cx| lister.activation_script(&toolchain, shell_kind, cx));
                    return Some(future.await);
                }
                None
            })
            .await
            .unwrap_or_default();

            let builder = project
                .update(cx, move |_, cx| {
                    let format_to_run = |spawn_task: &SpawnInTerminal| {
                        format_task_for_activation(
                            spawn_task,
                            shell_kind,
                            &shell,
                            path_style.is_windows(),
                        )
                    };

                    let (shell, env) = {
                        let to_run =
                            (!activation_script.is_empty()).then(|| format_to_run(&spawn_task));
                        match remote_client {
                            Some(remote_client) => match activation_script.clone() {
                                activation_script if !activation_script.is_empty() => {
                                    let separator = shell_kind.sequential_commands_separator();
                                    let activation_script =
                                        activation_script.join(&format!("{separator} "));
                                    let to_run = to_run.expect("activation command was formatted");

                                    let arg = format!("{activation_script}{separator} {to_run}");
                                    let args = shell_kind.args_for_shell(true, arg);
                                    let shell = remote_client
                                        .read(cx)
                                        .shell()
                                        .unwrap_or_else(get_default_system_shell);

                                    create_remote_shell(
                                        Some((&shell, &args)),
                                        env,
                                        path,
                                        remote_client,
                                        cx,
                                    )?
                                }
                                _ => create_remote_shell(
                                    spawn_task
                                        .command
                                        .as_ref()
                                        .map(|command| (command, &spawn_task.args)),
                                    env,
                                    path,
                                    remote_client,
                                    cx,
                                )?,
                            },
                            None => match activation_script.clone() {
                                activation_script if !activation_script.is_empty() => {
                                    let separator = shell_kind.sequential_commands_separator();
                                    let activation_script =
                                        activation_script.join(&format!("{separator} "));
                                    let to_run = to_run.expect("activation command was formatted");

                                    let arg = format!("{activation_script}{separator} {to_run}");
                                    let args = shell_kind.args_for_shell(true, arg);

                                    (
                                        Shell::WithArguments {
                                            program: shell,
                                            args,
                                            title_override: None,
                                        },
                                        env,
                                    )
                                }
                                _ => (
                                    if let Some(program) = spawn_task.command {
                                        Shell::WithArguments {
                                            program,
                                            args: spawn_task.args,
                                            title_override: None,
                                        }
                                    } else {
                                        Shell::System
                                    },
                                    env,
                                ),
                            },
                        }
                    };
                    anyhow::Ok(TerminalBuilder::new(
                        local_path.map(|path| path.to_path_buf()),
                        terminal_mode,
                        shell,
                        env,
                        settings.cursor_shape,
                        settings.alternate_scroll,
                        settings.max_scroll_history_lines,
                        settings.path_hyperlink_regexes,
                        Duration::from_millis(settings.path_hyperlink_timeout_ms),
                        is_via_remote,
                        cx.entity_id().as_u64(),
                        cx,
                        activation_script,
                        path_style,
                    ))
                })??
                .await?;
            project.update(cx, move |this, cx| {
                let terminal_handle = cx.new(|cx| builder.subscribe(cx));

                this.terminals
                    .local_handles
                    .push(terminal_handle.downgrade());

                let id = terminal_handle.entity_id();
                cx.observe_release(&terminal_handle, move |project, _terminal, cx| {
                    let handles = &mut project.terminals.local_handles;

                    if let Some(index) = handles
                        .iter()
                        .position(|terminal| terminal.entity_id() == id)
                    {
                        handles.remove(index);
                        cx.notify();
                    }
                })
                .detach();

                terminal_handle
            })
        })
    }

    pub fn create_terminal_shell(
        &mut self,
        cwd: Option<PathBuf>,
        cx: &mut Context<Self>,
    ) -> Task<Result<Entity<Terminal>>> {
        self.create_terminal_shell_internal(cwd, false, None, cx)
    }

    /// Like [`Self::create_terminal_shell`], but reattaches to the persistent
    /// session `session_id` if its shell is still running.
    pub fn restore_terminal_shell(
        &mut self,
        cwd: Option<PathBuf>,
        session_id: Option<String>,
        cx: &mut Context<Self>,
    ) -> Task<Result<Entity<Terminal>>> {
        self.create_terminal_shell_internal(cwd, false, session_id, cx)
    }

    /// Creates a local terminal even if the project is remote.
    /// In remote projects: opens in Zed's launch directory (bypasses SSH).
    /// In local projects: opens in the project directory (same as regular terminals).
    pub fn create_local_terminal(
        &mut self,
        cx: &mut Context<Self>,
    ) -> Task<Result<Entity<Terminal>>> {
        let working_directory = if self.remote_client.is_some() {
            // Remote project: don't use remote paths, let shell use Zed's cwd
            None
        } else {
            // Local project: use project directory like normal terminals
            self.active_project_directory(cx).map(|p| p.to_path_buf())
        };
        self.create_terminal_shell_internal(working_directory, true, None, cx)
    }

    /// Internal method for creating terminal shells.
    /// If force_local is true, creates a local terminal even if the project has a remote client.
    /// This allows "breaking out" to a local shell in remote projects.
    fn create_terminal_shell_internal(
        &mut self,
        cwd: Option<PathBuf>,
        force_local: bool,
        session_id: Option<String>,
        cx: &mut Context<Self>,
    ) -> Task<Result<Entity<Terminal>>> {
        let path = cwd.map(|p| Arc::from(&*p));
        let is_via_remote = !force_local && self.remote_client.is_some();

        let mut settings_location = None;
        if let Some(path) = path.as_ref()
            && let Some((worktree, _)) = self.find_worktree(path, cx)
        {
            settings_location = Some(SettingsLocation {
                worktree_id: worktree.read(cx).id(),
                path: RelPath::empty(),
            });
        }
        let settings = TerminalSettings::get(settings_location, cx).clone();
        let detect_venv = settings.detect_venv.as_option().is_some();
        let local_path = if is_via_remote { None } else { path.clone() };

        // See create_terminal_task: scope the toolchain lookup to the
        // worktree the terminal is opened in, not the active editor's
        // worktree or other visible worktrees.
        let project_path_contexts: Vec<ProjectPath> = path
            .as_ref()
            .and_then(|p| self.find_worktree(p, cx))
            .map(|(worktree, relative_path)| ProjectPath {
                worktree_id: worktree.read(cx).id(),
                path: relative_path,
            })
            .into_iter()
            .collect();
        let toolchains = project_path_contexts
            .into_iter()
            .filter(|_| detect_venv)
            .map(|p| self.active_toolchain(p, LanguageName::new_static("Python"), cx))
            .collect::<Vec<_>>();
        let remote_client = if force_local {
            None
        } else {
            self.remote_client.clone()
        };
        let remote_shell_request = remote_client.as_ref().map(|remote_client| {
            remote_client
                .read(cx)
                .proto_client()
                .request(proto::GetTerminalShell {
                    project_id: proto::REMOTE_SERVER_PROJECT_ID,
                    worktree_id: settings_location
                        .map(|settings_location| settings_location.worktree_id.to_proto()),
                })
        });
        let shell = match &remote_client {
            Some(remote_client) => remote_client
                .read(cx)
                .shell()
                .unwrap_or_else(get_default_system_shell),
            None => settings.shell.program(),
        };
        let path_style = self.path_style(cx);

        // A host that computes the environment itself gets only what Bench adds:
        // the values would otherwise sit in the local ssh command's arguments,
        // where any local process can read them.
        let env_task = if remote_client
            .as_ref()
            .is_some_and(|remote_client| host_computes_environment(remote_client.read(cx)))
        {
            Task::ready(None).shared()
        } else if remote_client.is_some() {
            self.resolve_directory_environment(&shell, path.clone(), remote_client.clone(), cx)
        } else {
            self.resolve_directory_environment(&get_system_shell(), path.clone(), None, cx)
        };

        let lang_registry = self.languages.clone();
        cx.spawn(async move |project, cx| {
            let remote_shell = if let Some(remote_shell_request) = remote_shell_request {
                let response = remote_shell_request
                    .await
                    .context("failed to get terminal shell settings from remote server")?;
                let shell = response
                    .shell
                    .context("remote server returned no terminal shell")?;
                let shell = task::shell_from_proto(shell)
                    .context("remote server returned an invalid terminal shell")?;
                log::debug!(
                    "create_terminal_shell_internal: using remote terminal shell setting: {shell:?}"
                );
                Some(shell)
            } else {
                None
            };
            let shell_program = remote_shell.as_ref().map(Shell::program).unwrap_or(shell);
            let shell_kind = ShellKind::new(&shell_program, path_style.is_windows());
            let mut env = env_task.await.unwrap_or_default();
            env.extend(settings.env);

            let activation_script = maybe!(async {
                for toolchain in toolchains {
                    let Some(toolchain) = toolchain.await else {
                        continue;
                    };
                    let language = lang_registry
                        .language_for_name(&toolchain.language_name.0)
                        .await
                        .ok();
                    let lister = language?.toolchain_lister()?;
                    let future =
                        cx.update(|cx| lister.activation_script(&toolchain, shell_kind, cx));
                    return Some(future.await);
                }
                None
            })
            .await
            .unwrap_or_default();

            let builder = project
                .update(cx, move |_, cx| {
                    let (shell, env, mode) = {
                        match remote_client {
                            Some(remote_client) => {
                                let empty_args = Vec::new();
                                let spawn_command = match remote_shell.as_ref() {
                                    Some(Shell::System) | None => None,
                                    Some(Shell::Program(program)) => Some((program, &empty_args)),
                                    Some(Shell::WithArguments { program, args, .. }) => {
                                        Some((program, args))
                                    }
                                };
                                match create_persistent_remote_shell(
                                    spawn_command,
                                    env.clone(),
                                    path.clone(),
                                    session_id,
                                    &remote_client,
                                    cx,
                                )? {
                                    Some(persistent) => persistent,
                                    None => {
                                        let (shell, env) = create_remote_shell(
                                            spawn_command,
                                            env,
                                            path,
                                            remote_client,
                                            cx,
                                        )?;
                                        (shell, env, TerminalMode::interactive())
                                    }
                                }
                            }
                            None => (settings.shell, env, TerminalMode::persistent(session_id)),
                        }
                    };
                    anyhow::Ok(TerminalBuilder::new(
                        local_path.map(|path| path.to_path_buf()),
                        mode,
                        shell,
                        env,
                        settings.cursor_shape,
                        settings.alternate_scroll,
                        settings.max_scroll_history_lines,
                        settings.path_hyperlink_regexes,
                        Duration::from_millis(settings.path_hyperlink_timeout_ms),
                        is_via_remote,
                        cx.entity_id().as_u64(),
                        cx,
                        activation_script,
                        path_style,
                    ))
                })??
                .await?;
            project.update(cx, move |this, cx| {
                let terminal_handle = cx.new(|cx| builder.subscribe(cx));

                this.terminals
                    .local_handles
                    .push(terminal_handle.downgrade());
                if is_via_remote && terminal_handle.read(cx).persistent_session().is_some() {
                    this.poll_remote_terminal_sessions(cx);
                }

                let id = terminal_handle.entity_id();
                cx.observe_release(&terminal_handle, move |project, _terminal, cx| {
                    let handles = &mut project.terminals.local_handles;

                    if let Some(index) = handles
                        .iter()
                        .position(|terminal| terminal.entity_id() == id)
                    {
                        handles.remove(index);
                        cx.notify();
                    }
                })
                .detach();

                terminal_handle
            })
        })
    }

    pub fn clone_terminal(
        &mut self,
        terminal: &Entity<Terminal>,
        cx: &mut Context<'_, Project>,
        cwd: Option<PathBuf>,
    ) -> Task<Result<Entity<Terminal>>> {
        // We cannot clone the task's terminal, as it will effectively re-spawn the task, which might not be desirable.
        // For now, create a new shell instead.
        if terminal.read(cx).task().is_some() {
            return self.create_terminal_shell(cwd, cx);
        }
        // A remote persistent terminal's command attaches to its own session,
        // so running it again would take that session over rather than start
        // another one.
        if self.is_via_remote_server() && terminal.read(cx).persistent_session().is_some() {
            let cwd = terminal.read(cx).working_directory().or(cwd);
            return self.create_terminal_shell(cwd, cx);
        }
        let local_path = if self.is_via_remote_server() {
            None
        } else {
            cwd
        };

        let builder = terminal.read(cx).clone_builder(cx, local_path);
        cx.spawn(async |project, cx| {
            let terminal = builder.await?;
            project.update(cx, |project, cx| {
                let terminal_handle = cx.new(|cx| terminal.subscribe(cx));

                project
                    .terminals
                    .local_handles
                    .push(terminal_handle.downgrade());

                let id = terminal_handle.entity_id();
                cx.observe_release(&terminal_handle, move |project, _terminal, cx| {
                    let handles = &mut project.terminals.local_handles;

                    if let Some(index) = handles
                        .iter()
                        .position(|terminal| terminal.entity_id() == id)
                    {
                        handles.remove(index);
                        cx.notify();
                    }
                })
                .detach();

                terminal_handle
            })
        })
    }

    /// Keeps each remote persistent terminal told what its session is running
    /// on the host, which is how its agent and working directory are known:
    /// the local process behind it is only ssh. Stops once no such terminal
    /// is left.
    fn poll_remote_terminal_sessions(&mut self, cx: &mut Context<Self>) {
        if self.terminals.remote_sessions_poll.is_some() {
            return;
        }
        let Some(remote_client) = self.remote_client.clone() else {
            return;
        };
        self.terminals.remote_sessions_poll = Some(cx.spawn(async move |this, cx| {
            loop {
                let terminals = this
                    .update(cx, |this, cx| {
                        this.terminals
                            .local_handles
                            .iter()
                            .filter_map(|terminal| terminal.upgrade())
                            .filter_map(|terminal| {
                                let session_id = terminal.read(cx).persistent_session()?.id.clone();
                                Some((session_id, terminal))
                            })
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();
                if terminals.is_empty() {
                    this.update(cx, |this, _| this.terminals.remote_sessions_poll = None)
                        .ok();
                    return;
                }

                let request = remote_client.read_with(cx, |remote_client, _| {
                    remote_client
                        .proto_client()
                        .request(proto::ListTerminalSessions {
                            project_id: proto::REMOTE_SERVER_PROJECT_ID,
                        })
                });
                match request.await {
                    Ok(response) => {
                        let mut foregrounds = response
                            .sessions
                            .into_iter()
                            .map(|session| {
                                let foreground =
                                    session.foreground.map(|foreground| SessionForeground {
                                        pid: foreground.pid,
                                        command: foreground.command,
                                        is_shell: foreground.is_shell,
                                        directory: PathBuf::from(foreground.directory),
                                        shell_directory: foreground
                                            .shell_directory
                                            .map(PathBuf::from),
                                    });
                                (session.id, foreground)
                            })
                            .collect::<HashMap<_, _>>();
                        for (session_id, terminal) in terminals {
                            let foreground = foregrounds.remove(&session_id).flatten();
                            terminal.update(cx, |terminal, cx| {
                                terminal.set_remote_foreground(foreground, cx)
                            });
                        }
                    }
                    // Expected while the connection is down; the terminals
                    // keep what they last heard until it is back.
                    Err(error) => log::debug!("listing remote terminal sessions: {error:#}"),
                }
                cx.background_executor()
                    .timer(REMOTE_SESSIONS_POLL_INTERVAL)
                    .await;
            }
        }));
    }

    /// Ends the session a remote persistent terminal showed, on its host.
    pub fn end_remote_terminal_session(&self, session_id: String, cx: &App) -> Task<Result<()>> {
        let Some(remote_client) = self.remote_client.as_ref() else {
            return Task::ready(Ok(()));
        };
        let request = remote_client
            .read(cx)
            .proto_client()
            .request(proto::KillTerminalSession {
                project_id: proto::REMOTE_SERVER_PROJECT_ID,
                session_id,
            });
        cx.background_spawn(async move {
            request.await?;
            Ok(())
        })
    }

    /// Ends the remote terminal sessions working inside `root` on this
    /// project's host, as [`terminal::end_sessions_inside`] does for local ones.
    pub fn end_remote_terminal_sessions_inside(&self, root: &Path, cx: &App) -> Task<Result<()>> {
        let Some(remote_client) = self.remote_client.as_ref() else {
            return Task::ready(Ok(()));
        };
        let request =
            remote_client
                .read(cx)
                .proto_client()
                .request(proto::EndTerminalSessionsInside {
                    project_id: proto::REMOTE_SERVER_PROJECT_ID,
                    root: root.to_string_lossy().into_owned(),
                });
        cx.background_spawn(async move {
            request.await?;
            Ok(())
        })
    }

    /// Writes `bytes` to a new file named `file_name` on this project's host,
    /// and gives back that file's path there.
    pub fn upload_pasted_file_to_remote_host(
        &self,
        bytes: Vec<u8>,
        file_name: String,
        cx: &App,
    ) -> Task<Result<String>> {
        let Some(remote_client) = self.remote_client.as_ref() else {
            return Task::ready(Err(anyhow::anyhow!("this project has no remote host")));
        };
        // Files a day old were pasted into sessions that have long since read
        // them, so they are cleared away rather than left to pile up.
        let script = r#"dir="$HOME/.bench/pasted"
mkdir -p "$dir" || exit 1
find "$dir" -type f -mtime +0 -exec rm -f {} + 2>/dev/null
cat > "$dir/$1" && printf '%s' "$dir/$1""#;
        let arguments = [
            "-c".to_owned(),
            script.to_owned(),
            "sh".to_owned(),
            file_name,
        ];
        let template = remote_client.read(cx).build_command(
            Some("sh".to_owned()),
            &arguments,
            &HashMap::default(),
            None,
            None,
            Interactive::No,
        );
        cx.background_spawn(async move {
            use futures::AsyncWriteExt as _;

            let template = template?;
            let mut command = util::command::new_command(template.program);
            command
                .args(template.args)
                .envs(template.env)
                .stdin(util::command::Stdio::piped())
                .stdout(util::command::Stdio::piped())
                .stderr(util::command::Stdio::piped())
                .kill_on_drop(true);
            let mut child = command.spawn().context("starting the upload to the host")?;
            let mut stdin = child
                .stdin
                .take()
                .context("no input to the upload command")?;
            stdin.write_all(&bytes).await?;
            stdin.close().await?;
            drop(stdin);
            let output = child.output().await?;
            anyhow::ensure!(
                output.status.success(),
                "copying the file to the host failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
            let path = String::from_utf8(output.stdout)?;
            anyhow::ensure!(
                !path.is_empty(),
                "the host did not report where it saved the file"
            );
            Ok(path)
        })
    }

    pub fn terminal_settings<'a>(
        &'a self,
        path: &'a Option<PathBuf>,
        cx: &'a App,
    ) -> &'a TerminalSettings {
        let mut settings_location = None;
        if let Some(path) = path.as_ref()
            && let Some((worktree, _)) = self.find_worktree(path, cx)
        {
            settings_location = Some(SettingsLocation {
                worktree_id: worktree.read(cx).id(),
                path: RelPath::empty(),
            });
        }
        TerminalSettings::get(settings_location, cx)
    }

    pub fn exec_in_shell(
        &self,
        command: String,
        cx: &mut Context<Self>,
    ) -> Task<Result<smol::process::Command>> {
        let path = self.first_project_directory(cx);
        let remote_client = self.remote_client.clone();
        let settings = self.terminal_settings(&path, cx).clone();
        let shell = remote_client
            .as_ref()
            .and_then(|remote_client| remote_client.read(cx).shell())
            .map(Shell::Program)
            .unwrap_or(Shell::System);
        let is_windows = self.path_style(cx).is_windows();
        let builder = ShellBuilder::new(&shell, is_windows).non_interactive();
        let (command, args) = builder.build(Some(command), &Vec::new());

        let env_task = if remote_client
            .as_ref()
            .is_some_and(|remote_client| host_computes_environment(remote_client.read(cx)))
        {
            Task::ready(None).shared()
        } else {
            self.resolve_directory_environment(
                &shell.program(),
                path.as_ref().map(|p| Arc::from(&**p)),
                remote_client.clone(),
                cx,
            )
        };

        cx.spawn(async move |project, cx| {
            let mut env = env_task.await.unwrap_or_default();
            env.extend(settings.env);

            project.update(cx, move |_, cx| {
                match remote_client {
                    Some(remote_client) => {
                        let remote = remote_client.read(cx);
                        let (command, args) = command_in_host_environment(
                            remote,
                            remote.shell(),
                            command.clone(),
                            args.clone(),
                            &env,
                            cx,
                        )
                        .unwrap_or((command, args));
                        let command_template = remote.build_command(
                            Some(command),
                            &args,
                            &env,
                            None,
                            None,
                            Interactive::Yes,
                        )?;
                        let mut command = new_std_command(command_template.program);
                        command.args(command_template.args);
                        command.envs(command_template.env);
                        Ok(command)
                    }
                    None => {
                        let mut command = new_std_command(command);
                        command.args(args);
                        command.envs(env);
                        if let Some(path) = path {
                            command.current_dir(path);
                        }
                        Ok(command)
                    }
                }
                .map(|mut process| {
                    util::set_pre_exec_to_start_new_session(&mut process);
                    smol::process::Command::from(process)
                })
            })?
        })
    }

    pub fn local_terminal_handles(&self) -> &Vec<WeakEntity<terminal::Terminal>> {
        &self.terminals.local_handles
    }

    fn resolve_directory_environment(
        &self,
        shell: &str,
        path: Option<Arc<Path>>,
        remote_client: Option<Entity<RemoteClient>>,
        cx: &mut App,
    ) -> Shared<Task<Option<HashMap<String, String>>>> {
        if let Some(path) = &path {
            let shell = Shell::Program(shell.to_string());
            self.environment
                .update(cx, |project_env, cx| match &remote_client {
                    Some(remote_client) => project_env.remote_directory_environment(
                        &shell,
                        path.clone(),
                        remote_client.clone(),
                        cx,
                    ),
                    None => project_env.local_directory_environment(&shell, path.clone(), cx),
                })
        } else {
            Task::ready(None).shared()
        }
    }
}

fn create_remote_shell(
    spawn_command: Option<(&String, &Vec<String>)>,
    mut env: HashMap<String, String>,
    working_directory: Option<Arc<Path>>,
    remote_client: Entity<RemoteClient>,
    cx: &mut App,
) -> Result<(Shell, HashMap<String, String>)> {
    insert_zed_terminal_env(&mut env, &release_channel::AppVersion::global(cx));

    // Without a program the host runs its login shell, which builds the
    // environment itself.
    let (program, args) = match spawn_command {
        Some((program, args)) => {
            let remote = remote_client.read(cx);
            match command_in_host_environment(
                remote,
                remote.shell(),
                program.clone(),
                args.clone(),
                &env,
                cx,
            ) {
                Some((program, args)) => (Some(program), args),
                None => (Some(program.clone()), args.clone()),
            }
        }
        None => (None, Vec::new()),
    };

    let command = remote_client.read(cx).build_command(
        program,
        args.as_slice(),
        &env,
        working_directory.map(|path| path.display().to_string()),
        None,
        Interactive::Yes,
    )?;

    log::debug!("Connecting to a remote server: {:?}", command.program);
    let host = remote_client.read(cx).connection_options().display_name();

    Ok((
        Shell::WithArguments {
            program: command.program,
            args: command.args,
            title_override: Some(format!("{} — Terminal", host)),
        },
        command.env,
    ))
}

/// Like [`create_remote_shell`], but hosts the shell in the remote host's
/// terminal daemon as session `session_id` (a new one when `None`), so it keeps
/// running while the connection is down, and reconnects to it whenever the
/// connection drops. `None` when the connection cannot host the shell.
fn create_persistent_remote_shell(
    spawn_command: Option<(&String, &Vec<String>)>,
    mut env: HashMap<String, String>,
    working_directory: Option<Arc<Path>>,
    session_id: Option<String>,
    remote_client: &Entity<RemoteClient>,
    cx: &mut App,
) -> Result<Option<(Shell, HashMap<String, String>, TerminalMode)>> {
    insert_zed_terminal_env(&mut env, &release_channel::AppVersion::global(cx));

    let restored = session_id.is_some();
    let session_id = session_id.unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let mut args = vec![terminal_host::OPEN_FLAG.to_string(), session_id.clone()];
    match spawn_command {
        Some((program, program_args)) => {
            args.push(program.clone());
            args.extend(program_args.iter().cloned());
            // The session inherits the environment of the command that opens
            // it, so that command is the one run in the host's environment.
            let remote = remote_client.read(cx);
            if let Some(remote_server) = remote.remote_server_path()
                && let Some((_, wrapped)) = command_in_host_environment(
                    remote,
                    remote.shell(),
                    remote_server,
                    args.clone(),
                    &env,
                    cx,
                )
            {
                args = wrapped;
            }
        }
        None => {
            let Some(shell) = remote_client.read(cx).shell() else {
                return Ok(None);
            };
            args.extend([shell, "-l".to_string()]);
        }
    }
    let Some(command) = remote_client
        .read(cx)
        .build_remote_server_terminal_command(
            &args,
            &env,
            working_directory.map(|path| path.display().to_string()),
        )?
    else {
        return Ok(None);
    };

    let (program, args) = match terminal_host::host() {
        Some(host) => host.reconnecting_command(command.program, command.args),
        None => (command.program, command.args),
    };
    let host = remote_client.read(cx).connection_options().display_name();
    Ok(Some((
        Shell::WithArguments {
            program,
            args,
            title_override: Some(format!("{} — Terminal", host)),
        },
        command.env,
        TerminalMode::remote_persistent(session_id, restored),
    )))
}

fn format_task_for_activation(
    spawn_task: &SpawnInTerminal,
    shell_kind: ShellKind,
    shell: &str,
    is_windows: bool,
) -> String {
    if let Some(command) = &spawn_task.command {
        let command = shell_kind.prepend_command_prefix(command);
        let command = shell_kind.try_quote_prefix_aware(&command);
        let args = spawn_task
            .args
            .iter()
            .enumerate()
            .filter_map(|(index, arg)| {
                quote_prepared_task_arg_for_activation(
                    spawn_task, shell_kind, arg, index, is_windows,
                )
            });

        command.into_iter().chain(args).join(" ")
    } else {
        // todo: this breaks for remotes to windows
        format!("exec {shell} -l")
    }
}

fn quote_prepared_task_arg_for_activation<'a>(
    spawn_task: &SpawnInTerminal,
    shell_kind: ShellKind,
    arg: &'a str,
    index: usize,
    is_windows: bool,
) -> Option<Cow<'a, str>> {
    if spawn_task.shell.shell_kind(is_windows) == ShellKind::Cmd
        && index >= 2
        && spawn_task
            .args
            .get(index - 2)
            .is_some_and(|arg| arg.eq_ignore_ascii_case("/S"))
        && spawn_task
            .args
            .get(index - 1)
            .is_some_and(|arg| arg.eq_ignore_ascii_case("/C"))
    {
        // The /C argument is already a cmd command string from prepare_task_for_spawn.
        // Quoting it again for venv activation makes cmd see the quotes as literals.
        return quote_cmd_command_arg_for_outer_shell(arg, shell_kind).map(Cow::Owned);
    }

    shell_kind.try_quote(arg)
}

fn quote_cmd_command_arg_for_outer_shell(arg: &str, shell_kind: ShellKind) -> Option<String> {
    match shell_kind {
        ShellKind::PowerShell | ShellKind::Pwsh => Some(format!("'{}'", arg.replace('\'', "''"))),
        ShellKind::Cmd => Some(arg.to_string()),
        ShellKind::Posix
        | ShellKind::Csh
        | ShellKind::Tcsh
        | ShellKind::Fish
        | ShellKind::Nushell
        | ShellKind::Rc
        | ShellKind::Xonsh
        | ShellKind::Elvish => shell_kind.try_quote(arg).map(Cow::into_owned),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;

    fn prepared_cmd_task(command_arg: &str) -> SpawnInTerminal {
        SpawnInTerminal {
            command: Some("cmd.exe".to_string()),
            args: vec!["/S".to_string(), "/C".to_string(), command_arg.to_string()],
            shell: Shell::Program("cmd.exe".to_string()),
            ..SpawnInTerminal::default()
        }
    }

    #[test]
    fn formats_prepared_cmd_task_for_powershell_activation() {
        let task = prepared_cmd_task("\"echo Hi there\"");

        assert_eq!(
            format_task_for_activation(&task, ShellKind::PowerShell, "powershell.exe", true),
            "&cmd.exe /S /C '\"echo Hi there\"'"
        );
    }

    #[test]
    fn formats_prepared_cmd_task_for_cmd_activation() {
        let task = prepared_cmd_task("\"echo Hi there\"");

        assert_eq!(
            format_task_for_activation(&task, ShellKind::Cmd, "cmd.exe", true),
            "cmd.exe /S /C \"echo Hi there\""
        );
    }

    #[test]
    fn formats_prepared_cmd_task_with_shell_args_for_activation() {
        let task = SpawnInTerminal {
            command: Some("cmd.exe".to_string()),
            args: vec![
                "/D".to_string(),
                "/S".to_string(),
                "/C".to_string(),
                "\"echo Hi there\"".to_string(),
            ],
            shell: Shell::WithArguments {
                program: "cmd.exe".to_string(),
                args: vec!["/D".to_string()],
                title_override: None,
            },
            ..SpawnInTerminal::default()
        };

        assert_eq!(
            format_task_for_activation(&task, ShellKind::PowerShell, "powershell.exe", true),
            "&cmd.exe /D /S /C '\"echo Hi there\"'"
        );
    }

    #[test]
    fn formats_prepared_cmd_task_with_single_quote_for_powershell_activation() {
        let task = prepared_cmd_task("\"echo It's fine\"");

        assert_eq!(
            format_task_for_activation(&task, ShellKind::PowerShell, "powershell.exe", true),
            "&cmd.exe /S /C '\"echo It''s fine\"'"
        );
    }

    #[test]
    fn formats_non_cmd_task_for_activation() {
        let task = SpawnInTerminal {
            command: Some("cargo".to_string()),
            args: vec!["test".to_string(), "some test".to_string()],
            shell: Shell::System,
            ..SpawnInTerminal::default()
        };

        assert_eq!(
            format_task_for_activation(&task, ShellKind::PowerShell, "powershell.exe", true),
            "&cargo test 'some test'"
        );
    }
}
