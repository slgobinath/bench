use anyhow::{Context as _, bail};
use futures::{FutureExt, StreamExt as _, channel::mpsc, future::Shared};
use language::Buffer;
use remote::RemoteClient;
use rpc::proto::{self, REMOTE_SERVER_PROJECT_ID};
use std::{collections::VecDeque, path::Path, sync::Arc};
use task::{Shell, shell_to_proto};
use util::{ResultExt, command::new_command};
use worktree::Worktree;

use collections::HashMap;
use gpui::{App, AppContext as _, Context, Entity, EventEmitter, Task, WeakEntity};
use settings::Settings as _;

use crate::{
    project_settings::{DirenvSettings, ProjectSettings},
    worktree_store::WorktreeStore,
};

pub struct ProjectEnvironment {
    cli_environment: Option<HashMap<String, String>>,
    local_environments: HashMap<(Shell, Arc<Path>), Shared<Task<Option<HashMap<String, String>>>>>,
    remote_environments: HashMap<(Shell, Arc<Path>), Shared<Task<Option<HashMap<String, String>>>>>,
    environment_error_messages: VecDeque<String>,
    environment_error_messages_tx: mpsc::UnboundedSender<String>,
    worktree_store: WeakEntity<WorktreeStore>,
    remote_client: Option<WeakEntity<RemoteClient>>,
    is_remote_project: bool,
    _tasks: Vec<Task<()>>,
}

pub enum ProjectEnvironmentEvent {
    ErrorsUpdated,
}

impl EventEmitter<ProjectEnvironmentEvent> for ProjectEnvironment {}

impl ProjectEnvironment {
    pub fn new(
        cli_environment: Option<HashMap<String, String>>,
        worktree_store: WeakEntity<WorktreeStore>,
        remote_client: Option<WeakEntity<RemoteClient>>,
        is_remote_project: bool,
        cx: &mut Context<Self>,
    ) -> Self {
        let (tx, mut rx) = mpsc::unbounded();
        let task = cx.spawn(async move |this, cx| {
            while let Some(message) = rx.next().await {
                this.update(cx, |this, cx| {
                    this.environment_error_messages.push_back(message);
                    cx.emit(ProjectEnvironmentEvent::ErrorsUpdated);
                })
                .ok();
            }
        });
        Self {
            cli_environment,
            local_environments: Default::default(),
            remote_environments: Default::default(),
            environment_error_messages: Default::default(),
            environment_error_messages_tx: tx,
            worktree_store,
            remote_client,
            is_remote_project,
            _tasks: vec![task],
        }
    }

    /// Returns the inherited CLI environment, if this project was opened from the Zed CLI.
    pub(crate) fn get_cli_environment(&self) -> Option<HashMap<String, String>> {
        if cfg!(any(test, feature = "test-support")) {
            return Some(HashMap::default());
        }
        if let Some(mut env) = self.cli_environment.clone() {
            set_origin_marker(&mut env, EnvironmentOrigin::Cli);
            Some(env)
        } else {
            None
        }
    }

    pub fn buffer_environment(
        &mut self,
        buffer: &Entity<Buffer>,
        worktree_store: &Entity<WorktreeStore>,
        cx: &mut Context<Self>,
    ) -> Shared<Task<Option<HashMap<String, String>>>> {
        if let Some(cli_environment) = self.get_cli_environment() {
            log::debug!("using project environment variables from CLI");
            return Task::ready(Some(cli_environment)).shared();
        }

        let Some(worktree) = buffer
            .read(cx)
            .file()
            .map(|f| f.worktree_id(cx))
            .and_then(|worktree_id| worktree_store.read(cx).worktree_for_id(worktree_id, cx))
        else {
            return Task::ready(None).shared();
        };
        self.worktree_environment(worktree, cx)
    }

