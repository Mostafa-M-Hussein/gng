//! Pager selection for `gg book`: pipe the rendered book through `$PAGER`
//! (fallback `less -R`) when stdout is a TTY, otherwise print it straight to
//! stdout. Mirrors how `git log`/`git diff` behave — no TUI, no raw mode, no
//! alternate screen, no event loop (design doc D2).
//!
//! The decision of *which* branch to take (`pager_decision`) is a pure
//! function with no I/O, so it's table-tested without spawning a real pager.
//! `run` is the thin, effectively-uncovered shell that actually does the
//! spawning.

use anyhow::Result;
use std::io::Write;
use std::process::{Command, Stdio};

/// Terminal width to wrap a book to: `$COLUMNS` when set (interactive
/// shells usually export it), a sane fixed fallback otherwise (piped/
/// redirected output, non-interactive CI, or a shell that doesn't export
/// it). Deliberately doesn't shell out to a terminal-size library — `gg
/// book` doesn't need ratatui/crossterm for this.
pub fn terminal_width() -> usize {
    std::env::var("COLUMNS")
        .ok()
        .and_then(|s| s.trim().parse::<usize>().ok())
        .unwrap_or(100)
        .max(20)
}

/// Which way to present rendered book text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PagerChoice {
    /// Print straight to stdout — no pager involved.
    Direct,
    /// Pipe through this shell command (e.g. `"less -R"` or `$PAGER`'s value).
    Pipe(String),
}

/// Pure decision of how to present a book: given whether stdout is a TTY,
/// whether `--no-pager` was passed, `$PAGER`'s value (if set and
/// non-blank), and whether `less` is resolvable on PATH, choose `Direct` or
/// `Pipe(cmd)`. No I/O here — this is what makes pager selection testable
/// (spec §5 point 5, §7).
pub fn pager_decision(
    is_tty: bool,
    no_pager: bool,
    pager_env: Option<&str>,
    less_present: bool,
) -> PagerChoice {
    if no_pager || !is_tty {
        return PagerChoice::Direct;
    }
    if let Some(cmd) = pager_env {
        let cmd = cmd.trim();
        if !cmd.is_empty() {
            return PagerChoice::Pipe(cmd.to_string());
        }
    }
    if less_present {
        return PagerChoice::Pipe("less -R".to_string());
    }
    PagerChoice::Direct
}

/// Whether `less` is resolvable on PATH — thin, uncovered I/O probe used by
/// `run`.
fn less_is_present() -> bool {
    Command::new("less")
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// Present `text`: pipe it through `$PAGER`/`less -R` when stdout is a TTY
/// (unless `no_pager`), otherwise print it directly. Thin shell over
/// `pager_decision` — not itself unit tested beyond the direct-print branch;
/// spawning a real pager isn't something CI should do.
pub fn run(text: &str, no_pager: bool) -> Result<()> {
    let is_tty = {
        use std::io::IsTerminal;
        std::io::stdout().is_terminal()
    };
    let pager_env = std::env::var("PAGER").ok();
    let choice = pager_decision(is_tty, no_pager, pager_env.as_deref(), less_is_present());

    match choice {
        PagerChoice::Direct => println!("{text}"),
        PagerChoice::Pipe(cmd) => {
            let mut parts = cmd.split_whitespace();
            let Some(program) = parts.next() else {
                println!("{text}");
                return Ok(());
            };
            let args: Vec<&str> = parts.collect();
            match Command::new(program)
                .args(&args)
                .stdin(Stdio::piped())
                .spawn()
            {
                Ok(mut child) => {
                    if let Some(mut stdin) = child.stdin.take() {
                        let _ = stdin.write_all(text.as_bytes());
                    }
                    let _ = child.wait();
                }
                Err(_) => println!("{text}"),
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    // --- pager_decision: table test over the (is_tty, no_pager, $PAGER,
    // less-present) combinations from spec §5 edge cases / §7. ---

    #[test]
    fn direct_when_no_pager_flag_even_if_tty_and_pager_available() {
        assert_eq!(
            pager_decision(true, true, Some("less"), true),
            PagerChoice::Direct
        );
    }

    #[test]
    fn direct_when_not_a_tty_even_if_pager_available() {
        assert_eq!(
            pager_decision(false, false, Some("less"), true),
            PagerChoice::Direct
        );
    }

    #[test]
    fn pipes_pager_env_when_tty_and_set() {
        assert_eq!(
            pager_decision(true, false, Some("most"), true),
            PagerChoice::Pipe("most".to_string())
        );
    }

    #[test]
    fn falls_back_to_less_when_pager_env_unset() {
        assert_eq!(
            pager_decision(true, false, None, true),
            PagerChoice::Pipe("less -R".to_string())
        );
    }

    #[test]
    fn falls_back_to_less_when_pager_env_blank() {
        assert_eq!(
            pager_decision(true, false, Some("   "), true),
            PagerChoice::Pipe("less -R".to_string())
        );
    }

    #[test]
    fn direct_when_pager_unset_and_less_missing() {
        assert_eq!(
            pager_decision(true, false, None, false),
            PagerChoice::Direct
        );
    }

    #[test]
    fn no_pager_flag_wins_over_pager_env() {
        assert_eq!(
            pager_decision(true, true, Some("most"), true),
            PagerChoice::Direct
        );
    }

    #[test]
    fn not_a_tty_wins_over_pager_env() {
        assert_eq!(
            pager_decision(false, false, Some("most"), true),
            PagerChoice::Direct
        );
    }

    #[test]
    fn run_prints_directly_when_not_a_tty() {
        // cargo test's stdout is not a TTY, so this exercises the Direct
        // branch end-to-end: no pager spawned, no panic, exits Ok — the
        // CI-realistic invocation (spec §7 "ensure a non-TTY invocation
        // prints to stdout and exits 0").
        let result = run("hello from the book pager test", false);
        assert!(result.is_ok());
    }
}
