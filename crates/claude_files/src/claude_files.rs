//! The files Claude Code keeps on a machine, as Bench reads and changes them:
//! its config and settings, the hooks that report agent status to Bench, and
//! the session transcripts.
//!
//! None of this needs a window, so Bench's server on a remote host does the
//! same on that host as Bench does on this machine.
//!
//! Folder trust and user-scope MCP servers both live in `~/.claude.json`,
//! which Claude Code rewrites whole and often, from every running session. It
//! is written here by reading it, changing only Bench's keys, and renaming a
//! complete copy over it, retrying when it changed underneath; then read back,
//! because a session that loaded the file before the rename can still write
//! its older copy over it.

use std::collections::BTreeMap;
use std::io::{Read as _, Seek as _, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use anyhow::{Context as _, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

/// Bumped whenever setup gains a step, so that a machine set up by an older
/// Bench counts as not set up until the command is run again.
const SETUP_VERSION: u32 = 1;

/// Bench's skills, by name, with their `SKILL.md`. Their names start with
/// `bench-` so that they can't collide with a project's own skills.
const SKILLS: &[(&str, &str)] = &[];

const MCP_SERVER_NAME: &str = "bench";

/// How many times a write of `~/.claude.json` is retried when Claude Code
/// changed the file between the read and the rename.
const WRITE_ATTEMPTS: usize = 5;

/// The hook events Bench asks Claude Code for. What each means about the agent
/// is Bench's business, not this crate's.
pub const HOOK_EVENTS: &[&str] = &[
    "SessionStart",
    "UserPromptSubmit",
    "PreToolUse",
    "PostToolUse",
    "Notification",
    "Stop",
];

/// Where, from a remote host's home, Bench keeps its own files. A host has no
/// Bench data folder of its own; the status line already saves here.
const HOST_FOLDER: &str = ".bench";

/// Every file Bench reads or writes for Claude Code on one machine.
pub struct Paths {
    /// Claude Code's `~/.claude.json`.
    pub claude_json: PathBuf,
    /// Claude Code's `~/.claude/settings.json`, which holds the hooks.
    pub claude_settings: PathBuf,
    /// `~/.claude/skills`.
    pub skills: PathBuf,
    /// Where Bench's hooks append their events.
    pub events: PathBuf,
    /// What setup did last.
    pub record: PathBuf,
}

impl Paths {
    /// This machine, where Bench runs.
    pub fn for_this_machine() -> Self {
        Self::with_bench_folder(paths::data_dir())
    }

    /// A remote host, as Bench's server there sees it.
    pub fn for_host() -> Self {
        Self::with_bench_folder(&paths::home_dir().join(HOST_FOLDER))
    }

    fn with_bench_folder(bench: &Path) -> Self {
        let home = paths::home_dir();
        Self {
            claude_json: home.join(".claude.json"),
            claude_settings: home.join(".claude").join("settings.json"),
            skills: home.join(".claude").join("skills"),
            events: bench.join("agent-events.json"),
            record: bench.join("claude-setup.json"),
        }
    }
}

/// Where Claude Code keeps its sessions and transcripts.
pub fn claude_directory() -> PathBuf {
    paths::home_dir().join(".claude")
}

/// How Bench's MCP server is started, as `claude mcp add` would register it.
#[derive(Clone, Debug, PartialEq)]
pub struct McpServer {
    pub command: String,
    pub args: Vec<String>,
    /// Whether a working registration of another `bench` server gives way to
    /// this one. On this machine it doesn't: that is the installed Bench's,
    /// while a development build runs setup. On a host the registration names
    /// Bench's server binary there, which an update replaces.
    pub replace: bool,
}

/// What setup did last: the version of its steps, and the hash of each skill
/// it wrote, so that a skill the person has since edited is left alone.
#[derive(Default, Serialize, Deserialize)]
struct Record {
    version: u32,
    #[serde(default)]
    skills: BTreeMap<String, String>,
}

#[derive(Debug, PartialEq)]
pub enum Step {
    Done,
    AlreadyInPlace,
}

#[derive(Debug, PartialEq)]
pub enum McpStep {
    Registered(String),
    /// Another `bench` server is registered and its program exists, such as
    /// the installed Bench's while a development build runs setup. It is left
    /// alone rather than repointed.
    AlreadyRegistered(String),
}

#[derive(Debug, PartialEq)]
pub enum SkillStep {
    Installed,
    Updated,
    AlreadyInPlace,
    /// The person changed the file since Bench wrote it.
    KeptEdited,
}

#[derive(Debug)]
pub struct Outcome {
    pub trust: Vec<(PathBuf, Step)>,
    pub mcp: McpStep,
    pub hooks: Step,
    pub skills: Vec<(String, SkillStep)>,
}

impl Outcome {
    pub fn summary(&self) -> String {
        let mut lines = vec!["Claude Code is set up for Bench's agents.".to_owned()];
        if self.trust.is_empty() {
            lines.push(
                "No project is open, so none was trusted; run this again with your projects open."
                    .to_owned(),
            );
        }
        for (project, step) in &self.trust {
            lines.push(match step {
                Step::Done => format!("Trusted {} and its worktrees.", project.display()),
                Step::AlreadyInPlace => format!("{} was already trusted.", project.display()),
            });
        }
        lines.push(match &self.mcp {
            McpStep::Registered(command) => {
                format!("Registered Bench's MCP server ({command}).")
            }
            McpStep::AlreadyRegistered(command) => {
                format!("Bench's MCP server was already registered ({command}).")
            }
        });
        lines.push(match self.hooks {
            Step::Done => "Installed the hooks that report agent status to Bench.".to_owned(),
            Step::AlreadyInPlace => "The agent status hooks were already installed.".to_owned(),
        });
        for (name, step) in &self.skills {
            lines.push(match step {
                SkillStep::Installed => format!("Installed the {name} skill."),
                SkillStep::Updated => format!("Updated the {name} skill."),
                SkillStep::AlreadyInPlace => format!("The {name} skill was up to date."),
                SkillStep::KeptEdited => {
                    format!("Kept your edited {name} skill instead of updating it.")
                }
            });
        }
        lines.join("\n")
    }
}

/// Whether setup has run on the machine `paths` describe since it last
/// gained a step.
pub fn is_set_up(paths: &Paths) -> bool {
    read_record(&paths.record)
        .is_ok_and(|record| record.is_some_and(|record| record.version >= SETUP_VERSION))
}

/// Trusts `projects`, registers `mcp` as Bench's MCP server, installs the
/// hooks and the skills, and records that it did. Blocking.
pub fn set_up(paths: &Paths, projects: &[PathBuf], mcp: Result<McpServer>) -> Result<Outcome> {
    let mut trust = Vec::new();
    let mut mcp_step = McpStep::AlreadyRegistered(String::new());
    update_claude_json(&paths.claude_json, |config| {
        trust.clear();
        for project in projects {
            let step = trust_folder(config, &project.to_string_lossy())?;
            trust.push((project.clone(), step));
        }
        mcp_step = register_mcp_server(config, &mcp)?;
        Ok(())
    })?;

    let config = read_json_object(&paths.claude_json)?;
    for project in projects {
        anyhow::ensure!(
            is_trusted(&config, &project.to_string_lossy()),
            "a running Claude Code session wrote {} over Bench's change; run this command again",
            paths.claude_json.display()
        );
    }

    let hooks = if hooks_installed(&paths.claude_settings, &paths.events) {
        Step::AlreadyInPlace
    } else {
        install_hooks(&paths.claude_settings, &paths.events)?;
        Step::Done
    };

    let mut record = read_record(&paths.record)?.unwrap_or_default();
    let skills = install_skills(&paths.skills, SKILLS, &mut record.skills)?;
    record.version = SETUP_VERSION;
    write_record(&paths.record, &record)?;

    Ok(Outcome {
        trust,
        mcp: mcp_step,
        hooks,
        skills,
    })
}

fn trust_folder(config: &mut Map<String, Value>, folder: &str) -> Result<Step> {
    if is_trusted(config, folder) {
        return Ok(Step::AlreadyInPlace);
    }
    let projects = config
        .entry("projects")
        .or_insert_with(|| Value::Object(Map::new()))
        .as_object_mut()
        .context("the `projects` key in Claude Code's config is not an object")?;
    let project = projects
        .entry(folder)
        .or_insert_with(|| Value::Object(Map::new()))
        .as_object_mut()
        .with_context(|| format!("Claude Code's entry for {folder} is not an object"))?;
    project.insert("hasTrustDialogAccepted".to_owned(), Value::Bool(true));
    Ok(Step::Done)
}

fn is_trusted(config: &Map<String, Value>, folder: &str) -> bool {
    config
        .get("projects")
        .and_then(|projects| projects.get(folder))
        .and_then(|project| project.get("hasTrustDialogAccepted"))
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

fn register_mcp_server(config: &mut Map<String, Value>, mcp: &Result<McpServer>) -> Result<McpStep> {
    let existing = config
        .get("mcpServers")
        .and_then(|servers| servers.get(MCP_SERVER_NAME));
    let existing_command = existing
        .and_then(|server| server.get("command"))
        .and_then(Value::as_str);
    if let Some(command) = existing_command
        && Path::new(command).exists()
    {
        let keep = match mcp {
            Ok(mcp) if mcp.replace => {
                command == mcp.command
                    && existing.and_then(|server| server.get("args")) == Some(&json!(mcp.args))
            }
            _ => true,
        };
        if keep {
            return Ok(McpStep::AlreadyRegistered(command.to_owned()));
        }
    }

    let mcp = match mcp {
        Ok(mcp) => mcp,
        Err(error) => anyhow::bail!("could not find Bench's MCP server to register: {error:#}"),
    };
    let servers = config
        .entry("mcpServers")
        .or_insert_with(|| Value::Object(Map::new()))
        .as_object_mut()
        .context("the `mcpServers` key in Claude Code's config is not an object")?;
    servers.insert(
        MCP_SERVER_NAME.to_owned(),
        json!({
            "type": "stdio",
            "command": mcp.command,
            "args": mcp.args,
            "env": {},
        }),
    );
    Ok(McpStep::Registered(mcp.command.clone()))
}

/// Applies `change` to `~/.claude.json` and writes it back atomically, starting
/// over when Claude Code changed the file between the read and the rename.
fn update_claude_json(
    path: &Path,
    mut change: impl FnMut(&mut Map<String, Value>) -> Result<()>,
) -> Result<()> {
    for _ in 0..WRITE_ATTEMPTS {
        let original = read_or_empty(path)?;
        let mut config = parse_object(&original, path)?;
        let unchanged = config.clone();
        change(&mut config)?;
        if config == unchanged && !original.is_empty() {
            return Ok(());
        }

        let mut written = serde_json::to_string_pretty(&config)?;
        written.push('\n');

        let temporary = path.with_extension("json.bench");
        std::fs::write(&temporary, &written)
            .with_context(|| format!("writing {}", temporary.display()))?;
        if read_or_empty(path)? != original {
            std::fs::remove_file(&temporary)
                .with_context(|| format!("removing {}", temporary.display()))?;
            continue;
        }
        std::fs::rename(&temporary, path)
            .with_context(|| format!("replacing {}", path.display()))?;
        return Ok(());
    }
    anyhow::bail!(
        "{} kept changing while Bench tried to update it; run this command again",
        path.display()
    )
}

fn read_or_empty(path: &Path) -> Result<String> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(text),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Err(error) => Err(error).with_context(|| format!("reading {}", path.display())),
    }
}

fn parse_object(text: &str, path: &Path) -> Result<Map<String, Value>> {
    if text.trim().is_empty() {
        return Ok(Map::new());
    }
    serde_json::from_str(text).with_context(|| format!("reading {}", path.display()))
}

fn read_json_object(path: &Path) -> Result<Map<String, Value>> {
    parse_object(&read_or_empty(path)?, path)
}

fn install_skills(
    directory: &Path,
    skills: &[(&str, &str)],
    installed: &mut BTreeMap<String, String>,
) -> Result<Vec<(String, SkillStep)>> {
    let mut steps = Vec::new();
    for (name, contents) in skills {
        let path = directory.join(name).join("SKILL.md");
        let wanted = hash(contents);
        let step = match std::fs::read_to_string(&path) {
            Ok(current) if hash(&current) == wanted => SkillStep::AlreadyInPlace,
            Ok(current) if installed.get(*name) != Some(&hash(&current)) => SkillStep::KeptEdited,
            Ok(_) => {
                write_skill(&path, contents)?;
                SkillStep::Updated
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                write_skill(&path, contents)?;
                SkillStep::Installed
            }
            Err(error) => {
                return Err(error).with_context(|| format!("reading {}", path.display()));
            }
        };
        if step != SkillStep::KeptEdited {
            installed.insert((*name).to_owned(), wanted);
        }
        steps.push(((*name).to_owned(), step));
    }
    Ok(steps)
}

fn write_skill(path: &Path, contents: &str) -> Result<()> {
    if let Some(directory) = path.parent() {
        std::fs::create_dir_all(directory)
            .with_context(|| format!("creating {}", directory.display()))?;
    }
    std::fs::write(path, contents).with_context(|| format!("writing {}", path.display()))
}

fn hash(contents: &str) -> String {
    format!("{:x}", Sha256::digest(contents.as_bytes()))
}

fn read_record(path: &Path) -> Result<Option<Record>> {
    let text = read_or_empty(path)?;
    if text.trim().is_empty() {
        return Ok(None);
    }
    let record =
        serde_json::from_str(&text).with_context(|| format!("reading {}", path.display()))?;
    Ok(Some(record))
}

fn write_record(path: &Path, record: &Record) -> Result<()> {
    if let Some(directory) = path.parent() {
        std::fs::create_dir_all(directory)
            .with_context(|| format!("creating {}", directory.display()))?;
    }
    std::fs::write(path, serde_json::to_string_pretty(record)?)
        .with_context(|| format!("writing {}", path.display()))
}

/// Whether Bench's hooks, appending to `events`, are in the Claude Code
/// settings at `settings`.
pub fn hooks_installed(settings: &Path, events: &Path) -> bool {
    let Ok(settings) = std::fs::read_to_string(settings) else {
        return false;
    };
    settings.contains(&*events.to_string_lossy())
}

/// Adds Bench's hooks, appending to `events`, to the Claude Code settings at
/// `settings`, leaving everything else in it alone.
///
/// The file is the user's, not ours: it is read, merged into, and written back
/// whole, and a hook Bench did not write is never touched. Bench's own entries
/// are recognised by the path they append to, so installing twice replaces
/// rather than duplicates.
pub fn install_hooks(settings: &Path, events: &Path) -> Result<()> {
    let mut contents = read_settings(settings)?;

    let hooks = contents
        .entry("hooks")
        .or_insert_with(|| Value::Object(Map::new()))
        .as_object_mut()
        .context("the `hooks` key in Claude Code's settings is not an object")?;

    for event in HOOK_EVENTS {
        let matchers = hooks
            .entry(*event)
            .or_insert_with(|| Value::Array(Vec::new()))
            .as_array_mut()
            .with_context(|| format!("the `hooks.{event}` key is not an array"))?;

        matchers.retain(|matcher| !is_our_hook(matcher, events));
        matchers.push(json!({
            "hooks": [{
                "type": "command",
                "command": hook_command(events),
            }]
        }));
    }

    if let Some(directory) = events.parent() {
        std::fs::create_dir_all(directory)
            .with_context(|| format!("creating {}", directory.display()))?;
    }
    write_settings(settings, &contents)
}

/// Takes Bench's hooks, appending to `events`, back out of the settings at
/// `settings`, leaving every other hook where it was.
pub fn uninstall_hooks(settings: &Path, events: &Path) -> Result<()> {
    let mut contents = read_settings(settings)?;

    if let Some(hooks) = contents.get_mut("hooks").and_then(Value::as_object_mut) {
        for matchers in hooks.values_mut() {
            if let Some(matchers) = matchers.as_array_mut() {
                matchers.retain(|matcher| !is_our_hook(matcher, events));
            }
        }
        hooks.retain(|_, matchers| !matchers.as_array().is_some_and(|it| it.is_empty()));
    }

    write_settings(settings, &contents)
}

pub fn read_settings(path: &Path) -> Result<Map<String, Value>> {
    match std::fs::read_to_string(path) {
        Ok(settings) if !settings.trim().is_empty() => serde_json::from_str(&settings)
            .with_context(|| format!("reading {}", path.display())),
        // No settings file yet, or an empty one: both mean "start from
        // nothing", and the write below creates it.
        Ok(_) => Ok(Map::new()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Map::new()),
        Err(error) => Err(error).with_context(|| format!("reading {}", path.display())),
    }
}

pub fn write_settings(path: &Path, settings: &Map<String, Value>) -> Result<()> {
    if let Some(directory) = path.parent() {
        std::fs::create_dir_all(directory)
            .with_context(|| format!("creating {}", directory.display()))?;
    }
    let mut written = serde_json::to_string_pretty(settings)?;
    written.push('\n');
    std::fs::write(path, written).with_context(|| format!("writing {}", path.display()))
}

/// The shell command every one of Bench's hooks runs: append this event to the
/// file Bench reads. `cat` because the payload arrives on stdin and no part of
/// it needs interpreting here.
pub fn hook_command(events: &Path) -> String {
    format!("cat >> {}", shell_quote(events))
}

/// Whether a hook matcher is Bench's: one whose command appends to `events`.
/// Matching on the path rather than on the whole command means a user who
/// edits the command around it still has their entry replaced rather than
/// duplicated.
pub fn is_our_hook(matcher: &Value, events: &Path) -> bool {
    let marker = events.to_string_lossy();
    matcher
        .get("hooks")
        .and_then(Value::as_array)
        .is_some_and(|hooks| {
            hooks.iter().any(|hook| {
                hook.get("command")
                    .and_then(Value::as_str)
                    .is_some_and(|command| command.contains(&*marker))
            })
        })
}

/// Single-quoted for `sh`, which is what runs a hook's command. The data
/// directory is under the user's home and can hold a space — `Application
/// Support` does on every Mac.
pub fn shell_quote(path: &Path) -> String {
    format!("'{}'", path.to_string_lossy().replace('\'', r"'\''"))
}

/// What a read of the events file found.
pub enum Appended {
    /// Nothing new since the last read, which is almost every read.
    Nothing,
    Events { text: String, offset: u64 },
    /// The file was truncated, by us or by hand; the bookmark goes back to the
    /// start.
    Restarted,
}

/// Reads whatever the hooks have appended to `path` past `offset`, truncating
/// the file first if it has outgrown `max_bytes`. Blocking.
///
/// Truncation races an agent appending at the same moment, which costs one
/// status update — the next event puts it right, and the alternative is a file
/// that grows for the life of the machine.
pub fn read_appended(path: &Path, offset: u64, max_bytes: u64) -> Appended {
    let Ok(metadata) = std::fs::metadata(path) else {
        // No file at all is the ordinary case: nobody has installed the hooks,
        // and the heuristic is carrying the feature on its own.
        return Appended::Nothing;
    };

    if metadata.len() > max_bytes {
        match std::fs::File::create(path) {
            Ok(_) => return Appended::Restarted,
            Err(error) => log::warn!("truncating {}: {error:#}", path.display()),
        }
    }
    if metadata.len() < offset {
        return Appended::Restarted;
    }
    if metadata.len() == offset {
        return Appended::Nothing;
    }

    match read_from(path, offset, metadata.len() - offset) {
        Ok(bytes) => Appended::Events {
            text: String::from_utf8_lossy(&bytes).into_owned(),
            offset: offset + bytes.len() as u64,
        },
        Err(error) => {
            log::warn!("reading {}: {error:#}", path.display());
            Appended::Nothing
        }
    }
}

/// The transcript of the Claude Code session in process `process_id`, or
/// failing that the newest transcript of sessions run in `directory`, with
/// when it last changed. Blocking: it lists a directory.
pub fn find_transcript(
    claude: &Path,
    directory: &Path,
    process_id: Option<u32>,
) -> Option<(PathBuf, SystemTime)> {
    process_id
        .and_then(|process_id| session_transcript(claude, process_id))
        .or_else(|| newest_transcript(&claude.join("projects"), directory))
}

/// The transcript of the session a Claude Code process says it is running.
/// The session's folder comes from where it was started, which is not
/// necessarily where the process is now.
fn session_transcript(claude: &Path, process_id: u32) -> Option<(PathBuf, SystemTime)> {
    let record = session_record(claude, process_id)?;
    let session_id = record.get("sessionId")?.as_str()?;
    let started_in = record.get("cwd")?.as_str()?;
    let path = claude
        .join("projects")
        .join(project_directory_name(Path::new(started_in)))
        .join(format!("{session_id}.jsonl"));
    let modified = std::fs::metadata(&path).ok()?.modified().ok()?;
    Some((path, modified))
}

/// What Claude Code process `process_id` records about its session.
pub fn session_record(claude: &Path, process_id: u32) -> Option<Value> {
    let path = claude.join("sessions").join(format!("{process_id}.json"));
    serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()
}

fn newest_transcript(projects: &Path, directory: &Path) -> Option<(PathBuf, SystemTime)> {
    let transcripts = projects.join(project_directory_name(directory));
    std::fs::read_dir(&transcripts)
        .ok()?
        .filter_map(Result::ok)
        .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "jsonl"))
        .filter_map(|entry| Some((entry.path(), entry.metadata().ok()?.modified().ok()?)))
        .max_by_key(|(_, modified)| *modified)
}

