> [!IMPORTANT]
> Remove this line to confirm you've reviewed this PR before submitting.

# Bench

**An agentic IDE for working across many repositories and many worktrees at once.**

![Bench: the worktree panel on the left, the New Worktree dialog linking a Linear issue, and the project tree on the right](branding/screenshot.png)

Bench is where the agents do the typing and you do the steering. Each task gets its own git worktree, each worktree gets its own agent running in a terminal, and the editor is the bench they all sit on. You pick up a Linear issue, Bench makes a worktree for it, starts Claude Code in it, and tells you when the agent needs you.

It is a native desktop app written in Rust, with a GPU-rendered interface, so it stays responsive with a dozen projects open. It was built by an IntelliJ fan and keeps what that world gets right: a project tree that stays put, a tinted title bar per project, tabs for everything, and a sidebar that answers "what am I working on?" at a glance.

## Worktrees first

Most IDEs treat a worktree as something you open once in a while. Bench treats it as the unit of work.

- **The worktree panel** lists every project you have added and every worktree of each, whether it is open or not. Click one to switch to it, click **+** to create one, hover to delete one. Every worktree lives in one predictable place, `~/bench/<project>/<name>`, and its name is also its branch.
- **Group, sort and reorder.** Group the panel by agent status, phase of work, or Linear status, and sort it to match. Or drag projects and worktrees into your own order.
- **Multi-repo projects.** A workspace repository can keep other repositories under something like `repos/`, driven by a manifest. Bench understands this layout. The nested repositories stay visible to the editor, git and language servers, but their worktrees do not clutter the panel. Only your project's own worktrees are listed.
- **Every row tells you what is going on.** Each worktree shows its linked Linear issue and status, whether its pull request is open, merged or closed, and a dot for the agents running in it: working, idle, or waiting for you.
- **Keep `main` in step with its upstream.** When the repository's own checkout has commits to push or pull, its card shows a sync button. It pulls (fast-forward only) and then pushes, and shows git's reason if it cannot.
- **Title bar tinted per worktree**, like IntelliJ's project colours. The colour comes from the worktree's path, so the same worktree is the same colour in every window and after every restart, with nothing to configure.
- **Worktrees made by other tools stay out.** Use `worktree_panel.include` and `worktree_panel.exclude` to limit the panel to your own worktree folders.
- **The sidebar follows you.** The worktree and Linear panels stay open or closed as you move between worktrees, and the worktree panel keeps the same width everywhere.

## Agents in terminals

Bench runs your agents where they already live, in the terminal. It does not replace them with an agent of its own.

- **Terminals survive restarts.** A background terminal host owns every shell. Quitting, crashing or updating Bench leaves your agents running, and each terminal reattaches to the same screen and scrollback when Bench comes back.
- **Bench knows what your agents are doing.** Any terminal running `claude`, `codex`, `gemini` or `aider` is tracked. Bench sends a system notification when an agent stops to ask you something or finishes a turn, and keeps your Mac awake while one is working. Run `agents: install claude hooks` so Claude Code reports its status exactly rather than having Bench infer it from terminal output.
- **A board in the main checkout.** `board: open board` lists every worktree of the project by what wants you: the question an agent is waiting on, commits with no pull request in any of the worktree's repositories (nested ones under `repos/` included), merged worktrees ready to delete, two agents in one worktree, and each agent's latest recap. Click a card to go to its worktree. **Start Lead Agent** in its header opens Claude Code beside the cards, on the board itself: it tells you what needs you, passes your answers on to the worktrees' agents and takes you to a worktree when only you can act there. It runs over ACP in the main checkout and keeps nothing the board doesn't show, so closing it loses nothing.
- **Send code to the agent.** Press `cmd->` to send the selection to the Claude Code running in the current worktree. You can also send a file from its tab or the project panel, a commit from the history, a diagnostic straight from the error popover, or a Linear issue's link from its tab or the Issues panel. If no agent is running, Bench starts one. It pastes a mention into the composer and never submits for you.
- **Paste images into the terminal.** A screenshot on the clipboard goes straight to the agent, including in terminals on SSH hosts.

![Send to Agent in the editor's context menu, with the mention README.md:10 landing in Claude Code's composer below](branding/send-to-agent.png)

## Agents that drive Bench

Bench runs an MCP server, `bench_mcp`, so the agents in your terminals can use the editor they are sitting in. They can list your projects, create a worktree, read the open files and the active editor, read diagnostics, and open an HTML file. A lead agent in the main checkout can read the board (`board`), bring a worktree to the front for you (`focus_worktree`), and delete a finished one once you confirm it in Bench (`delete_worktree`). Agents running on SSH hosts can reach it too: run `bench: install mcp on host` once for each host.

## A browser in a tab

Bench has a built-in browser tab, and the same MCP server lets an agent use it: open a page, navigate, read a snapshot of the page, click, type, press keys, evaluate script, read the console log and take a screenshot. An agent can check its own frontend work without leaving the worktree. Pages served from an SSH host are forwarded to your Mac automatically.

