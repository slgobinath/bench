# Agents that drive agents

Let any Claude agent running in Bench start another Claude in a worktree, send it messages, wait for it, and read what it did, on this machine or on an SSH host. The use case that drives the design: an agent on the Mac creates a worktree on the SSH server, syncs the repos there, hands the task over, and gets the result and the commits back.

## Decisions so far

- **Any agent can spawn agents**, not only the board lead. Safeguards are lineage, visibility and limits, not gating.
- **Agents are real terminal tabs** running the interactive TUI, so the person can watch any of them and take over. No headless `claude -p`.
- **Permission prompts stay with the person.** An agent never answers another agent's permission prompt. `wait_for_agent` reports the prompt, and the caller can `focus_worktree`.
- **A handover sends a brief and a synced branch, not a Claude session.** Sessions live per machine and per directory, so resuming one across hosts doesn't work.
- **When a child finishes, Bench notifies its parent.** Nothing syncs automatically. The parent reads the report and decides whether to sync the child's work back with `sync_worktree`.
- **One setup command, `bench: set up Claude`, prepares a machine for Bench agents.** It trusts every project open in Bench up front, which covers their worktrees, and installs Bench's skills, among other things. See [Setup command](#setup-command).
- **Briefs, messages and reports go in `.bench/` inside the worktree,** excluded from git via `info/exclude`.
- **At most 8 agents run at once,** counted across all hosts. It's a setting.

## What exists and what's missing

| Need | Today | Where |
|---|---|---|
| Start Claude in a worktree tab | Types `claude\r` into a shell tab. No args. | `agent_ui/src/claude_terminal.rs:291` `launch`, `:489` |
| Put text in its composer | Bracketed paste, **never submitted** (no `\r`) | `claude_terminal.rs:193` `paste`; `zed_actions::claude::SendText` |
| Write to a terminal | `Terminal::paste` / `input` work for local and attached remote tabs | `terminal/src/terminal.rs:2582`, `:2311` |
| Agent state | `Idle / Working / NeedsInput` from hooks + output heuristic, keyed by terminal `EntityId` | `agent_tracker/src/agent_tracker.rs:149`, `:987` |
| Agent's reply text | **Not extracted.** The transcript reader keeps only tool use, `end_turn`, recap. | `agent_tracker/src/activity.rs:259` |
| Remote agent state | Presence + output heuristic only. Hooks and transcripts are read from **local** files. | `activity.rs`, `hooks.rs:52`, `claude_model.rs:190` |
| Who called a tool | **Unknown.** `ToolContext` has only `client_directory` and `client_host`. | `context_server/src/listener.rs:512` |
| Host in addressing | `list_projects` includes remote projects but **has no host field**. `find_project`, focus and delete match by path only. | `bench_mcp.rs:205`, `:854` |
| Create a worktree on a host | Works, from the host's default branch, without fetching | `worktree_panel.rs:2388`, `:5942` |
| Sync a Mac worktree ↔ a host worktree | **None.** Only `git pull --ff-only` / `git push` against the upstream. | `worktree_panel.rs:5991` |
| Nested repos under `repos/` | Discovered with the local fs only | `worktree_panel.rs:5448` |

## Findings from the TUI paste test (Claude Code 2.1.299)

These come from driving a real Claude under a pty and reading its transcript.

- **Paste then `\r` in one write submits reliably.** No delay is needed.
- **A message sent while the agent is busy is queued** ("Press up to edit queued messages") and runs after the current turn. So `send_to_agent` doesn't need to wait for idle.
- **A long paste arrives wrapped in `<pasted_content>`,** which the model is told not to treat as the user's instructions. Measured: one line of 410 characters → plain; one line of 1,571 characters → wrapped; 3 short lines → plain; 10 short lines → wrapped.
  → **A brief is never pasted.** Bench writes it to a file and pastes a single line that points to the file.
- **A new folder shows the trust dialog, with "No, exit" selected by default.** If a brief is pasted plus `\r` at that moment, Claude exits. Worktrees Bench creates are new folders, so without setup this happens on the first agent in every new worktree, local or remote.
- **For a git repo, trust is keyed by the main checkout.** A plain folder inherits trust from a trusted parent folder. A git repo doesn't: a trusted folder above it still shows the dialog. A git worktree shares its main checkout's trust: once the main checkout has `hasTrustDialogAccepted: true`, every worktree of it opens without the dialog. Claude records no entry for the worktree itself. So trusting `~/bench` does nothing for Bench's worktrees, and trusting each project's main checkout covers all of them, including ones created later.

## Design

### Agent identity and lineage

