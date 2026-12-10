//! `bench: set up Claude` prepares Claude Code on this machine for the agents
//! Bench starts, in one step that is safe to repeat.
//!
//! An agent Bench starts in a fresh worktree must not stop at anything a
//! person has to answer before it has even read its task. Claude Code asks
//! whether to trust every folder it has not seen, with "No, exit" selected, so
//! a task pasted into that dialog quits Claude. For a git repository, Claude
//! Code keys trust by the repository's main checkout, and every worktree of it
//! shares that trust, while a trusted folder above the repository counts for
//! nothing. So setup trusts the main checkout of every project open in Bench,
//! which covers each worktree Bench makes of them.
//!
//! Folder trust and user-scope MCP servers both live in `~/.claude.json`,
//! which Claude Code rewrites whole and often, from every running session. It
//! is written here by reading it, changing only Bench's keys, and renaming a
//! complete copy over it, retrying when it changed underneath; then read back,
//! because a session that loaded the file before the rename can still write
//! its older copy over it.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result};
use gpui::{App, AppContext as _, TaskExt as _, actions};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use workspace::{MultiWorkspace, Toast, Workspace, notifications::NotificationId};

actions!(
    bench,
    [
        /// Prepares Claude Code for the agents Bench starts: trusts the
        /// projects open in Bench and their worktrees, reports agent status to
        /// Bench, lets agents use Bench's MCP server, and installs Bench's
        /// skills.
        SetUpClaude,
    ]
);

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

pub(crate) fn init(cx: &mut App) {
    cx.observe_new(|workspace: &mut Workspace, _, _| {
        workspace.register_action(|_, _: &SetUpClaude, _, cx| {
            let cli = cli_path(cx);
            let projects = main_checkouts(cx);
            let task = cx.background_spawn(async move {
                set_up(&Paths::for_this_machine(), &projects, cli)
            });
            cx.spawn(async move |workspace, cx| {
                let message = match task.await {
                    Ok(outcome) => outcome.summary(),
                    Err(error) => {
                        log::error!("setting up Claude Code: {error:#}");
                        format!("Could not set up Claude Code: {error:#}")
                    }
                };
                workspace.update(cx, |workspace, cx| {
                    workspace.show_toast(
                        Toast::new(NotificationId::unique::<SetUpClaude>(), message),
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
    read_record(&Paths::for_this_machine().record)
        .is_ok_and(|record| record.is_some_and(|record| record.version >= SETUP_VERSION))
}

/// The main checkout of every repository open in a local project in any of
/// Bench's windows, which is what Claude Code keys a repository's trust by.
fn main_checkouts(cx: &App) -> Vec<PathBuf> {
    let mut checkouts: Vec<PathBuf> = Vec::new();
    for window in cx.windows() {
        let Some(multi_workspace) = window
            .downcast::<MultiWorkspace>()
            .and_then(|window| window.read(cx).ok())
        else {
            continue;
        };
        for workspace in multi_workspace.workspaces() {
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

/// Every file setup reads or writes, so that tests can point them elsewhere.
struct Paths {
    /// Claude Code's `~/.claude.json`.
    claude_json: PathBuf,
    /// `~/.claude/skills`.
    skills: PathBuf,
    /// What setup did last, in Bench's data folder.
    record: PathBuf,
}

impl Paths {
    fn for_this_machine() -> Self {
        let home = paths::home_dir();
        Self {
            claude_json: home.join(".claude.json"),
            skills: home.join(".claude").join("skills"),
            record: paths::data_dir().join("claude-setup.json"),
        }
    }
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
enum Step {
    Done,
    AlreadyInPlace,
}

#[derive(Debug, PartialEq)]
enum McpStep {
    Registered(PathBuf),
    /// Another `bench` server is registered and its program exists, such as
    /// the installed Bench's while a development build runs setup. It is left
    /// alone rather than repointed.
    AlreadyRegistered(String),
}

#[derive(Debug, PartialEq)]
enum SkillStep {
    Installed,
    Updated,
    AlreadyInPlace,
    /// The person changed the file since Bench wrote it.
    KeptEdited,
}

#[derive(Debug)]
struct Outcome {
    trust: Vec<(PathBuf, Step)>,
    mcp: McpStep,
    hooks: Step,
    skills: Vec<(String, SkillStep)>,
}

impl Outcome {
    fn summary(&self) -> String {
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
            McpStep::Registered(cli) => {
                format!("Registered Bench's MCP server ({}).", cli.display())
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

fn set_up(paths: &Paths, projects: &[PathBuf], cli: Result<PathBuf>) -> Result<Outcome> {
    let mut trust = Vec::new();
    let mut mcp = McpStep::AlreadyRegistered(String::new());
    update_claude_json(&paths.claude_json, |config| {
        trust.clear();
        for project in projects {
            let step = trust_folder(config, &project.to_string_lossy())?;
            trust.push((project.clone(), step));
        }
        mcp = register_mcp_server(config, &cli)?;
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

    let hooks = if crate::hooks::installed() {
        Step::AlreadyInPlace
    } else {
        crate::hooks::install()?;
        Step::Done
    };

    let mut record = read_record(&paths.record)?.unwrap_or_default();
    let skills = install_skills(&paths.skills, SKILLS, &mut record.skills)?;
    record.version = SETUP_VERSION;
    write_record(&paths.record, &record)?;

    Ok(Outcome {
        trust,
        mcp,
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

fn register_mcp_server(config: &mut Map<String, Value>, cli: &Result<PathBuf>) -> Result<McpStep> {
    let existing = config
        .get("mcpServers")
        .and_then(|servers| servers.get(MCP_SERVER_NAME))
        .and_then(|server| server.get("command"))
        .and_then(Value::as_str);
    if let Some(command) = existing
        && Path::new(command).exists()
    {
        return Ok(McpStep::AlreadyRegistered(command.to_owned()));
    }

    let cli = match cli {
        Ok(cli) => cli.clone(),
        Err(error) => anyhow::bail!("could not find Bench's `cli` to register: {error:#}"),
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
            "command": cli.to_string_lossy(),
            "args": ["--mcp"],
            "env": {},
        }),
    );
    Ok(McpStep::Registered(cli))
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

    #[test]
    fn a_working_mcp_registration_is_not_repointed() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let installed_cli = directory.path().join("installed-cli");
        std::fs::write(&installed_cli, "")?;
        let mut config: Map<String, Value> = serde_json::from_value(json!({
            "mcpServers": {"bench": {"type": "stdio", "command": installed_cli, "args": ["--mcp"]}}
        }))?;

        let step = register_mcp_server(&mut config, &Ok(PathBuf::from("/dev-build/cli")))?;

        assert_eq!(
            step,
            McpStep::AlreadyRegistered(installed_cli.to_string_lossy().into_owned())
        );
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

        let step = register_mcp_server(&mut config, &Ok(PathBuf::from("/Applications/Bench.app/cli")))?;

        assert_eq!(step, McpStep::Registered(PathBuf::from("/Applications/Bench.app/cli")));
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
}
