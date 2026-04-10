
use std::path::{Path, PathBuf};

use anyhow::Result;
use futures::channel::oneshot;
use gpui::{App, BackgroundExecutor, Entity, Task};
use project::git_store;

/// Identifies the VCS backing a workspace provider.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VcsKind {
    Git,
    Jj,
}

/// Opaque archived state for a workspace.
/// Git stores staged + unstaged + original commit SHAs.
/// Jj stores a single change ID (jj already tracks working-copy changes).
#[derive(Clone, Debug)]
pub enum ArchiveCheckpoint {
    Git {
        staged_commit_hash: String,
        unstaged_commit_hash: String,
        original_commit_hash: String,
    },
    Jj {
        change_id: String,
    },
}

/// Information about an existing linked workspace.
#[derive(Clone, Debug)]
pub struct LinkedWorkspace {
    pub path: PathBuf,
    pub display_name: String,
    /// Branch (git) or bookmark (jj) name, if any.
    pub ref_name: Option<String>,
}

/// Abstraction over VCS-specific workspace operations for the agent parallel
/// worktree system. Git delegates to the existing `Repository` entity;
/// jj shells out to the `jj` CLI.
#[derive(Clone)]
pub enum WorkspaceProvider {
    Git {
        repo: Entity<git_store::Repository>,
    },
    Jj {
        repo_root: PathBuf,
        executor: BackgroundExecutor,
    },
}

impl WorkspaceProvider {
    pub fn kind(&self) -> VcsKind {
        match self {
            Self::Git { .. } => VcsKind::Git,
            Self::Jj { .. } => VcsKind::Jj,
        }
    }

    pub fn supports_branch_picker(&self) -> bool {
        matches!(self, Self::Git { .. })
    }

    pub fn main_repo_path(&self, cx: &App) -> PathBuf {
        match self {
            Self::Git { repo } => repo
                .read(cx)
                .snapshot()
                .work_directory_abs_path
                .to_path_buf(),
            Self::Jj { repo_root, .. } => repo_root.clone(),
        }
    }

    pub fn path_for_new_workspace(
        &self,
        name: &str,
        directory_setting: &str,
        cx: &App,
    ) -> Result<PathBuf> {
        match self {
            Self::Git { repo } => repo
                .read(cx)
                .path_for_new_linked_worktree(name, directory_setting),
            Self::Jj { repo_root, .. } => {
                let project_name = repo_root
                    .file_name()
                    .ok_or_else(|| anyhow::anyhow!("repo must have a directory name"))?;
                let directory = git_store::worktrees_directory_for_repo(
                    repo_root,
                    directory_setting,
                )?;
                Ok(directory.join(name).join(project_name))
            }
        }
    }

    pub fn create_workspace(
        &self,
        path: PathBuf,
        target: Option<git::repository::CreateWorktreeTarget>,
        cx: &mut App,
    ) -> oneshot::Receiver<Result<()>> {
        match self {
            Self::Git { repo } => {
                let target = target.expect("git workspace creation requires a CreateWorktreeTarget");
                repo.update(cx, |repo, _cx| repo.create_worktree(target, path))
            }
            Self::Jj {
                repo_root,
                executor,
            } => {
                let (sender, receiver) = oneshot::channel();
                let repo_root = repo_root.clone();
                executor
                    .spawn(async move {
                        let result = jj_create_workspace(&repo_root, &path).await;
                        sender.send(result).ok();
                    })
                    .detach();
                receiver
            }
        }
    }

    pub fn remove_workspace(
        &self,
        path: PathBuf,
        force: bool,
        cx: &mut App,
    ) -> oneshot::Receiver<Result<()>> {
        match self {
            Self::Git { repo } => {
                repo.update(cx, |repo, _cx| repo.remove_worktree(path, force))
            }
            Self::Jj {
                repo_root,
                executor,
            } => {
                let (sender, receiver) = oneshot::channel();
                let repo_root = repo_root.clone();
                executor
                    .spawn(async move {
                        let result = jj_remove_workspace(&repo_root, &path).await;
                        sender.send(result).ok();
                    })
                    .detach();
                receiver
            }
        }
    }