    pub fn worktree_environment(
        &mut self,
        worktree: Entity<Worktree>,
        cx: &mut App,
    ) -> Shared<Task<Option<HashMap<String, String>>>> {
        if let Some(cli_environment) = self.get_cli_environment() {
            log::debug!("using project environment variables from CLI");
            return Task::ready(Some(cli_environment)).shared();
        }

        let worktree = worktree.read(cx);
        let mut abs_path = worktree.abs_path();
        if worktree.is_single_file() {
            let Some(parent) = abs_path.parent() else {
                return Task::ready(None).shared();
            };
            abs_path = parent.into();
        }

        let remote_client = self.remote_client.as_ref().and_then(|it| it.upgrade());
        match remote_client {
            Some(remote_client) => remote_client.clone().read(cx).shell().map(|shell| {
                self.remote_directory_environment(
                    &Shell::Program(shell),
                    abs_path,
                    remote_client,
                    cx,
                )
            }),
            None if self.is_remote_project => {
                Some(self.local_directory_environment(&Shell::System, abs_path, cx))
            }
            None => Some(self.local_directory_environment(&Shell::System, abs_path, cx)),
        }
        .unwrap_or_else(|| Task::ready(None).shared())
    }

    pub fn directory_environment(
        &mut self,
        abs_path: Arc<Path>,
        cx: &mut App,
    ) -> Shared<Task<Option<HashMap<String, String>>>> {
        let remote_client = self.remote_client.as_ref().and_then(|it| it.upgrade());
        match remote_client {
            Some(remote_client) => remote_client.clone().read(cx).shell().map(|shell| {
                self.remote_directory_environment(
                    &Shell::Program(shell),
                    abs_path,
                    remote_client,
                    cx,
                )
            }),
            None if self.is_remote_project => {
                Some(self.local_directory_environment(&Shell::System, abs_path, cx))
            }
            None => self
                .worktree_store
                .read_with(cx, |worktree_store, cx| {
                    worktree_store.find_worktree(&abs_path, cx)
                })
                .ok()
                .map(|_| self.local_directory_environment(&Shell::System, abs_path, cx)),
        }
        .unwrap_or_else(|| Task::ready(None).shared())
    }

    /// Returns the project environment using the default worktree path.
    /// This ensures that project-specific environment variables (e.g. from `.envrc`)
    /// are loaded from the project directory rather than the home directory.
    pub fn default_environment(
        &mut self,
        cx: &mut App,
    ) -> Shared<Task<Option<HashMap<String, String>>>> {
        let abs_path = self
            .worktree_store
            .read_with(cx, |worktree_store, cx| {
                crate::Project::default_visible_worktree_paths(worktree_store, cx)
                    .into_iter()
                    .next()
            })
            .ok()
            .flatten()
            .map(|path| Arc::<Path>::from(path))
            .unwrap_or_else(|| paths::home_dir().as_path().into());
        self.local_directory_environment(&Shell::System, abs_path, cx)
    }

    /// Returns the project environment, if possible.
    /// If the project was opened from the CLI, then the inherited CLI environment is returned.
    /// Otherwise the login shell environment captured at startup is used, with
    /// the directory's own direnv applied on top; a shell the user named
    /// explicitly is spawned in the directory instead. See
    /// [`load_directory_shell_environment`].
    pub fn local_directory_environment(
        &mut self,
        shell: &Shell,
        abs_path: Arc<Path>,
        cx: &mut App,
    ) -> Shared<Task<Option<HashMap<String, String>>>> {
        if let Some(cli_environment) = self.get_cli_environment() {
            log::debug!("using project environment variables from CLI");
            return Task::ready(Some(cli_environment)).shared();
        }

        self.local_environments
            .entry((shell.clone(), abs_path.clone()))
            .or_insert_with(|| {
                let load_direnv = ProjectSettings::get_global(cx).load_direnv.clone();
                let shell = shell.clone();
                let tx = self.environment_error_messages_tx.clone();
                cx.spawn(async move |cx| {
                    let mut shell_env = match cx
                        .background_spawn(load_directory_shell_environment(
                            shell,
                            abs_path.clone(),
                            load_direnv,
                            tx,
                        ))
                        .await
                    {
                        Ok(shell_env) => Some(shell_env),
                        Err(e) => {
                            log::error!(
                                "Failed to load shell environment for directory {abs_path:?}: {e:#}"
                            );
                            None
                        }
                    };

                    if let Some(shell_env) = shell_env.as_mut() {
                        let path = shell_env
                            .get("PATH")
                            .map(|path| path.as_str())
                            .unwrap_or_default();
                        log::debug!(
                            "using project environment variables shell launched in {:?}. PATH={:?}",
                            abs_path,
                            path
                        );

                        set_origin_marker(shell_env, EnvironmentOrigin::WorktreeShell);
                    }

                    shell_env
                })
                .shared()
            })
            .clone()
    }