- Bench gives every agent it starts an **agent id**, and records `{id, parent, worktree, host, terminal, started_at}` in the KVP so it survives restarts.
- Every terminal gets `BENCH_AGENT_ID` in its environment:
  - Local terminals: add it at `terminal.rs:661`.
  - Remote terminals: set it on the host side through `remote_server --terminal-open`, since local env doesn't cross ssh.
- **Caller identity:** Claude Code launches the MCP bridge as its child, so the bridge inherits `BENCH_AGENT_ID`. Both bridges send it as a new `agent` field in `zed/clientDirectory` (`ClientDirectoryParams`), and `ToolContext` gains `client_agent`.
  - Bridges: `cli --mcp` at `cli/src/main.rs:815`, `remote_server --mcp-bridge` at `remote_server/src/main.rs:133`.
- **Agents the person started by hand** have no id until one is assigned. Every terminal gets an id when it's created, not only the ones `start_agent` opens.
- **The board shows agents as a tree** grouped by parent, with one action that stops an agent and its descendants.

### Tools

Every worktree argument is a `path` plus an optional `host`. Leaving out `host` means this Mac, or the caller's own host for an agent running there.

**`start_agent { worktree, host?, message, report_back = true, model? }` → `{ agent }`**
1. Refuses when `max_running_agents` is reached (default 8, counted across hosts).
2. Refuses, naming the command, when `bench: set up Claude` hasn't been run on the worktree's machine. Otherwise the new agent would hit the trust dialog, and couldn't report back or sync.
3. Opens a tab with `claude_terminal::launch` and waits for `claude` to be in the foreground. As a backstop, it checks the screen (`last_n_non_empty_lines`) for the trust dialog before sending anything. If the dialog is showing, `start_agent` returns an error instead of pasting. That happens for a project that was opened after setup last ran.
4. Delivers `message` the way `send_to_agent` does.

**`send_to_agent { agent, message }` → `{ state }`**
- A message of up to 3 lines and 400 characters is pasted as is, plus `\r`.
- A longer one is written to `<worktree>/.bench/messages/<agent>-<n>.md`, and Bench pastes `Read .bench/messages/<agent>-<n>.md and follow it.` plus `\r`.
- `.bench/` is added to the repo's `info/exclude`.
- Remote files are written through the project's fs.

**`wait_for_agent { agent, timeout_seconds ≤ 50, cursor? }` → `{ state, question?, reply?, cursor }`**
- Returns as soon as the agent is idle after a turn, or waiting on the person, or when the timeout passes. Call it again to keep waiting.
- Timeouts stay under 50 seconds because MCP calls time out.
- Refuses to wait on the caller's own ancestor.
- `question` is the hook `Notification` text. `reply` is the agent's last reply.

**`read_agent { agent, cursor? }` → `{ entries, cursor }`**
- The agent's transcript after `cursor`: prompts, reply text, tools used and recaps.
- Needs `activity.rs` to keep assistant `text` blocks, which it drops today.

**`interrupt_agent { agent, descendants = false }`** sends Esc.

**`sync_worktree { from, to }`** is described under Repo sync.

**`report_back`** happens without any tool call:
- When a child started with `report_back` finishes a turn and is idle, Bench writes its reply to `.bench/reports/<agent>.md` in the parent's worktree.
- Then it pastes `Agent <id> (<worktree> on <host>) finished: read .bench/reports/<agent>.md` into the parent's tab.
- If the parent is busy, Claude queues the message.
- Bench does not sync anything. The parent decides whether to call `sync_worktree` to bring the child's work back.
- This is what lets a Mac agent hand over a task, end its turn, and be woken hours later.
- **If the parent's tab is gone,** Bench notifies the person instead, the way agents waiting on input do today.
- **If the child stops at a permission prompt,** Bench notifies the person, not the parent.

**Changes to existing tools:**
- `list_projects` and `board` return `host` on projects and worktrees, and every agent with its `id` and `parent`.
- Two hosts with the same path no longer collapse into one row (the dedup in `bench_mcp.rs:343`).
- `create_worktree`, `focus_worktree` and `delete_worktree` take `host`, and `find_project` matches on host plus path.

### Remote agent state

`wait_for_agent`, `read_agent` and `report_back` all need hooks and transcripts. Today Bench reads those only from the Mac's files.

- **Hooks on the host:** install the same `cat >>` hooks into the host's `~/.claude/settings.json`, writing to `~/.bench/agent-events.json`. This is the same opt-in path the status line already takes there.
- **Serving them:** `remote_server` reads that file and the transcripts on the host, and serves them over proto:
  - Agent state rides on the 2-second `ListTerminalSessions` poll (`TerminalForeground` gets `agent_state`, `question` and `session_id`).
  - A new request `ReadAgentTranscript { session_id, cursor }` returns the parsed entries.