    pub fn create_archive_checkpoint(
        &self,
        workspace_path: &Path,
        cx: &mut App,
    ) -> oneshot::Receiver<Result<ArchiveCheckpoint>> {
        match self {
            Self::Git { repo } => {
                let head_rx = repo.update(cx, |repo, _cx| repo.head_sha());
                let checkpoint_rx =
                    repo.update(cx, |repo, _cx| repo.create_archive_checkpoint());
                let (sender, receiver) = oneshot::channel();
                cx.background_executor()
                    .spawn(async move {
                        let head_sha = head_rx
                            .await
                            .map_err(|_| anyhow::anyhow!("head_sha canceled"))?
                            .map_err(|e| anyhow::anyhow!("head_sha failed: {e}"))?
                            .ok_or_else(|| anyhow::anyhow!("HEAD SHA is None"))?;
                        let (staged, unstaged) = checkpoint_rx
                            .await
                            .map_err(|_| anyhow::anyhow!("checkpoint canceled"))??;
                        sender
                            .send(Ok(ArchiveCheckpoint::Git {
                                staged_commit_hash: staged,
                                unstaged_commit_hash: unstaged,
                                original_commit_hash: head_sha,
                            }))
                            .ok();
                        anyhow::Ok(())
                    })
                    .detach();
                receiver
            }
            Self::Jj {
                executor,
                ..
            } => {
                let (sender, receiver) = oneshot::channel();
                let workspace_path = workspace_path.to_path_buf();
                executor
                    .spawn(async move {
                        let result = jj_create_archive_checkpoint(&workspace_path).await;
                        sender.send(result).ok();
                    })
                    .detach();
                receiver
            }
        }
    }

    pub fn restore_archive_checkpoint(
        &self,
        checkpoint: &ArchiveCheckpoint,
        workspace_path: &Path,
        cx: &mut App,
    ) -> oneshot::Receiver<Result<()>> {
        match (self, checkpoint) {
            (Self::Git { repo }, ArchiveCheckpoint::Git { staged_commit_hash, unstaged_commit_hash, .. }) => {
                repo.update(cx, |repo, _cx| {
                    repo.restore_archive_checkpoint(
                        staged_commit_hash.clone(),
                        unstaged_commit_hash.clone(),
                    )
                })
            }
            (Self::Jj { executor, .. }, ArchiveCheckpoint::Jj { change_id }) => {
                let (sender, receiver) = oneshot::channel();
                let workspace_path = workspace_path.to_path_buf();
                let change_id = change_id.clone();
                executor
                    .spawn(async move {
                        let result = jj_restore_archive_checkpoint(&workspace_path, &change_id).await;
                        sender.send(result).ok();
                    })
                    .detach();
                receiver
            }
            _ => {
                let (sender, receiver) = oneshot::channel();
                sender
                    .send(Err(anyhow::anyhow!(
                        "mismatched provider and checkpoint types"
                    )))
                    .ok();
                receiver
            }
        }
    }

    pub fn protect_archived_state(
        &self,
        checkpoint: &ArchiveCheckpoint,
        ref_id: &str,
        cx: &mut App,
    ) -> oneshot::Receiver<Result<()>> {
        match (self, checkpoint) {
            (Self::Git { repo }, ArchiveCheckpoint::Git { unstaged_commit_hash, .. }) => {
                repo.update(cx, |repo, _cx| {
                    repo.update_ref(ref_id.to_string(), unstaged_commit_hash.clone())
                })
            }
            (Self::Jj { .. }, _) => {
                // jj doesn't need GC protection
                let (sender, receiver) = oneshot::channel();
                sender.send(Ok(())).ok();
                receiver
            }
            _ => {
                let (sender, receiver) = oneshot::channel();
                sender
                    .send(Err(anyhow::anyhow!(
                        "mismatched provider and checkpoint types"
                    )))
                    .ok();
                receiver
            }
        }
    }