    pub fn remote_directory_environment(
        &mut self,
        shell: &Shell,
        abs_path: Arc<Path>,
        remote_client: Entity<RemoteClient>,
        cx: &mut App,
    ) -> Shared<Task<Option<HashMap<String, String>>>> {
        if cfg!(any(test, feature = "test-support")) {
            return Task::ready(Some(HashMap::default())).shared();
        }

        self.remote_environments
            .entry((shell.clone(), abs_path.clone()))
            .or_insert_with(|| {
                let response =
                    remote_client
                        .read(cx)
                        .proto_client()
                        .request(proto::GetDirectoryEnvironment {
                            project_id: REMOTE_SERVER_PROJECT_ID,
                            shell: Some(shell_to_proto(shell.clone())),
                            directory: abs_path.to_string_lossy().to_string(),
                        });
                cx.background_spawn(async move {
                    let environment = response.await.log_err()?;
                    Some(environment.environment.into_iter().collect())
                })
                .shared()
            })
            .clone()
    }

    pub fn peek_environment_error(&self) -> Option<&String> {
        self.environment_error_messages.front()
    }

    pub fn pop_environment_error(&mut self) -> Option<String> {
        self.environment_error_messages.pop_front()
    }
}

fn set_origin_marker(env: &mut HashMap<String, String>, origin: EnvironmentOrigin) {
    env.insert(ZED_ENVIRONMENT_ORIGIN_MARKER.to_string(), origin.into());
}

const ZED_ENVIRONMENT_ORIGIN_MARKER: &str = "ZED_ENVIRONMENT";

enum EnvironmentOrigin {
    Cli,
    WorktreeShell,
}

impl From<EnvironmentOrigin> for String {
    fn from(val: EnvironmentOrigin) -> Self {
        match val {
            EnvironmentOrigin::Cli => "cli".into(),
            EnvironmentOrigin::WorktreeShell => "worktree-shell".into(),
        }
    }
}

async fn load_directory_shell_environment(
    shell: Shell,
    abs_path: Arc<Path>,
    load_direnv: DirenvSettings,
    tx: mpsc::UnboundedSender<String>,
) -> anyhow::Result<HashMap<String, String>> {
    if let DirenvSettings::Disabled = load_direnv {
        return Ok(HashMap::default());
    }

    let meta = smol::fs::metadata(&abs_path).await.with_context(|| {
        tx.unbounded_send(format!("Failed to open {}", abs_path.display()))
            .ok();
        format!("stat {abs_path:?}")
    })?;

    let dir = if meta.is_dir() {
        abs_path.clone()
    } else {
        abs_path
            .parent()
            .with_context(|| {
                tx.unbounded_send(format!("Failed to open {}", abs_path.display()))
                    .ok();
                format!("getting parent of {abs_path:?}")
            })?
            .into()
    };

    // The login shell's environment is already captured once, at startup, in
    // the home directory — `util::load_login_shell_environment` puts it in this
    // process's own environment and everything Bench spawns inherits it. Running
    // the login shell again for every directory only pays to find out what
    // `cd`-ing there changed, and for rc files that do not hook `cd` that is
    // nothing at all: a second or more of the user's time, per project and per
    // worktree, for the environment the process already has. So the system
    // shell's environment is reused rather than re-derived.
    //
    // A shell the user named explicitly is still captured: it need not be the
    // one startup ran, so its environment is not one we already hold. And what
    // is genuinely per-directory — direnv — is applied below either way.
    let (shell_program, args) = shell.program_and_args();
    let mut envs = if matches!(shell, Shell::System) {
        // The result is cached per directory, so reading this before the capture
        // lands would leave language servers with the bare PATH for good.
        util::login_shell_environment_loaded().await;
        std::env::vars().collect()
    } else {
        util::shell_env::capture(shell_program.clone(), args, abs_path)
            .await
            .with_context(|| {
                tx.unbounded_send("Failed to load environment variables".into())
                    .ok();
                format!("capturing shell environment with {shell_program:?}")
            })?
    };

    if cfg!(target_os = "windows")
        && let Some(path) = envs.remove("Path")
    {
        // windows env vars are case-insensitive, so normalize the path var
        // so we can just assume `PATH` in other places
        envs.insert("PATH".into(), path);
    }
    // If the user selects `Direct` for direnv, it would set an environment
    // variable that later uses to know that it should not run the hook.
    // We would include in `.envs` call so it is okay to run the hook
    // even if direnv direct mode is enabled.
    let direnv_environment = match load_direnv {
        DirenvSettings::ShellHook => None,
        DirenvSettings::Disabled => bail!("direnv integration is disabled"),
        // Note: direnv is not available on Windows, so we skip direnv processing
        // and just return the shell environment
        DirenvSettings::Direct if cfg!(target_os = "windows") => None,
        DirenvSettings::Direct => load_direnv_environment(&envs, &dir)
            .await
            .with_context(|| {
                tx.unbounded_send("Failed to load direnv environment".into())
                    .ok();
                "load direnv environment"
            })
            .log_err(),
    };
    if let Some(direnv_environment) = direnv_environment {
        for (key, value) in direnv_environment {
            if let Some(value) = value {
                envs.insert(key, value);
            } else {
                envs.remove(&key);
            }
        }
    }

    Ok(envs)
}

