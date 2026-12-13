// build.rs — bakes the git commit this server is built from into the
// program, so /api/info can say which version it is (build_info.rs) and
// members' apps can check it against the official repository.
//
// Built outside a git checkout (a source tarball, say), set
// CHRISCORD_BUILD_COMMIT (and optionally CHRISCORD_BUILD_DATE, RFC 3339)
// instead; with neither, the server reports no commit and apps show its
// version as unknown.

use std::process::Command;

fn git(args: &[&str]) -> Option<String> {
    let out = Command::new("git").args(args).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8(out.stdout).ok()?.trim().to_string();
    (!s.is_empty()).then_some(s)
}

fn main() {
    println!("cargo:rerun-if-env-changed=CHRISCORD_BUILD_COMMIT");
    println!("cargo:rerun-if-env-changed=CHRISCORD_BUILD_DATE");
    // A new commit, a checkout or staged changes: build again so the
    // version never goes stale.
    for p in [".git/HEAD", ".git/index", ".git/refs/heads", ".git/packed-refs"] {
        if std::path::Path::new(p).exists() {
            println!("cargo:rerun-if-changed={p}");
        }
    }

    let env = |k: &str| std::env::var(k).ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty());
    let commit = env("CHRISCORD_BUILD_COMMIT").or_else(|| git(&["rev-parse", "HEAD"])).unwrap_or_default();
    // Only a full hex hash counts: anything else is reported as unknown.
    let commit = if commit.len() == 40 && commit.chars().all(|c| c.is_ascii_hexdigit()) {
        commit.to_lowercase()
    } else {
        String::new()
    };
    let date = env("CHRISCORD_BUILD_DATE")
        .or_else(|| if commit.is_empty() { None } else { git(&["show", "-s", "--format=%cI", &commit]) })
        .unwrap_or_default();
    // Changes on top of the commit (tracked files only — build output and
    // the data directory don't count). The program isn't exactly that
    // commit, so apps say "modified".
    let dirty = env("CHRISCORD_BUILD_COMMIT").is_none()
        && git(&["status", "--porcelain", "--untracked-files=no"]).is_some();

    println!("cargo:rustc-env=CHRISCORD_BUILD_COMMIT={commit}");
    println!("cargo:rustc-env=CHRISCORD_BUILD_DATE={date}");
    println!("cargo:rustc-env=CHRISCORD_BUILD_DIRTY={}", if dirty { "1" } else { "" });
}