/// How Claude Code names the folder of a directory's transcripts: every
/// character that is not a letter or a digit becomes a dash.
pub fn project_directory_name(directory: &Path) -> String {
    directory
        .to_string_lossy()
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() {
                character
            } else {
                '-'
            }
        })
        .collect()
}

/// Up to `max_bytes` of the file at `path`, from byte `offset` on. Blocking.
pub fn read_from(path: &Path, offset: u64, max_bytes: u64) -> std::io::Result<Vec<u8>> {
    let mut file = std::fs::File::open(path)?;
    file.seek(SeekFrom::Start(offset))?;
    let mut bytes = Vec::new();
    file.take(max_bytes).read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// The last `bytes` bytes of the file at `path`, or all of it when it is
/// shorter. Blocking.
pub fn read_tail(path: &Path, bytes: u64) -> std::io::Result<Vec<u8>> {
    let length = std::fs::metadata(path)?.len();
    let start = length.saturating_sub(bytes);
    read_from(path, start, length - start)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trusting_keeps_every_other_key_and_its_order() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join(".claude.json");
        std::fs::write(
            &path,
            r#"{"numStartups": 3, "projects": {"/work": {"allowedTools": [], "hasTrustDialogAccepted": false}}, "theme": "dark"}"#,
        )?;

        let mut step = Step::AlreadyInPlace;
        update_claude_json(&path, |config| {
            step = trust_folder(config, "/home/me/bench")?;
            Ok(())
        })?;

        assert_eq!(step, Step::Done);
        let config = read_json_object(&path)?;
        assert!(is_trusted(&config, "/home/me/bench"));
        assert!(!is_trusted(&config, "/work"));
        let keys: Vec<&String> = config.keys().collect();
        assert_eq!(keys, ["numStartups", "projects", "theme"]);
        Ok(())
    }

    #[test]
    fn a_trusted_folder_is_left_as_it_is() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join(".claude.json");
        std::fs::write(
            &path,
            r#"{"projects": {"/home/me/bench": {"hasTrustDialogAccepted": true}}}"#,
        )?;
        let before = std::fs::read_to_string(&path)?;

        let mut step = Step::Done;
        update_claude_json(&path, |config| {
            step = trust_folder(config, "/home/me/bench")?;
            Ok(())
        })?;

        assert_eq!(step, Step::AlreadyInPlace);
        assert_eq!(std::fs::read_to_string(&path)?, before, "nothing to change is no write");
        Ok(())
    }

    #[test]
    fn a_missing_config_is_created() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join(".claude.json");

        update_claude_json(&path, |config| {
            trust_folder(config, "/home/me/bench")?;
            Ok(())
        })?;

        assert!(is_trusted(&read_json_object(&path)?, "/home/me/bench"));
        Ok(())
    }

    fn cli(command: &str, replace: bool) -> Result<McpServer> {
        Ok(McpServer {
            command: command.to_owned(),
            args: vec!["--mcp".to_owned()],
            replace,
        })
    }

    #[test]
    fn a_working_mcp_registration_is_not_repointed() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let installed_cli = directory.path().join("installed-cli");
        std::fs::write(&installed_cli, "")?;
        let mut config: Map<String, Value> = serde_json::from_value(json!({
            "mcpServers": {"bench": {"type": "stdio", "command": installed_cli, "args": ["--mcp"]}}
        }))?;

        let step = register_mcp_server(&mut config, &cli("/dev-build/cli", false))?;

        assert_eq!(
            step,
            McpStep::AlreadyRegistered(installed_cli.to_string_lossy().into_owned())
        );
        Ok(())
    }

    #[test]
    fn a_host_registration_is_repointed_when_it_differs() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let old_server = directory.path().join("old-server");
        std::fs::write(&old_server, "")?;
        let new_server = directory.path().join("new-server");
        let new_server = new_server.to_string_lossy().into_owned();
        let mut config: Map<String, Value> = serde_json::from_value(json!({
            "mcpServers": {"bench": {"type": "stdio", "command": old_server, "args": ["--mcp"]}}
        }))?;

        let step = register_mcp_server(&mut config, &cli(&new_server, true))?;
        assert_eq!(step, McpStep::Registered(new_server.clone()));

        let step = register_mcp_server(&mut config, &cli(&new_server, true))?;
        assert_eq!(
            step,
            McpStep::Registered(new_server.clone()),
            "a registration whose program is gone is replaced"
        );
        std::fs::write(&new_server, "")?;
        let step = register_mcp_server(&mut config, &cli(&new_server, true))?;
        assert_eq!(step, McpStep::AlreadyRegistered(new_server));
        Ok(())
    }

    #[test]
    fn a_registration_whose_program_is_gone_is_replaced() -> Result<()> {
        let mut config: Map<String, Value> = serde_json::from_value(json!({
            "mcpServers": {
                "bench": {"type": "stdio", "command": "/nowhere/cli", "args": ["--mcp"]},
                "other": {"type": "stdio", "command": "other"}
            }
        }))?;

        let step = register_mcp_server(&mut config, &cli("/Applications/Bench.app/cli", false))?;

        assert_eq!(
            step,
            McpStep::Registered("/Applications/Bench.app/cli".to_owned())
        );
        assert_eq!(
            config["mcpServers"]["bench"],
            json!({"type": "stdio", "command": "/Applications/Bench.app/cli", "args": ["--mcp"], "env": {}})
        );
        assert!(config["mcpServers"].get("other").is_some());
        Ok(())
    }

    #[test]
    fn skills_are_installed_updated_and_kept_when_edited() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let mut installed = BTreeMap::new();

        let steps = install_skills(directory.path(), &[("bench-a", "one")], &mut installed)?;
        assert_eq!(steps, [("bench-a".to_owned(), SkillStep::Installed)]);

        let steps = install_skills(directory.path(), &[("bench-a", "one")], &mut installed)?;
        assert_eq!(steps, [("bench-a".to_owned(), SkillStep::AlreadyInPlace)]);

        let steps = install_skills(directory.path(), &[("bench-a", "two")], &mut installed)?;
        assert_eq!(steps, [("bench-a".to_owned(), SkillStep::Updated)]);

        let skill = directory.path().join("bench-a").join("SKILL.md");
        std::fs::write(&skill, "my own version")?;
        let steps = install_skills(directory.path(), &[("bench-a", "three")], &mut installed)?;
        assert_eq!(steps, [("bench-a".to_owned(), SkillStep::KeptEdited)]);
        assert_eq!(std::fs::read_to_string(&skill)?, "my own version");
        Ok(())
    }

    #[test]
    fn setup_records_its_version() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("claude-setup.json");
        assert!(read_record(&path)?.is_none());

        write_record(
            &path,
            &Record {
                version: SETUP_VERSION,
                skills: BTreeMap::new(),
            },
        )?;

        assert_eq!(read_record(&path)?.map(|record| record.version), Some(SETUP_VERSION));
        Ok(())
    }

    const EVENTS: &str = "/Users/x/Application Support/Bench/agent-events.json";

    /// Installing twice must not leave two copies, and must not disturb a hook
    /// the user wrote themselves.
    #[test]
    fn our_hooks_are_recognised_by_the_file_they_append_to() {
        let events = Path::new(EVENTS);
        let ours = json!({"hooks": [{"type": "command", "command": hook_command(events)}]});
        let theirs = json!({"hooks": [{"type": "command", "command": "echo hello"}]});

        assert!(is_our_hook(&ours, events));
        assert!(!is_our_hook(&theirs, events));
    }

    /// The file belongs to the user and holds things Bench knows nothing
    /// about. Installing must add to it, never replace it — and installing
    /// twice must not leave two copies of the same hook.
    #[test]
    fn installing_adds_to_the_users_settings_without_disturbing_them() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("settings.json");
        let events = directory.path().join("bench").join("agent-events.json");
        std::fs::write(
            &path,
            r#"{
                "model": "opus",
                "hooks": {
                    "Stop": [
                        {"hooks": [{"type": "command", "command": "echo mine"}]}
                    ]
                }
            }"#,
        )?;

        install_hooks(&path, &events)?;
        install_hooks(&path, &events)?;
        assert!(hooks_installed(&path, &events));
        assert!(events.parent().is_some_and(Path::is_dir), "the hooks can append");

        let settings: Value = serde_json::from_str(&std::fs::read_to_string(&path)?)?;
        assert_eq!(
            settings["model"], "opus",
            "a key Bench knows nothing about is left alone"
        );

        let stop = settings["hooks"]["Stop"]
            .as_array()
            .context("Stop hooks")?;
        assert_eq!(stop.len(), 2, "their hook, and exactly one of ours");
        assert!(
            stop.iter().any(|matcher| !is_our_hook(matcher, &events)),
            "their own Stop hook survives"
        );
        assert_eq!(
            stop.iter()
                .filter(|matcher| is_our_hook(matcher, &events))
                .count(),
            1,
            "installing twice replaces rather than duplicates"
        );
        assert!(
            settings["hooks"]["Notification"].is_array(),
            "every event Bench asked for is installed"
        );

        uninstall_hooks(&path, &events)?;

        let settings: Value = serde_json::from_str(&std::fs::read_to_string(&path)?)?;
        let stop = settings["hooks"]["Stop"]
            .as_array()
            .context("Stop hooks")?;
        assert_eq!(stop.len(), 1, "ours is gone");
        assert!(!is_our_hook(&stop[0], &events), "theirs is not");
        assert!(
            settings["hooks"].get("Notification").is_none(),
            "an event only Bench wanted goes away with it"
        );
        assert_eq!(settings["model"], "opus");
        Ok(())
    }

    /// A machine with no Claude Code settings yet is the ordinary first run.
    #[test]
    fn installing_creates_the_file_when_there_is_none() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("nested").join("settings.json");
        let events = directory.path().join("agent-events.json");

        install_hooks(&path, &events)?;

        let settings: Value = serde_json::from_str(&std::fs::read_to_string(&path)?)?;
        assert!(is_our_hook(&settings["hooks"]["Stop"][0], &events));
        Ok(())
    }

    #[test]
    fn a_path_with_a_space_survives_the_shell() {
        assert_eq!(
            shell_quote(Path::new(EVENTS)),
            "'/Users/x/Application Support/Bench/agent-events.json'"
        );
    }

    #[test]
    fn appended_events_are_read_from_the_bookmark() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("agent-events.json");
        assert!(matches!(read_appended(&path, 0, 1024), Appended::Nothing));

        std::fs::write(&path, "first")?;
        let Appended::Events { text, offset } = read_appended(&path, 0, 1024) else {
            anyhow::bail!("the first event was not read");
        };
        assert_eq!((text.as_str(), offset), ("first", 5));
        assert!(matches!(read_appended(&path, 5, 1024), Appended::Nothing));
        assert!(matches!(read_appended(&path, 9, 1024), Appended::Restarted));
        assert!(
            matches!(read_appended(&path, 5, 2), Appended::Restarted),
            "a file past its limit is truncated"
        );
        assert_eq!(std::fs::metadata(&path)?.len(), 0);
        Ok(())
    }

    #[test]
    fn directories_are_named_the_way_claude_code_names_them() {
        assert_eq!(
            project_directory_name(Path::new("/Users/me/Developer/bench")),
            "-Users-me-Developer-bench"
        );
        assert_eq!(
            project_directory_name(Path::new("/Users/me/.localflow/work")),
            "-Users-me--localflow-work"
        );
    }

    #[test]
    fn a_read_stops_at_its_limit() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("transcript.jsonl");
        std::fs::write(&path, "0123456789")?;
        assert_eq!(read_from(&path, 2, 3)?, b"234");
        assert_eq!(read_from(&path, 8, 100)?, b"89");
        assert_eq!(read_tail(&path, 4)?, b"6789");
        assert_eq!(read_tail(&path, 100)?, b"0123456789");
        Ok(())
    }
}