async fn load_direnv_environment(
    env: &HashMap<String, String>,
    dir: &Path,
) -> anyhow::Result<HashMap<String, Option<String>>> {
    let Some(direnv_path) = which::which("direnv").ok() else {
        return Ok(HashMap::default());
    };

    let args = &["export", "json"];
    let direnv_output = new_command(&direnv_path)
        .args(args)
        .envs(env)
        .env("TERM", "dumb")
        .current_dir(dir)
        .output()
        .await
        .context("running direnv")?;

    if !direnv_output.status.success() {
        bail!(
            "Loading direnv environment failed ({}), stderr: {}",
            direnv_output.status,
            String::from_utf8_lossy(&direnv_output.stderr)
        );
    }

    let output = String::from_utf8_lossy(&direnv_output.stdout);
    if output.is_empty() {
        // direnv outputs nothing when it has no changes to apply to environment variables
        return Ok(HashMap::default());
    }

    serde_json::from_str(&output).context("parsing direnv json")
}

/// `remote_server --with-host-environment [--shell <program>] --direnv <mode>
/// [--keep <name>]... -- <program> [args...]` runs `program` in the project
/// environment the host computes for its working directory. Bench launches
/// commands on a remote host this way instead of sending that environment
/// along: the values would otherwise sit in the local ssh command's
/// arguments, which any local process can read.
pub const HOST_ENVIRONMENT_FLAG: &str = "--with-host-environment";

/// Whether commands on this host can be launched with [`HOST_ENVIRONMENT_FLAG`].
pub(crate) fn host_computes_environment(remote_client: &RemoteClient) -> bool {
    remote_client.remote_server_path().is_some() && !remote_client.path_style().is_windows()
}

/// Wraps `program` so that it runs in the host's own project environment, with
/// `env` (which the caller sends along) taking precedence. `shell` names the
/// shell whose environment the host captures, `None` meaning its login shell.
/// `None` if this host cannot launch commands that way.
pub(crate) fn command_in_host_environment(
    remote_client: &RemoteClient,
    shell: Option<String>,
    program: String,
    args: Vec<String>,
    env: &HashMap<String, String>,
    cx: &App,
) -> Option<(String, Vec<String>)> {
    if !host_computes_environment(remote_client) {
        return None;
    }
    let remote_server = remote_client.remote_server_path()?;
    let direnv = match ProjectSettings::get_global(cx).load_direnv {
        DirenvSettings::ShellHook => "shell_hook",
        DirenvSettings::Direct => "direct",
        DirenvSettings::Disabled => "disabled",
    };
    let mut wrapped = vec![
        HOST_ENVIRONMENT_FLAG.to_string(),
        "--direnv".to_string(),
        direnv.to_string(),
    ];
    if let Some(shell) = shell {
        wrapped.extend(["--shell".to_string(), shell]);
    }
    for name in env.keys() {
        wrapped.extend(["--keep".to_string(), name.clone()]);
    }
    wrapped.push("--".to_string());
    wrapped.push(program);
    wrapped.extend(args);
    Some((remote_server, wrapped))
}

