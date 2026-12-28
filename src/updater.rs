//! Self-updater: downloads prebuilt `SkyCrash-x86_64.AppImage` / binary from GitHub Releases `latest`
//! (zero local compiling!), falling back to `git pull && cargo build --release` only if needed.

use crate::config::expand_tilde;
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use tokio::process::Command;

const RELEASE_BASE: &str =
    "https://github.com/23wert234-cell/sky-crash/releases/download/latest";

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

fn sha_marker_path() -> PathBuf {
    expand_tilde("~/.local/share/sky-crash/installed_sha.txt")
}

async fn fetch_remote_release_sha() -> Option<String> {
    let url = format!("{RELEASE_BASE}/RELEASE_SHA.txt");
    let out = Command::new("curl")
        .args(["-fsSL", "--max-time", "8", &url])
        .output()
        .await
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let sha = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if sha.len() >= 7 {
        Some(sha[..7.min(sha.len())].to_string())
    } else {
        None
    }
}

fn read_installed_sha() -> String {
    std::fs::read_to_string(sha_marker_path())
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|_| "unknown".to_string())
}

pub async fn check_for_updates() -> Result<UpdateStatus> {
    let current_sha = read_installed_sha();
    if let Some(remote_sha) = fetch_remote_release_sha().await {
        let update_available = current_sha != remote_sha;
        return Ok(UpdateStatus {
            repo_dir: "github-release:latest".to_string(),
            current_sha,
            remote_sha,
            update_available,
            commits_behind: if update_available { 1 } else { 0 },
        });
    }

    // Fallback to local git repo check
    let repo = find_repo_dir()?;
    let _ = run_git(&repo, &["fetch", "--quiet", "origin", "main"]).await;
    let cur = run_git(&repo, &["rev-parse", "--short", "HEAD"]).await?;
    let rem = run_git(&repo, &["rev-parse", "--short", "origin/main"])
        .await
        .unwrap_or_else(|_| cur.clone());
    let behind = run_git(&repo, &["rev-list", "--count", "HEAD..origin/main"])
        .await
        .unwrap_or_else(|_| "0".to_string())
        .parse::<u32>()
        .unwrap_or(0);
    Ok(UpdateStatus {
        repo_dir: repo.to_string_lossy().to_string(),
        current_sha: cur,
        remote_sha: rem,
        update_available: behind > 0,
        commits_behind: behind,
    })
}

/// Download prebuilt `SkyCrash-x86_64.AppImage` from GitHub Releases `latest` (fast, zero compile!).
/// Falls back to local `git pull && cargo build --release` if prebuilt release isn't reachable.
pub async fn perform_self_update() -> Result<UpdateResult> {
    let previous_sha = read_installed_sha();
    let bin_dir = expand_tilde("~/.local/bin");
    tokio::fs::create_dir_all(&bin_dir).await?;

    // If running inside an AppImage ($APPIMAGE set), update that exact AppImage file;
    // otherwise update ~/.local/bin/sky-crash with the prebuilt AppImage!
    let target_path = std::env::var("APPIMAGE")
        .ok()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| bin_dir.join("sky-crash"));

    if let Some(remote_sha) = fetch_remote_release_sha().await {
        if remote_sha == previous_sha && target_path.exists() {
            return Ok(UpdateResult {
                updated: false,
                previous_sha: previous_sha.clone(),
                new_sha: remote_sha,
                installed_bin: target_path.to_string_lossy().to_string(),
                message: "Already on the latest prebuilt AppImage.".to_string(),
            });
        }

        let is_appimage = std::env::var("APPIMAGE")
            .map(|s| !s.is_empty())
            .unwrap_or(false);
        let staging = target_path.with_extension("new");
        let asset_name = if is_appimage {
            "SkyCrash-x86_64.AppImage"
        } else {
            "sky-crash-x86_64-linux"
        };
        let asset_url = format!("{RELEASE_BASE}/{asset_name}");
        let dl = Command::new("curl")
            .args([
                "-fsSL",
                "--max-time",
                "120",
                "-o",
                &staging.to_string_lossy(),
                &asset_url,
            ])
            .output()
            .await
            .context("Failed running curl to download prebuilt release")?;

        if dl.status.success() && staging.exists() {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                tokio::fs::set_permissions(&staging, std::fs::Permissions::from_mode(0o755))
                    .await?;
            }
            tokio::fs::rename(&staging, &target_path).await?;
            let marker = sha_marker_path();
            if let Some(parent) = marker.parent() {
                let _ = tokio::fs::create_dir_all(parent).await;
            }
            let _ = tokio::fs::write(&marker, format!("{remote_sha}\n")).await;

            return Ok(UpdateResult {
                updated: true,
                previous_sha,
                new_sha: remote_sha.clone(),
                installed_bin: target_path.to_string_lossy().to_string(),
                message: format!(
                    "Downloaded prebuilt AppImage ({remote_sha}) -> {}. Reopen Sky Crash to run the new version!",
                    target_path.display()
                ),
            });
        }
        let _ = tokio::fs::remove_file(&staging).await;
    }

    // Fallback: source rebuild if GitHub Release asset isn't available yet
    perform_source_update(&previous_sha, &bin_dir).await
}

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
        "No prebuilt GitHub Release found and no local repo at ~/.local/share/sky-crash. Run install.sh first."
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

async fn perform_source_update(previous_sha: &str, bin_dir: &Path) -> Result<UpdateResult> {
    let repo = find_repo_dir()?;
    run_git(&repo, &["fetch", "origin", "main"]).await?;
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
    let target_bin = bin_dir.join("sky-crash");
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
        previous_sha: previous_sha.to_string(),
        new_sha: new_sha.clone(),
        installed_bin: target_bin.to_string_lossy().to_string(),
        message: format!("Rebuilt from source ({new_sha}) -> {}", target_bin.display()),
    })
}
