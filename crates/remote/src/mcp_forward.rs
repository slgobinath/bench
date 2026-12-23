//! Which remote hosts Bench's MCP socket is forwarded to.
//!
//! An agent on a host can drive Bench, which includes opening pages and
//! running scripts in its browser, so a host only gets the socket after the
//! user installed Bench's MCP server there. The choice is kept in a file so
//! that the socket is forwarded again whenever the project reconnects.

use anyhow::{Context as _, Result};
use gpui::{AppContext as _, AsyncApp, Entity};

use crate::{Interactive, RemoteClient, SshConnectionOptions};

/// What installing on a host does, for asking the user before doing it.
pub const INSTALL_DETAIL: &str = "Bench's MCP server is added to Claude Code on the host, and \
    Bench's MCP socket is forwarded there whenever the host is connected. Any process of your \
    user on the host can then open pages in Bench's browser and run scripts in them.";

/// The Unix socket on the host that is forwarded to Bench's MCP socket.
pub fn remote_socket_path() -> String {
    let user: String = std::env::var("USER")
        .unwrap_or_default()
        .chars()
        .filter(|character| character.is_ascii_alphanumeric() || matches!(character, '-' | '_'))
        .collect();
    let user = if user.is_empty() { "user" } else { &user };
    format!("/tmp/bench-mcp-{user}.sock")
}

fn host_key(options: &SshConnectionOptions) -> String {
    let host = options.host.to_string();
    let port = options.port.unwrap_or(22);
    match &options.username {
        Some(username) => format!("{username}@{host}:{port}"),
        None => format!("{host}:{port}"),
    }
}

fn read_hosts() -> Result<Vec<String>> {
    let path = paths::mcp_hosts_path();
    match std::fs::read_to_string(path) {
        Ok(text) => {
            serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(error).with_context(|| format!("reading {}", path.display())),
    }
}

pub fn is_enabled(options: &SshConnectionOptions) -> Result<bool> {
    Ok(read_hosts()?.contains(&host_key(options)))
}

pub fn enable(options: &SshConnectionOptions) -> Result<()> {
    let mut hosts = read_hosts()?;
    let key = host_key(options);
    if hosts.contains(&key) {
        return Ok(());
    }
    hosts.push(key);
    let path = paths::mcp_hosts_path();
    std::fs::write(path, serde_json::to_string_pretty(&hosts)?)
        .with_context(|| format!("writing {}", path.display()))
}

/// How Claude Code on a host starts Bench's MCP server there: Bench's server
/// binary, and its arguments.
pub struct HostMcpServer {
    pub command: String,
    pub args: Vec<String>,
}

/// Forwards Bench's MCP socket to the host, now and whenever it reconnects,
/// and says how Claude Code there starts Bench's MCP server.
pub async fn forward(
    client: &Entity<RemoteClient>,
    ssh_options: &SshConnectionOptions,
    name: &str,
    cx: &mut AsyncApp,
) -> Result<HostMcpServer> {
    let server_path = client
        .read_with(cx, |client, _| client.remote_server_path())
        .context("could not tell where Bench's server is on the host")?;
    let remote_socket = remote_socket_path();

    enable(ssh_options)?;
    client
        .read_with(cx, |client, cx| {
            client.forward_socket_to_host(
                remote_socket.clone(),
                paths::mcp_socket_path().clone(),
                cx,
            )
        })
        .await?;
    Ok(HostMcpServer {
        command: server_path,
        args: vec![
            "--mcp-bridge".to_owned(),
            remote_socket,
            "--mcp-host".to_owned(),
            name.to_owned(),
        ],
    })
}

/// Forwards Bench's MCP socket to the host and registers the host's
/// `remote_server` as an MCP server with the Claude Code there.
pub async fn install(
    client: &Entity<RemoteClient>,
    ssh_options: &SshConnectionOptions,
    name: &str,
    cx: &mut AsyncApp,
) -> Result<()> {
    let server = forward(client, ssh_options, name, cx).await?;
    let mut arguments = vec![
        "-lc".to_owned(),
        // `claude` is rarely on the PATH of a non-interactive shell: its own
        // installer puts it in `~/.local/bin`.
        r#"PATH="$HOME/.local/bin:$HOME/.claude/local:$PATH"
claude mcp remove --scope user bench >/dev/null 2>&1
exec claude mcp add --scope user bench -- "$@""#
            .to_owned(),
        "sh".to_owned(),
        server.command.clone(),
    ];
    arguments.extend(server.args.iter().cloned());
    let template = client.read_with(cx, |client, _| {
        client.build_command(
            Some("sh".to_owned()),
            &arguments,
            &std::collections::HashMap::default(),
            None,
            None,
            Interactive::No,
        )
    })?;
    let mut command = util::command::new_command(template.program);
    command
        .args(template.args)
        .envs(template.env)
        .stdin(util::command::Stdio::null())
        .kill_on_drop(true);
    let output = cx
        .background_spawn(async move { command.output().await })
        .await?;
    anyhow::ensure!(
        output.status.success(),
        "{}. To add it yourself, run on the host: claude mcp add --scope user bench -- \
         {} {}",
        String::from_utf8_lossy(&output.stderr).trim(),
        server.command,
        server.args.join(" ")
    );
    Ok(())
}
