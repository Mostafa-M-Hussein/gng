---
name: squad
description: Split independent work across parallel agents. Use when the user says "do these all in parallel", "split this up", "run these N tasks at once", or lists several genuinely independent tasks.
argument-hint: <feature or task list>
allowed-tools: []
---

# Parallel Agents (Squad)

For genuinely independent work that splits cleanly by domain/file. For ordered/dependent work, use
a single agent instead.

- At an interactive terminal: `gng squad new "<feature>"` launches one agent per subtask, each in
  its own worktree; `gng squad ls` shows the roster; `gng squad merge` merges after the
  semantic-conflict gate.
- Headless (no TTY — e.g. you are an AI agent): do NOT run `gng squad`; it needs a zellij/tmux TTY
  and fails with ENOTTY. Instead launch one background agent per independent subtask.
