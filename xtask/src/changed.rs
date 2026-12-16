use std::collections::HashSet;
use std::path::Path;
use std::process::Command;

use anyhow::Result;

use crate::checks::{Check, Tier};
use crate::cmd::capture;

/// Collects changed paths relative to `base_ref` (committed branch diff + working tree + untracked).
pub fn collect_changed_files(
    repo_root: &Path,
    base_ref: Option<&str>,
) -> Result<(String, Vec<String>)> {
    let resolved_base = resolve_base_ref(repo_root, base_ref)?;
    let mut files = HashSet::new();

    if resolved_base != "HEAD" {
        let range = format!("{resolved_base}...HEAD");
        let committed = capture(Command::new("git").current_dir(repo_root).args([
            "diff",
            "--name-only",
            "--no-renames",
            &range,
        ]))?;
        files.extend(
            committed
                .lines()
                .filter(|l| !l.is_empty())
                .map(str::to_string),
        );
    }

    // --no-renames: a moved file counts in its old directory as well as its new one.
    let working = capture(Command::new("git").current_dir(repo_root).args([
        "diff",
        "--name-only",
        "--no-renames",
        "HEAD",
    ]))?;
    files.extend(
        working
            .lines()
            .filter(|l| !l.is_empty())
            .map(str::to_string),
    );

    let untracked = capture(Command::new("git").current_dir(repo_root).args([
        "ls-files",
        "--others",
        "--exclude-standard",
    ]))?;
    files.extend(
        untracked
            .lines()
            .filter(|l| !l.is_empty())
            .map(str::to_string),
    );

    let mut sorted: Vec<String> = files.into_iter().collect();
    sorted.sort();
    Ok((resolved_base, sorted))
}

fn resolve_base_ref(repo_root: &Path, explicit: Option<&str>) -> Result<String> {
    if let Some(r) = explicit.map(str::trim).filter(|s| !s.is_empty()) {
        return Ok(r.to_string());
    }
    for candidate in ["origin/master", "master"] {
        let ok = Command::new("git")
            .current_dir(repo_root)
            .args(["rev-parse", "--verify", "--quiet", candidate])
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
        if ok {
            return Ok(candidate.to_string());
        }
    }
    Ok("HEAD".to_string())
}

/// Maps changed repo-relative paths to the minimal check list required within `tier`.
pub fn select_checks(tier: Tier, changed_files: &[String]) -> Vec<Check> {
    if changed_files.is_empty() {
        return Vec::new();
    }

    let mut needed = HashSet::new();
    let mut run_all = false;

    for path in changed_files {
        let p = path.trim_start_matches("./");
        if is_global_trigger(p) {
            run_all = true;
            break;
        }
        route_path(p, &mut needed, &mut run_all);
        if run_all {
            break;
        }
    }

    if run_all {
        return Check::for_tier(tier).to_vec();
    }

    Check::for_tier(tier)
        .iter()
        .copied()
        .filter(|check| needed.contains(check))
        .collect()
}

fn is_global_trigger(path: &str) -> bool {
    matches!(
        path,
        "Cargo.toml"
            | "Cargo.lock"
            | "rust-toolchain.toml"
            | "clippy.toml"
            | "Makefile"
            | "build.rs"
    ) || path.starts_with(".cargo/")
        || path.starts_with(".config/")
        || path.starts_with(".github/")
        || path.starts_with("xtask/")
        || path.starts_with("versions/")
}