    pub fn unprotect_archived_state(
        &self,
        ref_id: &str,
        cx: &mut App,
    ) -> oneshot::Receiver<Result<()>> {
        match self {
            Self::Git { repo } => {
                repo.update(cx, |repo, _cx| repo.delete_ref(ref_id.to_string()))
            }
            Self::Jj { .. } => {
                let (sender, receiver) = oneshot::channel();
                sender.send(Ok(())).ok();
                receiver
            }
        }
    }

    pub fn recreate_workspace(
        &self,
        path: PathBuf,
        checkpoint: &ArchiveCheckpoint,
        cx: &mut App,
    ) -> oneshot::Receiver<Result<()>> {
        match (self, checkpoint) {
            (Self::Git { repo }, ArchiveCheckpoint::Git { original_commit_hash, .. }) => {
                repo.update(cx, |repo, _cx| {
                    repo.create_worktree_detached(path, original_commit_hash.clone())
                })
            }
            (Self::Jj { repo_root, executor }, ArchiveCheckpoint::Jj { change_id }) => {
                let (sender, receiver) = oneshot::channel();
                let repo_root = repo_root.clone();
                let change_id = change_id.clone();
                executor
                    .spawn(async move {
                        let result =
                            jj_recreate_workspace(&repo_root, &path, &change_id).await;
                        sender.send(result).ok();
                    })
                    .detach();
                receiver
            }
            _ => {
                let (sender, receiver) = oneshot::channel();
                sender
                    .send(Err(anyhow::anyhow!(
                        "mismatched provider and checkpoint types"
                    )))
                    .ok();
                receiver
            }
        }
    }

    pub fn repair_workspaces(&self, cx: &mut App) -> oneshot::Receiver<Result<()>> {
        match self {
            Self::Git { repo } => {
                repo.update(cx, |repo, _cx| repo.repair_worktrees())
            }
            Self::Jj { .. } => {
                let (sender, receiver) = oneshot::channel();
                sender.send(Ok(())).ok();
                receiver
            }
        }
    }

    pub fn is_workspace_registered(
        &self,
        workspace_path: &Path,
        _cx: &mut App,
    ) -> Task<bool> {
        match self {
            Self::Git { .. } => Task::ready(true),
            Self::Jj {
                repo_root,
                executor,
            } => {
                let repo_root = repo_root.clone();
                let workspace_path = workspace_path.to_path_buf();
                executor.spawn(async move {
                    jj_is_workspace_registered(&repo_root, &workspace_path)
                        .await
                        .unwrap_or(false)
                })
            }
        }
    }

    /// Restore the branch/bookmark after recreating an archived workspace.
    /// For git, switches to the branch (or creates it if needed).
    /// For jj, edits the change.
    pub fn restore_branch(
        &self,
        branch_name: &str,
        cx: &mut App,
    ) -> oneshot::Receiver<Result<()>> {
        match self {
            Self::Git { repo } => {
                repo.update(cx, |repo, _cx| repo.change_branch(branch_name.to_string()))
            }
            Self::Jj { .. } => {
                // jj doesn't need separate branch restoration — the change edit
                // in restore_archive_checkpoint handles this.
                let (sender, receiver) = oneshot::channel();
                sender.send(Ok(())).ok();
                receiver
            }
        }
    }

    pub fn create_branch_fallback(
        &self,
        branch_name: &str,
        cx: &mut App,
    ) -> oneshot::Receiver<Result<()>> {
        match self {
            Self::Git { repo } => {
                repo.update(cx, |repo, _cx| {
                    repo.create_branch(branch_name.to_string(), None)
                })
            }
            Self::Jj { .. } => {
                let (sender, receiver) = oneshot::channel();
                sender.send(Ok(())).ok();
                receiver
            }
        }
    }

    /// For git repos, returns the Entity<Repository> for operations that
    /// still need direct git-specific access (e.g. branch listing).
    pub fn git_repo(&self) -> Option<&Entity<git_store::Repository>> {
        match self {
            Self::Git { repo } => Some(repo),
            Self::Jj { .. } => None,
        }
    }

