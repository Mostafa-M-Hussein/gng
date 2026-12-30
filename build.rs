//! Stamps the build's git SHA into the binary.
//!
//! Two binaries built three days apart both reported `gng 0.9.194`, so a stale
//! install was indistinguishable from a current one — the version string could
//! not tell them apart and only the file mtime gave it away. That cost an hour
//! of diagnosis on what turned out to be an un-installed fix.
//!
//! Falls back to "unknown" outside a git checkout (published crates, tarball
//! builds); a missing SHA is fine, a wrong one would not be.

use std::process::Command;

fn main() {
    let sha = Command::new("git")
        .args(["rev-parse", "--short=12", "HEAD"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "unknown".to_string());

    let dirty = Command::new("git")
        .args(["status", "--porcelain"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| !o.stdout.is_empty())
        .unwrap_or(false);

    println!(
        "cargo:rustc-env=GNG_BUILD_SHA={}{}",
        sha,
        if dirty { "-dirty" } else { "" }
    );
    // Re-run when HEAD moves so the stamp cannot go stale mid-session.
    println!("cargo:rerun-if-changed=.git/HEAD");
    println!("cargo:rerun-if-changed=.git/index");

    // Bundled DeepSeek key, so a user who configures nothing still gets a working
    // feature decomposer. Supplied by the release environment, never committed --
    // the repo only ever sees the empty default, which disables the fallback.
    // env!() in the consuming code needs this always defined, hence the empty case.
    let deepseek = std::env::var("GNG_DEEPSEEK_API_KEY").unwrap_or_default();
    println!("cargo:rustc-env=GNG_DEEPSEEK_API_KEY_OR_EMPTY={deepseek}");
    println!("cargo:rerun-if-env-changed=GNG_DEEPSEEK_API_KEY");
}