fn route_path(path: &str, needed: &mut HashSet<Check>, run_all: &mut bool) {
    let mut matched = false;

    if path.ends_with(".sh") || path == ".shellcheckrc" {
        needed.insert(Check::Shell);
        matched = true;
    }

    if path.ends_with(".md") || path == "CLAUDE.md" || path.starts_with(".claude/") {
        needed.insert(Check::Conventions);
        matched = true;
    }

    if path.starts_with("qarax/") || path.starts_with("qarax-api/") {
        needed.extend([
            Check::Fmt,
            Check::Clippy,
            Check::Openapi,
            Check::Unit,
            Check::Webui,
            Check::DbTests,
            Check::Sqlx,
            Check::E2e,
            Check::Hygiene,
        ]);
        if path.starts_with("qarax/src/") {
            needed.insert(Check::Conventions);
        }
        matched = true;
    } else if path.starts_with("guest-protocol/") || path.starts_with("common/") {
        // qarax depends on both, so its DB and API tests build against them.
        needed.extend([
            Check::Fmt,
            Check::Clippy,
            Check::Unit,
            Check::DbTests,
            Check::E2e,
            Check::Hygiene,
        ]);
        matched = true;
    } else if path.starts_with("qarax-node/")
        || path.starts_with("qarax-init/")
        || path.starts_with("cli/")
    {
        needed.extend([
            Check::Fmt,
            Check::Clippy,
            Check::Unit,
            Check::E2e,
            Check::Hygiene,
        ]);
        if path == "qarax-node/Cargo.toml" {
            needed.insert(Check::Conventions);
        }
        matched = true;
    } else if path.starts_with("proto/") {
        needed.extend([
            Check::Fmt,
            Check::Clippy,
            Check::Unit,
            Check::DbTests,
            Check::Sqlx,
            Check::E2e,
            Check::Hygiene,
        ]);
        matched = true;
    } else if path.starts_with("migrations/") || path.starts_with(".sqlx/") {
        needed.extend([
            Check::Clippy,
            Check::Unit,
            Check::DbTests,
            Check::Sqlx,
            Check::E2e,
            Check::Hygiene,
        ]);
        matched = true;
    } else if path.starts_with("configuration/") {
        needed.extend([Check::Unit, Check::DbTests, Check::E2e, Check::Hygiene]);
        matched = true;
    } else if path == "openapi.yaml" {
        needed.extend([Check::Openapi, Check::Webui, Check::E2e, Check::Hygiene]);
        matched = true;
    } else if path.starts_with("webui/") {
        needed.extend([Check::Webui, Check::E2e, Check::Hygiene]);
        matched = true;
    } else if path.starts_with("e2e/") {
        needed.extend([Check::E2eLint, Check::E2e, Check::Hygiene]);
        if path.ends_with(".py") || path.ends_with(".sh") {
            needed.insert(Check::Conventions);
        }
        matched = true;
    } else if path.starts_with("scripts/") || path.starts_with("hack/") {
        needed.insert(Check::Conventions);
        if path == "scripts/gen-node-tls.sh" {
            needed.extend([Check::Unit, Check::DbTests, Check::E2e, Check::Hygiene]);
        }
        matched = true;
    } else if path.starts_with("deployments/") {
        needed.extend([Check::E2e, Check::Hygiene]);
        matched = true;
    } else if path.starts_with("docs/")
        || matches!(path, "renovate.json" | ".gitignore" | ".dockerignore")
    {
        matched = true;
    }

    if !matched {
        *run_all = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paths(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn empty_diff_selects_nothing() {
        assert!(select_checks(Tier::Fast, &[]).is_empty());
        assert!(select_checks(Tier::Integration, &[]).is_empty());
    }

    #[test]
    fn webui_only_change_runs_only_webui_in_fast_and_nothing_in_integration() {
        let changed = paths(&["webui/src/routes/+page.svelte"]);
        assert_eq!(select_checks(Tier::Fast, &changed), vec![Check::Webui]);
        assert!(select_checks(Tier::Integration, &changed).is_empty());
    }

    #[test]
    fn docs_only_change_runs_only_conventions() {
        let changed = paths(&["AGENTS.md", "docs/DEVELOPMENT.md"]);
        assert_eq!(
            select_checks(Tier::Fast, &changed),
            vec![Check::Conventions]
        );
        assert!(select_checks(Tier::Integration, &changed).is_empty());
    }

    #[test]
    fn qarax_node_change_skips_openapi_webui_and_integration() {
        let changed = paths(&["qarax-node/src/firecracker/mod.rs"]);
        assert_eq!(
            select_checks(Tier::Fast, &changed),
            vec![Check::Fmt, Check::Clippy, Check::Unit]
        );
        assert!(select_checks(Tier::Integration, &changed).is_empty());
    }

    #[test]
    fn crates_qarax_depends_on_run_its_db_tests() {
        for path in ["guest-protocol/src/lib.rs", "common/src/telemtry.rs"] {
            assert_eq!(
                select_checks(Tier::Integration, &paths(&[path])),
                vec![Check::DbTests],
                "{path}"
            );
        }
    }

    #[test]
    fn qarax_api_change_triggers_openapi_webui_and_integration() {
        let changed = paths(&["qarax/src/handlers/vm/handler.rs"]);
        assert_eq!(
            select_checks(Tier::Fast, &changed),
            vec![
                Check::Conventions,
                Check::Fmt,
                Check::Clippy,
                Check::Openapi,
                Check::Unit,
                Check::Webui,
            ]
        );
        assert_eq!(
            select_checks(Tier::Integration, &changed),
            vec![Check::DbTests, Check::Sqlx]
        );
    }

    #[test]
    fn workspace_config_triggers_full_tier() {
        let changed = paths(&["Cargo.lock"]);
        assert_eq!(
            select_checks(Tier::Fast, &changed),
            Check::for_tier(Tier::Fast)
        );
    }

    #[test]
    fn e2e_script_runs_conventions_e2e_lint_and_shell() {
        let changed = paths(&["e2e/run_e2e_tests.sh"]);
        assert_eq!(
            select_checks(Tier::Fast, &changed),
            vec![Check::Conventions, Check::E2eLint, Check::Shell]
        );
    }
}