- The transcript parser in `activity.rs` moves somewhere both Bench and `remote_server` can use it.
- Writing to a remote agent needs its tab to be attached, because the terminal_host protocol has no input request. That holds while Bench is running, which it must be anyway.

### Repo sync

`sync_worktree { from, to }` copies a worktree's branch to another worktree, in either direction, over Bench's own SSH connection.

1. **Commits:** a `git bundle` of the branch is piped through `RemoteClient::build_command` into `git fetch` on the other side. The host needs no git credentials, and nothing is pushed to origin.
2. **Uncommitted and untracked work:** Bench snapshots it as a commit without touching the person's index or branch: `GIT_INDEX_FILE=<tmp> git add -A`, then `write-tree`, then `commit-tree -p HEAD`. It goes into the bundle under `refs/bench/wip/<id>`, and the other side checks out the branch and applies the snapshot's diff.
3. **Nested repos:** the same steps for each repo under `repos/`. On a host they're discovered with `git` over `build_command`, not the local fs.
4. **When `to` doesn't exist yet,** the branch is fetched into the host's main checkout first. Then the worktree is created with `use_existing_branch`. Today's `create_worktree` would start it from the host's default branch instead.
5. **Refuses** if `to` has its own uncommitted changes or a commit that `from` doesn't have. It reports what differs and never overwrites.

### The handover, end to end

1. The Mac agent calls `create_worktree { project, host: "server", name, start_agent: false }`.
2. It calls `sync_worktree { from: <its worktree>, to: <new one on server> }`.
3. It calls `start_agent { worktree, host: "server", message: <brief>, report_back: true }`, and ends its turn.
4. The server agent works. Its permission prompts reach the person through the board and notifications.
5. The server agent ends its turn with a summary of what it did, as the `bench-handover` skill tells it to. Bench writes that summary as the report and notifies the Mac agent.
6. The Mac agent reads the report and, if it wants the work, calls `sync_worktree { from: <server worktree>, to: <its own worktree> }`.

The `bench-handover` skill guides both sides:
- **The parent:** what a good brief contains, and the order of the calls.
- **The child:** commit as it goes, end with a summary, and don't sync back itself.

### Setup command

`bench: set up Claude` is a command palette action. It prepares Claude Code on a machine for agents that Bench starts.
- It runs on this Mac.
- In a remote project's window, it also runs on that project's host, using `RemoteClient::build_command` as `mcp_forward::install` does.
- Each step is idempotent. Afterwards Bench shows what changed and what was already in place, and the command is safe to run again after an update.

Steps:
1. **Trust every project open in Bench:** for the main checkout of each repository in a local project, which is the parent of its git common dir, set `projects["<checkout>"].hasTrustDialogAccepted = true` in that machine's `~/.claude.json`. A project added later needs setup run again; `start_agent` says so when it finds the trust dialog.
   - Claude Code rewrites this file often, sometimes from several running sessions. Bench reads it, changes only that one key, writes to a temporary file and renames it over the original.
   - If the file changed between the read and the rename, Bench retries.
2. **Install the hooks:** what `InstallClaudeHooks` does today (`agent_tracker/src/hooks.rs:280`). On a host they write to `~/.bench/agent-events.json`.
3. **Register Bench's MCP server:**
   - Locally: `claude mcp add --scope user bench -- <cli> --mcp`.
   - On a host: what `InstallMcpOnHost` does today (`remote/src/mcp_forward.rs:67`).
4. **Install Bench's skills:**
   - Embedded in the Bench binary and written to `~/.claude/skills/bench-<name>/SKILL.md`, starting with `bench-handover`.
   - The `bench-` prefix keeps them from colliding with project skills, such as the `lead` skill some projects carry in `.claude/skills/`.
   - A skill whose file the person has edited is left alone and reported, not overwritten.
5. **Record that setup ran,** with the Bench version, so `start_agent` can check it.

The existing individual actions stay, for anyone who wants only one piece. The status line (`InstallClaudeStatusLine`) stays separate, because it replaces the person's own status line.

## Status

- **Phase 0 is built:** `bench: set up Claude` (`agent_tracker/src/claude_setup.rs`). Its steps are unit tested. The command itself hasn't been run from the palette yet.
- **Phase 1 is built:** `start_agent`, `send_to_agent`, `wait_for_agent`, `read_agent` and `interrupt_agent` (`bench_mcp/src/agents.rs`), with report-back and the `max_running_agents` limit. They were tested end to end against a dev build with real Claude Code agents:
  - the setup check and the trust-dialog check
  - a brief written to a file, and a typed follow-up
  - waiting for replies
  - report-back over two turns
  - refusing to wait on an ancestor
  - interrupting descendants
  - the agent limit
- **Phase 1 gaps:**
  - Lineage is kept in memory, so it is lost when Bench restarts (the plan said the KVP).
  - A Claude found at the trust dialog is left there for the person to answer.