    /// List existing linked workspaces for this provider.
    ///
    /// For git, converts the cached `linked_worktrees` snapshot.
    /// For jj, runs `jj workspace list` and resolves workspace paths
    /// from the worktree directory convention.
    pub fn list_workspaces(
        &self,
        worktree_directory_setting: &str,
        cx: &App,
    ) -> Task<Result<Vec<LinkedWorkspace>>> {
        match self {
            Self::Git { repo } => {
                let workspaces = repo
                    .read(cx)
                    .linked_worktrees()
                    .iter()
                    .map(|wt| LinkedWorkspace {
                        path: wt.path.clone(),
                        display_name: wt.display_name().to_string(),
                        ref_name: wt.branch_name().map(|s| s.to_string()),
                    })
                    .collect();
                Task::ready(Ok(workspaces))
            }
            Self::Jj {
                repo_root,
                executor,
            } => {
                let repo_root = repo_root.clone();
                let setting = worktree_directory_setting.to_string();
                executor.spawn(async move {
                    jj_list_workspaces(&repo_root, &setting).await
                })
            }
        }
    }
}

// --- jj CLI helpers ---

async fn jj_list_workspaces(
    repo_root: &Path,
    worktree_directory_setting: &str,
) -> Result<Vec<LinkedWorkspace>> {
    let output = util::command::new_command("jj")
        .current_dir(repo_root)
        .args(["workspace", "list"])
        .output()
        .await?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        anyhow::bail!("jj workspace list failed: {stderr}");
    }

    let stdout = String::from_utf8(output.stdout)?;
    let workspace_names = parse_jj_workspace_list(&stdout);

    let worktrees_dir =
        git_store::worktrees_directory_for_repo(repo_root, worktree_directory_setting)?;

    let project_name = repo_root
        .file_name()
        .ok_or_else(|| anyhow::anyhow!("repo root must have a directory name"))?;

    let mut workspaces = Vec::new();
    for name in workspace_names {
        if name == "default" {
            continue;
        }
        let path = worktrees_dir.join(&name).join(project_name);
        if path.exists() {
            workspaces.push(LinkedWorkspace {
                path,
                display_name: name,
                ref_name: None,
            });
        }
    }

    Ok(workspaces)
}

/// Extract the jj workspace name from a workspace path.
///
/// The path structure is `worktrees_dir / workspace_name / project_name`,
/// so the workspace name is the parent directory's file_name, not the
/// leaf component (which is the project name).
fn jj_workspace_name_from_path(workspace_path: &Path) -> Result<&str> {
    workspace_path
        .parent()
        .and_then(|p| p.file_name())
        .and_then(|n| n.to_str())
        .ok_or_else(|| {
            anyhow::anyhow!(
                "workspace path must have the form <worktrees_dir>/<workspace_name>/<project_name>"
            )
        })
}

async fn jj_create_workspace(repo_root: &Path, workspace_path: &Path) -> Result<()> {
    let workspace_name = jj_workspace_name_from_path(workspace_path)?;

    std::fs::create_dir_all(workspace_path.parent().unwrap_or(workspace_path))?;

    let output = util::command::new_command("jj")
        .current_dir(repo_root)
        .args(["workspace", "add", "--name", workspace_name, "--"])
        .arg(workspace_path)
        .output()
        .await?;

    if output.status.success() {
        Ok(())
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr);
        anyhow::bail!("jj workspace add failed: {stderr}");
    }
}

async fn jj_remove_workspace(repo_root: &Path, workspace_path: &Path) -> Result<()> {
    let workspace_name = jj_workspace_name_from_path(workspace_path)?;

    let output = util::command::new_command("jj")
        .current_dir(repo_root)
        .args(["workspace", "forget", workspace_name])
        .output()
        .await?;

    let forget_error = if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        Some(anyhow::anyhow!("jj workspace forget failed: {stderr}"))
    } else {
        None
    };

    // Remove the directory regardless of whether forget succeeded,
    // since the directory may still exist from a previous partial cleanup.
    if workspace_path.exists() {
        std::fs::remove_dir_all(workspace_path)?;
    }

    if let Some(error) = forget_error {
        return Err(error);
    }

    Ok(())
}