## Remote projects over SSH

Keep the project, its worktrees and its shells on another machine and work on it from Bench.

- **Remote terminals persist.** They live in a terminal host on the remote machine, and Bench reconnects with backoff when the connection drops, so work survives your Mac sleeping.
- **The worktree panel knows remote hosts**, including their worktrees after a restart, and creates and deletes worktrees there.
- **Pull requests and Claude plan usage** show for remote projects as well. The host needs no GitHub CLI of its own.

## Linear, built in

Paste a personal API key once. Bench keeps it in your system keychain, and `LINEAR_API_KEY` works too.

- **Issues panel.** Search your issues and filter them by assignee, status, cycle, project and label, all behind one filter button. Issues are grouped by status unless you choose otherwise.
- **Enter widens a search that found nothing.** Pressing Enter on a search with no results searches again across every assignee, unassigned issues and closed ones, without touching the filters. Changing the search or a filter goes back to them.
- **Issues open as tabs.** An issue opens in a tab with its status, assignee, labels, description and comments. **Open in Linear** is one click away.
- **Create a worktree for an issue.** Link an issue in the New Worktree dialog, or use **Create Worktree** on any issue. Bench names the worktree after the branch Linear suggests, moves the issue to *In Progress* and assigns it to you if nobody has it.
- **Send an issue to the agent.** Right-click an issue's tab, or use the sparkle button on its row in the Issues panel, to put the issue's link into the Claude Code composer of the current worktree.
- **Worktrees are linked through their branch name**, the same way Linear links branches, so a worktree you made by hand is linked too. Nothing extra is stored.
- **Dashboard.** See issues completed per week or month, where the rest stand as a donut chart in your teams' own colours, how the current cycle is going, and your median cycle time. It has its own filters.

![The Linear dashboard: this week's and month's counts, issues completed per week, and a donut chart of issues by status](branding/linear-dashboard.png)

## Git and GitHub

- **Pull Requests tab** in the git panel, backed by the GitHub CLI you are already signed in to. Bench holds no token of its own.
- **Changed files beside the diff.** The multi-file diff views list the changed files alongside the diff, as a flat list or a tree, and you can click one to jump to it.
- **Light on git.** Bench spaces out the git commands that file changes trigger and limits how many repositories run them at once, so a dozen busy worktrees do not keep your fans spinning.

## Language support

- **Java and Dart projects nested below the root** get their language servers rooted at the nearest Maven, Gradle or `pubspec.yaml` manifest, not at the top of the repository.
- **Your login shell environment** is captured once and reused, with direnv applied on top, so tools launched from Bench see the same `PATH` as your terminal.

## Less in the way

Bench is single-player, and its collaborators are agents. The collaboration panel button, the sign-in button, the inline assistant, the edit predictions button and the branch name in the title bar (a worktree is already named after its branch) are hidden by default. Menus have a little more room to breathe.

## Navigation shortcuts

On macOS, Bench puts navigation history on the keys browsers and Xcode use, so you can follow a reference with Cmd+Click and go back without lifting your hand off Cmd.

| Action | Key |
|---|---|
| Go back | `cmd-[` |
| Go forward | `cmd-]` |
| Outdent | `ctrl-[` |
| Indent | `ctrl-]` |
| Search in project | `cmd-alt-f` |
| Text finder | `cmd-shift-f` |

## Getting started

Bench is developed on macOS. To build it and install it into `/Applications`:

```sh
script/with-bench-branding script/bundle-mac -i
```

That is an optimized build, and the one to use day to day. Add `-d` for a debug build only when you are debugging Bench itself: it is many times slower and uses far more memory. Bench keeps its settings in `~/.config/bench`.

Then:

1. Add a project from the worktree panel (the folder icon at the top).
2. Open the Linear panel in the right dock and paste an API key from Linear's *Settings → Security & access*.
3. Press **+** on a project, link an issue, and start working.

To work on a project on an SSH host, install Bench's server there once with `script/install-remote-server <host>`.

Useful settings:

```jsonc
{
  // Only list worktrees kept in Bench's own folder.
  "worktree_panel": { "include": ["~/bench"] },
  // Which terminal commands count as agents, and what Bench does about them.
  "agents": {
    "commands": ["claude", "codex", "gemini", "aider"],
    "notify": true,
    "keep_awake": true
  }
}
```

## Developing Bench

Build and debugging guides for [macOS](./docs/src/development/macos.md), [Linux](./docs/src/development/linux.md) and [FreeBSD](./docs/src/development/freebsd.md) are in `docs/src/development`, along with notes on [debugging crashes](./docs/src/development/debugging-crashes.md). The Bench name and icon live in `branding/bench.patch`, which `script/with-bench-branding` applies for the length of a build.

## License

Bench is licensed under GPL-3.0-or-later, with Apache-2.0 components where marked. See [LICENSE-GPL](./LICENSE-GPL) and [LICENSE-APACHE](./LICENSE-APACHE). Much of the code was written by Zed Industries, Inc., and its copyright notices stay in the files.
