//! Self-updater: checks `origin/main`, pulls, rebuilds release binary, and atomically installs `~/.local/bin/sky-crash`.

use crate::config::expand_tilde;
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use tokio::process::Command;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpdateStatus {
    pub repo_dir: String,
    pub current_sha: String,
    pub remote_sha: String,
    pub update_available: bool,
    pub commits_behind: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpdateResult {
    pub updated: bool,
    pub previous_sha: String,
    pub new_sha: String,
    pub installed_bin: String,
    pub message: String,
}

/// Locate the Sky Crash git repository directory.
pub fn find_repo_dir() -> Result<PathBuf> {
    if let Ok(env_dir) = std::env::var("SKY_CRASH_REPO") {
        let p = expand_tilde(&env_dir);
        if p.join(".git").exists() {
            return Ok(p);
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        if cwd.join(".git").exists() && cwd.join("Cargo.toml").exists() {
            return Ok(cwd);
        }
    }
    let default_dir = expand_tilde("~/.local/share/sky-crash");
    if default_dir.join(".git").exists() {
        return Ok(default_dir);
    }
    bail!(
        "Could not locate Sky Crash git repo. Set SKY_CRASH_REPO or install via install.sh into ~/.local/share/sky-crash"
    )
}

async fn run_git(repo: &Path, args: &[&str]) -> Result<String> {
    let out = Command::new("git")
        .current_dir(repo)
        .args(args)
        .output()
        .await
        .with_context(|| format!("Failed executing git {:?}", args))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        bail!("git {:?} failed: {}", args, err.trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

pub async fn check_for_updates() -> Result<UpdateStatus> {
    let repo = find_repo_dir()?;
    let _ = run_git(&repo, &["fetch", "--quiet", "origin", "main"]).await;
    let current_sha = run_git(&repo, &["rev-parse", "--short", "HEAD"]).await?;
    let remote_sha = run_git(&repo, &["rev-parse", "--short", "origin/main"])
        .await
        .unwrap_or_else(|_| current_sha.clone());
    let behind_str = run_git(&repo, &["rev-list", "--count", "HEAD..origin/main"])
        .await
        .unwrap_or_else(|_| "0".to_string());
    let commits_behind = behind_str.parse::<u32>().unwrap_or(0);
    Ok(UpdateStatus {
        repo_dir: repo.to_string_lossy().to_string(),
        update_available: commits_behind > 0,
        current_sha,
        remote_sha,
        commits_behind,
    })
}

pub async fn perform_self_update() -> Result<UpdateResult> {
    let repo = find_repo_dir()?;
    let previous_sha = run_git(&repo, &["rev-parse", "--short", "HEAD"]).await?;

    run_git(&repo, &["fetch", "origin", "main"]).await?;
    let behind = run_git(&repo, &["rev-list", "--count", "HEAD..origin/main"])
        .await
        .unwrap_or_else(|_| "0".to_string())
        .parse::<u32>()
        .unwrap_or(0);

    let bin_dir = expand_tilde("~/.local/bin");
    let target_bin = bin_dir.join("sky-crash");

    if behind == 0 && target_bin.exists() {
        return Ok(UpdateResult {
            updated: false,
            previous_sha: previous_sha.clone(),
            new_sha: previous_sha,
            installed_bin: target_bin.to_string_lossy().to_string(),
            message: "Already up to date.".to_string(),
        });
    }

    run_git(&repo, &["pull", "--ff-only", "origin", "main"]).await?;
    let new_sha = run_git(&repo, &["rev-parse", "--short", "HEAD"]).await?;

    let build_out = Command::new("cargo")
        .current_dir(&repo)
        .args(["build", "--release"])
        .output()
        .await
        .context("Failed executing cargo build --release")?;
    if !build_out.status.success() {
        let err = String::from_utf8_lossy(&build_out.stderr);
        bail!("cargo build --release failed:\n{err}");
    }

    let built_bin = repo.join("target/release/sky-crash");
    if !built_bin.exists() {
        bail!("Expected built binary at {}", built_bin.display());
    }

    // Atomic replace avoids ETXTBSY when updating the currently running executable
    tokio::fs::create_dir_all(&bin_dir).await?;
    let staging = bin_dir.join("sky-crash.new");
    tokio::fs::copy(&built_bin, &staging).await?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        tokio::fs::set_permissions(&staging, std::fs::Permissions::from_mode(0o755)).await?;
    }
    tokio::fs::rename(&staging, &target_bin).await?;

    Ok(UpdateResult {
        updated: true,
        previous_sha,
        new_sha: new_sha.clone(),
        installed_bin: target_bin.to_string_lossy().to_string(),
        message: format!("Updated to {new_sha} and installed {}. Restart Sky Crash to use the new binary.", target_bin.display()),
    })
}