async fn jj_create_archive_checkpoint(workspace_path: &Path) -> Result<ArchiveCheckpoint> {
    let output = util::command::new_command("jj")
        .current_dir(workspace_path)
        .args(["log", "-r", "@", "--no-graph", "-T", "change_id"])
        .output()
        .await?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        anyhow::bail!("jj log failed: {stderr}");
    }

    let change_id = String::from_utf8(output.stdout)?.trim().to_string();
    if change_id.is_empty() {
        anyhow::bail!("jj returned empty change ID");
    }

    Ok(ArchiveCheckpoint::Jj { change_id })
}

async fn jj_restore_archive_checkpoint(workspace_path: &Path, change_id: &str) -> Result<()> {
    let output = util::command::new_command("jj")
        .current_dir(workspace_path)
        .args(["edit", change_id])
        .output()
        .await?;

    if output.status.success() {
        Ok(())
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr);
        anyhow::bail!("jj edit failed: {stderr}");
    }
}

async fn jj_recreate_workspace(
    repo_root: &Path,
    workspace_path: &Path,
    change_id: &str,
) -> Result<()> {
    jj_create_workspace(repo_root, workspace_path).await?;
    // Edit the archived change in the new workspace
    let output = util::command::new_command("jj")
        .current_dir(workspace_path)
        .args(["edit", change_id])
        .output()
        .await?;

    if output.status.success() {
        Ok(())
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr);
        anyhow::bail!("jj edit failed after workspace creation: {stderr}");
    }
}

/// Parse workspace names from `jj workspace list` default output.
///
/// Each line of the output has the format:
///   workspace_name: change_id_short commit_id_short description
///
/// Returns a list of workspace names (including "default").
pub fn parse_jj_workspace_list(output: &str) -> Vec<String> {
    output
        .lines()
        .filter_map(|line| {
            let name = line.split(':').next()?.trim();
            if name.is_empty() {
                None
            } else {
                Some(name.to_string())
            }
        })
        .collect()
}

async fn jj_is_workspace_registered(repo_root: &Path, workspace_path: &Path) -> Result<bool> {
    let workspace_name = jj_workspace_name_from_path(workspace_path)?;

    let output = util::command::new_command("jj")
        .current_dir(repo_root)
        .args(["workspace", "list"])
        .output()
        .await?;

    if !output.status.success() {
        anyhow::bail!(
            "jj workspace list failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    let stdout = String::from_utf8(output.stdout)?;
    let names = parse_jj_workspace_list(&stdout);
    Ok(names.iter().any(|name| name == workspace_name))
}

/// Check if a path contains a `.jj` directory, indicating a jj repository.
pub fn is_jj_repo(path: &Path) -> bool {
    path.join(".jj").is_dir()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_jj_workspace_list_multiple() {
        let output = "\
default: rlvkpntz 3a0a0e8b (empty) (no description set)
my-workspace: zsqkmkoo 1a2b3c4d Add feature X
another-ws: xpqrstyz 5e6f7a8b Fix bug in parser";
        let names = parse_jj_workspace_list(output);
        assert_eq!(names, vec!["default", "my-workspace", "another-ws"]);
    }

    #[test]
    fn test_parse_jj_workspace_list_default_only() {
        let output = "default: rlvkpntz 3a0a0e8b (empty) (no description set)\n";
        let names = parse_jj_workspace_list(output);
        assert_eq!(names, vec!["default"]);
    }

    #[test]
    fn test_parse_jj_workspace_list_empty() {
        let names = parse_jj_workspace_list("");
        assert!(names.is_empty());
    }

    #[test]
    fn test_jj_workspace_name_from_path() {
        // Path structure: worktrees_dir / workspace_name / project_name
        let path = Path::new("/home/user/worktrees/glacial-pass/readyset");
        assert_eq!(
            jj_workspace_name_from_path(path).unwrap(),
            "glacial-pass"
        );
    }

    #[test]
    fn test_jj_workspace_name_from_path_no_parent() {
        let path = Path::new("/readyset");
        assert!(jj_workspace_name_from_path(path).is_err());
    }
}
