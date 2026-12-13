// build_info.rs — which version of chriscord-server this is, from the git
// commit it was built from (build.rs).
//
// Shown to every member in the server info card, where their app checks
// the commit against the official chriscord-server history it was built
// with (the apps' scripts/server-commits.sh): whether it's part of it, and
// how far behind the latest it is. No one else is asked.
//
// This is what the server *says* it runs. It's what a fork built honestly
// reports (its own commits aren't in the official history, and uncommitted
// changes show as "modified"), but a server set on lying can claim any
// commit — there's no way for an app to look inside the program it's
// talking to.

use serde::Serialize;

/// The official repository. A fork can change this to its own.
pub const REPOSITORY: &str = "https://github.com/chriso13541/chriscord-server";

#[derive(Serialize, Clone)]
pub struct BuildInfo {
    /// Always "chriscord-server" — lets an app tell this program apart
    /// from another server that speaks the same protocol.
    pub name: &'static str,
    /// Cargo.toml's version.
    pub version: &'static str,
    /// The full git commit hash ("" when built outside git).
    pub commit: &'static str,
    /// When that commit was made (RFC 3339, "" when unknown).
    pub commit_date: &'static str,
    /// Built with changes on top of the commit.
    pub modified: bool,
    pub repository: &'static str,
}

pub fn get() -> BuildInfo {
    BuildInfo {
        name: "chriscord-server",
        version: env!("CARGO_PKG_VERSION"),
        commit: env!("CHRISCORD_BUILD_COMMIT"),
        commit_date: env!("CHRISCORD_BUILD_DATE"),
        modified: !env!("CHRISCORD_BUILD_DIRTY").is_empty(),
        repository: REPOSITORY,
    }
}

/// For the log at startup: "0.1.0 (abc1234, 2026-12-10)".
pub fn describe() -> String {
    let b = get();
    if b.commit.is_empty() {
        return format!("{} (built outside git — commit unknown)", b.version);
    }
    let day = b.commit_date.get(..10).unwrap_or("");
    format!("{} ({}{}{})", b.version, &b.commit[..7],
        if day.is_empty() { String::new() } else { format!(", {day}") },
        if b.modified { ", modified" } else { "" })
}
