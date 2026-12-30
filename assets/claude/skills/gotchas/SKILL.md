---
name: gotchas
description: Ganglia tool behaviours that silently mislead — code_grep regex limits, code_exec timeouts and blocked commands, which cargo test target actually runs, and the post-release git reconcile. Use before running tests, searching code, or cutting a release in a Ganglia project.
allowed-tools: [mcp__ganglia__code_grep, mcp__ganglia__code_exec, Bash]
---

# Ganglia gotchas

Things that fail quietly rather than loudly. Each has cost real debugging time.

## `code_grep` does not do regex alternation

`code_grep(pattern="fn recall|fn save")` returns **no matches** even when both
exist. Search one term at a time. A "no matches" result for something you know
is there means the pattern is wrong, not the index — do not go hunting for index
corruption on that evidence.

## `code_exec` cannot run long jobs

It is capped by the MCP tool idle timeout. A full `cargo test` run (100s+) gets
backgrounded and then aborted at the limit, reporting failure for a command that
actually succeeded. **Use the Bash tool for test suites, release builds, and
anything over ~90s.** `code_exec` is for quick one-offs.

## `code_exec` silently refuses some commands

A safety filter matches on the command text — including inside a comment or a
string you are writing to a file, where it is not a command at all. Two observed
cases: a doc comment mentioning powering a system down, and a recursive-force
delete of a scratch directory under the temp dir, rejected as though it targeted
the filesystem root. Reword the prose, or allocate a fresh directory with
`mktemp -d` rather than deleting one.

## `cargo test --lib` can look falsely green

Tests in a binary crate (anything under a `[[bin]]` target) are invisible to
`--lib`, which then reports `ok. 0 passed` — indistinguishable from success. Run
the whole suite, or `cargo test --bin <name>`, and check the test count moved.

## Verify a test actually fails without the fix

A test that passes first time may be passing for the wrong reason. Break the fix
deliberately, confirm the test goes red, restore. This has caught vacuous tests
and one wrong root-cause diagnosis that would otherwise have shipped.

## Never assert on process state right after signalling

Signals are asynchronous. `kill(pid, 0)` also succeeds on an unreaped zombie, so
a killed process reads as alive. Wait for the state you are asserting about —
poll `/proc/<pid>/stat` for `T` (stopped) or for the entry to disappear — rather
than checking immediately.

## After a release, CI pushes binaries back

The release workflow commits updated `releases/latest` artifacts. Locally they
surface as staged changes that look like your own uncommitted work. Verify each
against upstream before clearing:

```
git rev-parse :<file>                  # staged blob
git rev-parse origin/master:<file>     # upstream blob
```

Identical hashes mean it is the same commit arriving from CI. Then `git reset`,
restore `releases/latest/`, and `git merge --ff-only origin/master`.

## Diagnosing an unresponsive daemon

`connect()` succeeding proves nothing — the kernel completes the handshake from
the listen backlog even when nothing is accepting. Send a raw
`{"jsonrpc":"2.0","id":1,"method":"ping"}` over the unix socket and time the
reply. Then read `~/.gng/run/<hash>.health.json`: a fresh `last_heartbeat_at`
with a stale `last_runtime_tick_at` means the process is alive but its async
runtime has stopped turning.
