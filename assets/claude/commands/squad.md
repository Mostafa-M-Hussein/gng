---
description: Drive gng squad — parallel AI agents, one per subtask in its own worktree
---
Manage a squad for: **$ARGUMENTS**

`gng squad` runs a team of agents, one per subtask, each in its own git worktree.

- Launch: `gng squad new "$ARGUMENTS"` — decompose the feature, start one agent per subtask.
- Roster: `gng squad ls` — per-agent status, branch, dirty/changes.
- Merge: `gng squad merge` — after the semantic-conflict gate, merge clean agents into base.

IMPORTANT — headless gotcha: `gng squad new/attach/grid/tui` need a real TTY (they launch a
zellij/tmux multiplexer) and fail with ENOTTY in a non-interactive session. If you are running
headless (e.g. you are an AI agent with no TTY), do NOT run `gng squad new` — launch background
agents (the platform's Agent/Task tool), one per independent subtask, instead. Reserve `gng squad`
for a human at an interactive terminal.
