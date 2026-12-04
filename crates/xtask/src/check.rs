//! `cargo xtask check`: repository policies, formatting, clippy, and lockfile freshness.

use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};

use crate::codegen_check::verify_codegen_freshness;
use crate::policy::verify_repo_policies;
use crate::util::run_checked;

pub(crate) fn cmd_check(root: &Path) -> Result<(), String> {
    println!("==> Checking repository crate policies (Rules 1/4/5, Rule H1 DAG, toolchain)");
    verify_repo_policies(root)?;

    println!("==> Checking formatting (cargo fmt --all -- --check)");
    run_checked(
        Command::new("cargo")
            .current_dir(root)
            .args(["fmt", "--all", "--", "--check"]),
        "cargo fmt",
    )?;

    println!("==> Running clippy (cargo clippy --workspace --all-targets -- -D warnings)");
    let clippy = run_checked(
        Command::new("cargo").current_dir(root).args([
            "clippy",
            "--workspace",
            "--all-targets",
            "--",
            "-D",
            "warnings",
        ]),
        "cargo clippy",
    );

    // Clippy has resolved the workspace by now, so a stale lock file has been rewritten. This is
    // reported beside a clippy failure, so that one does not hide the other.
    let lockfile = if lockfile_behind_manifests(root) == Some(true) {
        Err(
            "Cargo.lock is behind the manifests: cargo rewrote it, and no Cargo.toml has an \
             uncommitted change. Commit the Cargo.lock that is now in the tree."
                .to_owned(),
        )
    } else {
        Ok(())
    };
    match (clippy, lockfile) {
        (Err(clippy), Err(lockfile)) => return Err(format!("{clippy}\n{lockfile}")),
        (clippy, lockfile) => clippy.and(lockfile)?,
    }

    println!("==> Checking single-source schema codegen freshness (rvrpc-codegen --check)");
    verify_codegen_freshness(root)?;

    println!("==> All checks passed.");
    Ok(())
}

/// Whether `Cargo.lock` has an uncommitted change while no `Cargo.toml` has one (changed, staged or
/// new). With a manifest change pending, a changed lock file is work in progress. `None` when
/// `root` is not the top of a git checkout.
pub(crate) fn lockfile_behind_manifests(root: &Path) -> Option<bool> {
    // Only a repository at `root` itself counts, whatever the directory sits inside and whatever
    // repository the environment names (a git hook sets these).
    let ceiling = fs::canonicalize(root).ok()?.parent()?.to_path_buf();
    let changed = |pathspec: &str| {
        let output = Command::new("git")
            .current_dir(root)
            .env("GIT_CEILING_DIRECTORIES", &ceiling)
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .args(["status", "--porcelain", "--untracked-files=all", "--"])
            .arg(pathspec)
            .stderr(Stdio::null())
            .output()
            .ok()?;
        output.status.success().then_some(!output.stdout.is_empty())
    };
    Some(changed("Cargo.lock")? && !changed(":(glob)**/Cargo.toml")?)
}