/// Drops the entries of `env` that the host's project environment for
/// `directory` already holds, so only what Bench itself adds is sent to the
/// host. The project environment reaches commands through several routes
/// (task contexts, agent terminals, debug adapters), so it is filtered here, at
/// the point of launch, rather than at each source.
pub(crate) fn without_host_environment(
    remote_client: &Entity<RemoteClient>,
    directory: Option<String>,
    mut env: HashMap<String, String>,
    cx: &App,
) -> Task<HashMap<String, String>> {
    let remote_client = remote_client.read(cx);
    let proto_client = remote_client.proto_client();
    let directory = directory.unwrap_or_else(|| "/".to_string());
    let mut shells = vec![Shell::System];
    if let Some(shell) = remote_client.shell() {
        shells.push(Shell::Program(shell));
    }
    let requests = shells
        .into_iter()
        .map(|shell| {
            proto_client.request(proto::GetDirectoryEnvironment {
                project_id: REMOTE_SERVER_PROJECT_ID,
                shell: Some(shell_to_proto(shell)),
                directory: directory.clone(),
            })
        })
        .collect::<Vec<_>>();
    cx.background_spawn(async move {
        for request in requests {
            match request.await {
                Ok(response) => {
                    for (name, value) in response.environment {
                        if env.get(&name) == Some(&value) {
                            env.remove(&name);
                        }
                    }
                }
                Err(error) => {
                    log::error!("failed to get the host's environment for {directory}: {error:#}")
                }
            }
        }
        env
    })
}

/// Runs the [`HOST_ENVIRONMENT_FLAG`] mode with the arguments that follow the
/// flag, replacing this process with the command. Returns an exit code only if
/// that fails.
#[cfg(unix)]
pub fn run_with_host_environment(mut args: impl Iterator<Item = std::ffi::OsString>) -> i32 {
    use std::os::unix::process::CommandExt as _;

    let mut shell = None;
    let mut direnv = DirenvSettings::Direct;
    let mut keep = Vec::new();
    loop {
        let Some(arg) = args.next() else {
            eprintln!("{HOST_ENVIRONMENT_FLAG}: missing `-- <program>`");
            return 2;
        };
        let value = match arg.to_str() {
            Some("--") => break,
            Some("--shell" | "--direnv" | "--keep") => args.next(),
            _ => {
                eprintln!("{HOST_ENVIRONMENT_FLAG}: unexpected argument {arg:?}");
                return 2;
            }
        };
        let Some(value) = value.and_then(|value| value.into_string().ok()) else {
            eprintln!("{HOST_ENVIRONMENT_FLAG}: {arg:?} needs a value");
            return 2;
        };
        match arg.to_str() {
            Some("--shell") => shell = Some(value),
            Some("--keep") => keep.push(value),
            _ => {
                direnv = match value.as_str() {
                    "shell_hook" => DirenvSettings::ShellHook,
                    "disabled" => DirenvSettings::Disabled,
                    _ => DirenvSettings::Direct,
                }
            }
        }
    }
    let Some(program) = args.next() else {
        eprintln!("{HOST_ENVIRONMENT_FLAG}: missing program");
        return 2;
    };

    // Capturing the environment overwrites this process's own variables, which
    // include the ones Bench sent, so those are set aside first.
    let kept = keep
        .into_iter()
        .filter_map(|name| Some((std::env::var_os(&name)?, name)))
        .collect::<Vec<_>>();
    let environment = smol::block_on(async {
        let shell = match shell {
            Some(shell) => Shell::Program(shell),
            None => {
                util::load_login_shell_environment().await?;
                Shell::System
            }
        };
        let directory: Arc<Path> = std::env::current_dir()?.into();
        let (tx, _rx) = mpsc::unbounded();
        load_directory_shell_environment(shell, directory, direnv, tx).await
    });

    let mut command = std::process::Command::new(&program);
    command.args(args);
    match environment {
        Ok(environment) if !environment.is_empty() => {
            command.env_clear().envs(environment);
        }
        Ok(_) => {}
        Err(error) => {
            eprintln!("bench: could not load the project environment: {error:#}");
        }
    }
    for (value, name) in kept {
        command.env(name, value);
    }
    let error = command.exec();
    eprintln!("bench: could not run {program:?}: {error}");
    127
}