- **Phase 2 is built:** `list_projects`, `board`, `create_worktree`, `start_agent`, `focus_worktree` and `delete_worktree` give and take `host`, the SSH host's connection name, null for this Mac. As an input, `local` names this Mac. Without `host`, a path means the worktree on the caller's own machine, or the only worktree at that path. Projects on two hosts at the same path are listed apart. The worktree panel's lookups (`worktree_workspace`, `show_worktree`, `delete_worktree_at`, `create_worktree_in_project`) take the host.
- **Phase 3 is built**, differently from the design above: the host serves bytes and the Mac parses them, so the transcript parser didn't have to move.
  - The parts of setup, hooks and transcript lookup that need no window moved to a new crate, `claude_files`, which `remote_server` also uses.
  - New requests `ReadAgentEvents`, `ReadAgentTranscript`, `SetUpClaude` and `ClaudeSetUpStatus` (`proto/task.proto`), handled in `remote_server/src/headless_project.rs`. The host's hooks append to `~/.bench/agent-events.json`, and its setup record is `~/.bench/claude-setup.json`.
  - `AgentTracker` finds each remote terminal's host through its project, reads every host with agents once a second, and keeps that host's hook reports apart from this Mac's. Remote agents now get state, question, model, activity and replies.
  - `bench: set up Claude` asks before also setting up every connected SSH host: it forwards the MCP socket, and the host's server trusts that host's projects, registers Bench's MCP server and installs the hooks.
  - The agent tools work on host agents. `.bench/` files on a host are written by `sh` over the project's connection.
- **Phases 2 and 3 gaps:**
  - Not yet tried against a real host. Unit tests cover the host's transcript reads, chunked transcript parsing and host choice.
  - Remote agents in sessions no tab is attached to aren't tracked, as before.
  - A host whose Bench server predates these requests reports no agent state, and `start_agent` there says to reconnect.

## Phases

0. **Setup command, locally:** trust for each open project's main checkout, hooks, MCP registration, the skills mechanism (no skills ship until `bench-handover` in phase 5), and the setup record.
1. **Identity + local orchestration:**
   - Agent ids in the terminal env, `client_agent` in `ToolContext`, lineage in the KVP.
   - `start_agent`, `send_to_agent`, `wait_for_agent`, `read_agent`, `interrupt_agent` and `report_back`, all on this Mac.
   - Reply text in `activity.rs`.
   - Testing: an end-to-end test drives two real Claudes under a dev build, as in the `bench_mcp` and pty notes.
2. **Host addressing:** `host` in `list_projects`, `board`, `create_worktree`, `focus_worktree`, `delete_worktree` and `find_project`, plus the dedup fix.
3. **Remote agent state:** the setup command on hosts (trust, hooks, MCP, skills), the shared transcript parser, the `ListTerminalSessions` extension and `ReadAgentTranscript`. After this, phase 1's tools work against host agents.
4. **`sync_worktree`:** bundles, the WIP snapshot, nested repos, creating `to` from the synced branch, and the refusal rules.
5. **Handover skill and board tree:** the `bench-handover` skill's content, the board's agent tree and the stop-descendants action. The `max_running_agents` setting is enforced from phase 1.

Phases 1 and 2 are useful on their own, for local fan-out. Remote handover needs all five.

## Settled questions

1. **Sync back:** Bench notifies the parent, and the parent decides whether to sync. Nothing syncs automatically, and the child doesn't sync back itself.
2. **Trust:** `bench: set up Claude` trusts each project's main checkout, which covers all of that project's worktrees. The answer was `~/bench`, but testing showed that Claude Code doesn't inherit trust from a parent folder into a git repo.
3. **`.bench/` in the worktree:** yes, excluded via `info/exclude`.
4. **`max_running_agents`:** 8, counted across all hosts, as a setting.

## Risks

- **Claude Code's TUI behavior isn't a contract.** The `<pasted_content>` threshold, queuing and the trust dialog can change between versions. Keep the pty test as a check to rerun when Claude Code updates.
- **`claude\r` is typed into a shell.** The person typing in the tab at the same moment, or a slow shell, can garble it. `launch` already refuses when the person has typed, so `start_agent` must surface that error instead of retrying blindly.
- **A message from one agent is another agent's prompt.** A prompt-injected agent can instruct its children, and that can't be prevented. It is bounded by permission prompts staying with the person, and by lineage making it visible where an instruction came from.
- **Setup trusts every project open in Bench,** on the grounds that the person opened them. The setup command's summary lists each project it trusted.
- **Writing `~/.claude.json` can race with Claude Code,** which rewrites the whole file. The read, change one key, rename and retry approach narrows the window but can't close it. After writing, setup reads the key back and reports if it was lost.
