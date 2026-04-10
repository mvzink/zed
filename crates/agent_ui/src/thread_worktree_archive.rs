use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use agent_client_protocol as acp;
use anyhow::{Context as _, Result, anyhow};
use gpui::{App, AsyncApp, Entity, Task};
use project::{
    LocalProjectFlags, Project, WorktreeId,
    git_store::{Repository, resolve_git_worktree_to_main_repo},
};
use util::ResultExt;
use workspace::{AppState, MultiWorkspace, Workspace};

use crate::thread_metadata_store::{ArchivedWorktree, ThreadMetadataStore};
use crate::workspace_provider::{VcsKind, WorkspaceProvider, is_jj_repo};

/// The plan for archiving a single worktree/workspace root.
///
/// A thread can have multiple folder paths open, so there may be multiple
/// `RootPlan`s per archival operation. Each one captures everything needed to
/// persist the worktree's VCS state and then remove it from disk.
///
/// All fields are gathered synchronously by [`build_root_plan`] while the
/// worktree is still loaded in open projects. This is important because
/// workspace removal tears down project and repository entities, making
/// them unavailable for the later async persist/remove steps.
#[derive(Clone)]
pub struct RootPlan {
    /// Absolute path of the worktree/workspace on disk.
    pub root_path: PathBuf,
    /// Absolute path to the main repository this worktree is linked to.
    pub main_repo_path: PathBuf,
    /// Every open `Project` that has this worktree loaded, so they can all
    /// call `remove_worktree` and release it during [`remove_root`].
    pub affected_projects: Vec<AffectedProject>,
    /// The VCS provider for this worktree. `None` when no `Repository` entity
    /// was available for git, or when the worktree isn't a linked worktree.
    /// For jj, this is always `Some` when the path is inside a jj workspace.
    pub provider: Option<WorkspaceProvider>,
    /// The branch the worktree was on, so it can be restored later (git only).
    pub branch_name: Option<String>,
}

/// A `Project` that references a worktree being archived, paired with the
/// `WorktreeId` it uses for that worktree.
///
/// The same worktree path can appear in multiple open workspaces/projects
/// (e.g. when the user has two windows open that both include the same
/// linked worktree). Each one needs to call `remove_worktree` and wait for
/// the release during [`remove_root`], otherwise the project would still
/// hold a reference to the directory and `git worktree remove` would fail.
#[derive(Clone)]
pub struct AffectedProject {
    pub project: Entity<Project>,
    pub worktree_id: WorktreeId,
}

fn archived_worktree_ref_name(id: i64) -> String {
    format!("refs/archived-worktrees/{}", id)
}

/// Builds a [`RootPlan`] for archiving the worktree/workspace at `path`.
///
/// This is a synchronous planning step that must run *before* any workspace
/// removal, because it needs live project and repository entities that are
/// torn down when a workspace is removed.
///
/// For git worktrees: finds the Repository entity, determines the main repo
/// path, and captures the branch name.
///
/// For jj workspaces: detects `.jj` directory, resolves the main repo root,
/// and creates a `WorkspaceProvider::Jj`.
///
/// Returns `None` if no open project has this path as a visible worktree.
pub fn build_root_plan(
    path: &Path,
    workspaces: &[Entity<Workspace>],
    cx: &App,
) -> Option<RootPlan> {
    let path = path.to_path_buf();

    let affected_projects = workspaces
        .iter()
        .filter_map(|workspace| {
            let project = workspace.read(cx).project().clone();
            let worktree = project
                .read(cx)
                .visible_worktrees(cx)
                .find(|worktree| worktree.read(cx).abs_path().as_ref() == path.as_path())?;
            let worktree_id = worktree.read(cx).id();
            Some(AffectedProject {
                project,
                worktree_id,
            })
        })
        .collect::<Vec<_>>();

    if affected_projects.is_empty() {
        return None;
    }

    // Check for jj workspace first (jj repos may also have .git via colocated repos,
    // but jj workspaces created by `jj workspace add` have their own .jj directory).
    if is_jj_repo(&path) {
        if let Some(main_repo_path) = resolve_jj_main_repo(&path) {
            return Some(RootPlan {
                root_path: path,
                main_repo_path: main_repo_path.clone(),
                affected_projects,
                provider: Some(WorkspaceProvider::Jj {
                    repo_root: main_repo_path,
                    executor: cx.background_executor().clone(),
                }),
                branch_name: None,
            });
        }
    }

    // Git worktree detection
    let linked_repo = workspaces
        .iter()
        .flat_map(|workspace| {
            workspace
                .read(cx)
                .project()
                .read(cx)
                .repositories(cx)
                .values()
                .cloned()
                .collect::<Vec<_>>()
        })
        .find_map(|repo| {
            let snapshot = repo.read(cx).snapshot();
            (snapshot.is_linked_worktree()
                && snapshot.work_directory_abs_path.as_ref() == path.as_path())
            .then_some((snapshot, repo))
        });

    let matching_worktree_snapshot = workspaces.iter().find_map(|workspace| {
        workspace
            .read(cx)
            .project()
            .read(cx)
            .visible_worktrees(cx)
            .find(|worktree| worktree.read(cx).abs_path().as_ref() == path.as_path())
            .map(|worktree| worktree.read(cx).snapshot())
    });

    let (main_repo_path, provider, branch_name) =
        if let Some((linked_snapshot, repo)) = linked_repo {
            (
                linked_snapshot.original_repo_abs_path.to_path_buf(),
                Some(WorkspaceProvider::Git { repo }),
                linked_snapshot
                    .branch
                    .as_ref()
                    .map(|branch| branch.name().to_string()),
            )
        } else {
            let main_repo_path = matching_worktree_snapshot
                .as_ref()?
                .root_repo_common_dir()
                .and_then(|dir| dir.parent())?
                .to_path_buf();
            (main_repo_path, None, None)
        };

    Some(RootPlan {
        root_path: path,
        main_repo_path,
        affected_projects,
        provider,
        branch_name,
    })
}

/// Resolve the main jj repo root from a workspace path.
///
/// For jj workspaces created by `jj workspace add`, the `.jj/repo`
/// entry is a symlink pointing to the main repo's `.jj/repo`. For
/// the main workspace itself, `.jj/repo` is a real directory.
fn resolve_jj_main_repo(workspace_path: &Path) -> Option<PathBuf> {
    let jj_repo = workspace_path.join(".jj").join("repo");
    if jj_repo.is_symlink() {
        // Linked workspace: resolve the symlink to find the main repo
        let resolved = jj_repo.read_link().ok()?;
        // resolved points to <main_repo>/.jj/repo
        // We need to go up two levels: .jj/repo -> .jj -> main_repo
        let jj_dir = resolved.parent()?;
        let main_repo = jj_dir.parent()?;
        Some(main_repo.to_path_buf())
    } else if jj_repo.is_dir() {
        // This IS the main repo
        Some(workspace_path.to_path_buf())
    } else {
        None
    }
}

/// Returns `true` if any unarchived thread other than `current_session_id`
/// references `path` in its folder paths. Used to determine whether a
/// worktree can safely be removed from disk.
pub fn path_is_referenced_by_other_unarchived_threads(
    current_session_id: &acp::SessionId,
    path: &Path,
    cx: &App,
) -> bool {
    ThreadMetadataStore::global(cx)
        .read(cx)
        .entries()
        .filter(|thread| thread.session_id != *current_session_id)
        .filter(|thread| !thread.archived)
        .any(|thread| {
            thread
                .folder_paths
                .paths()
                .iter()
                .any(|other_path| other_path.as_path() == path)
        })
}

/// Removes a worktree from all affected projects and deletes it from disk.
///
/// This is the destructive counterpart to [`persist_worktree_state`]. It
/// first detaches the worktree from every [`AffectedProject`], waits for
/// each project to fully release it, then removes the worktree/workspace
/// via the appropriate VCS provider. If removal fails, the worktree is
/// re-added to each project via [`rollback_root`].
pub async fn remove_root(root: RootPlan, cx: &mut AsyncApp) -> Result<()> {
    let release_tasks: Vec<_> = root
        .affected_projects
        .iter()
        .map(|affected| {
            let project = affected.project.clone();
            let worktree_id = affected.worktree_id;
            project.update(cx, |project, cx| {
                let wait = project.wait_for_worktree_release(worktree_id, cx);
                project.remove_worktree(worktree_id, cx);
                wait
            })
        })
        .collect();

    if let Err(error) = remove_root_after_worktree_removal(&root, release_tasks, cx).await {
        rollback_root(&root, cx).await;
        return Err(error);
    }

    Ok(())
}

async fn remove_root_after_worktree_removal(
    root: &RootPlan,
    release_tasks: Vec<Task<Result<()>>>,
    cx: &mut AsyncApp,
) -> Result<()> {
    for task in release_tasks {
        if let Err(error) = task.await {
            log::error!("Failed waiting for worktree release: {error:#}");
        }
    }

    if let Some(provider) = &root.provider {
        // Use the provider to remove the workspace (git or jj)
        let rx = cx.update(|cx| provider.remove_workspace(root.root_path.clone(), true, cx));
        rx.await
            .map_err(|_| anyhow!("workspace removal was canceled"))?
    } else {
        // Git fallback: create temp project
        let (repo, _temp_project) = find_or_create_repository(&root.main_repo_path, cx).await?;
        let receiver = repo.update(cx, |repo: &mut Repository, _cx| {
            repo.remove_worktree(root.root_path.clone(), true)
        });
        let result = receiver
            .await
            .map_err(|_| anyhow!("git worktree removal was canceled"))?;
        drop(_temp_project);
        result
    }
}

/// Finds a live `Repository` entity for the given path, or creates a temporary
/// `Project::local` to obtain one.
///
/// `Repository` entities can only be obtained through a `Project` because
/// `GitStore` (which creates and manages `Repository` entities) is owned by
/// `Project`. When no open workspace contains the repo we need, we spin up a
/// headless `Project::local` just to get a `Repository` handle. The caller
/// keeps the returned `Option<Entity<Project>>` alive for the duration of the
/// git operations, then drops it.
///
/// Future improvement: decoupling `GitStore` from `Project` so that
/// `Repository` entities can be created standalone would eliminate this
/// temporary-project workaround.
async fn find_or_create_repository(
    repo_path: &Path,
    cx: &mut AsyncApp,
) -> Result<(Entity<Repository>, Option<Entity<Project>>)> {
    let repo_path_owned = repo_path.to_path_buf();
    let live_repo = cx.update(|cx| {
        all_open_workspaces(cx)
            .into_iter()
            .flat_map(|workspace| {
                workspace
                    .read(cx)
                    .project()
                    .read(cx)
                    .repositories(cx)
                    .values()
                    .cloned()
                    .collect::<Vec<_>>()
            })
            .find(|repo| {
                repo.read(cx).snapshot().work_directory_abs_path.as_ref()
                    == repo_path_owned.as_path()
            })
    });

    if let Some(repo) = live_repo {
        return Ok((repo, None));
    }

    let app_state =
        current_app_state(cx).context("no app state available for temporary project")?;
    let temp_project = cx.update(|cx| {
        Project::local(
            app_state.client.clone(),
            app_state.node_runtime.clone(),
            app_state.user_store.clone(),
            app_state.languages.clone(),
            app_state.fs.clone(),
            None,
            LocalProjectFlags::default(),
            cx,
        )
    });

    let repo_path_for_worktree = repo_path.to_path_buf();
    let create_worktree = temp_project.update(cx, |project, cx| {
        project.create_worktree(repo_path_for_worktree, true, cx)
    });
    let _worktree = create_worktree.await?;
    let initial_scan = temp_project.read_with(cx, |project, cx| project.wait_for_initial_scan(cx));
    initial_scan.await;

    let repo_path_for_find = repo_path.to_path_buf();
    let repo = temp_project
        .update(cx, |project, cx| {
            project
                .repositories(cx)
                .values()
                .find(|repo| {
                    repo.read(cx).snapshot().work_directory_abs_path.as_ref()
                        == repo_path_for_find.as_path()
                })
                .cloned()
        })
        .context("failed to resolve temporary repository handle")?;

    let barrier = repo.update(cx, |repo: &mut Repository, _cx| repo.barrier());
    barrier
        .await
        .map_err(|_| anyhow!("temporary repository barrier canceled"))?;
    Ok((repo, Some(temp_project)))
}

/// Re-adds the worktree to every affected project after a failed
/// [`remove_root`].
async fn rollback_root(root: &RootPlan, cx: &mut AsyncApp) {
    for affected in &root.affected_projects {
        let task = affected.project.update(cx, |project, cx| {
            project.create_worktree(root.root_path.clone(), true, cx)
        });
        task.await.log_err();
    }
}

/// Saves the worktree's VCS state so it can be restored later.
///
/// For git: creates two detached WIP commits (staged + unstaged) and a
/// GC-protection ref on the main repo.
///
/// For jj: captures the current change ID (jj already tracks working-copy
/// changes inline, so no extra commits are needed).
///
/// On success, returns the archived worktree DB row ID for rollback.
pub async fn persist_worktree_state(root: &RootPlan, cx: &mut AsyncApp) -> Result<i64> {
    // Obtain the provider, creating a temporary project if needed for git.
    let (provider, _temp_project) = match &root.provider {
        Some(provider) => (provider.clone(), None),
        None => {
            // Git fallback: create temp project to get a Repository entity
            let (repo, temp_project) = find_or_create_repository(&root.root_path, cx).await?;
            (WorkspaceProvider::Git { repo }, temp_project)
        }
    };

    // Create the archive checkpoint (git: two detached commits, jj: capture change ID)
    let checkpoint_rx = cx.update(|cx| provider.create_archive_checkpoint(&root.root_path, cx));
    let checkpoint = checkpoint_rx
        .await
        .map_err(|_| anyhow!("create_archive_checkpoint canceled"))?
        .context("failed to create archive checkpoint")?;

    // Read branch name (git only)
    let branch_name = root.branch_name.clone().or_else(|| {
        if let Some(repo) = provider.git_repo() {
            repo.read_with(cx, |repo, _cx| {
                repo.snapshot()
                    .branch
                    .as_ref()
                    .map(|branch| branch.name().to_string())
            })
        } else {
            None
        }
    });

    // Create DB record
    let store = cx.update(|cx| ThreadMetadataStore::global(cx));
    let worktree_path_str = root.root_path.to_string_lossy().to_string();
    let main_repo_path_str = root.main_repo_path.to_string_lossy().to_string();

    let db_result = store
        .read_with(cx, |store, cx| {
            store.create_archived_worktree(
                worktree_path_str.clone(),
                main_repo_path_str.clone(),
                branch_name.clone(),
                &checkpoint,
                cx,
            )
        })
        .await
        .context("failed to create archived worktree DB record");
    let archived_worktree_id = match db_result {
        Ok(id) => id,
        Err(error) => {
            return Err(error);
        }
    };

    // Link all threads on this worktree to the archived record
    let session_ids: Vec<acp::SessionId> = store.read_with(cx, |store, _cx| {
        store
            .entries()
            .filter(|thread| {
                thread
                    .folder_paths
                    .paths()
                    .iter()
                    .any(|p| p.as_path() == root.root_path)
            })
            .map(|thread| thread.session_id.clone())
            .collect()
    });

    for session_id in &session_ids {
        let link_result = store
            .read_with(cx, |store, cx| {
                store.link_thread_to_archived_worktree(
                    session_id.0.to_string(),
                    archived_worktree_id,
                    cx,
                )
            })
            .await;
        if let Err(error) = link_result {
            if let Err(delete_error) = store
                .read_with(cx, |store, cx| {
                    store.delete_archived_worktree(archived_worktree_id, cx)
                })
                .await
            {
                log::error!(
                    "Failed to delete archived worktree DB record during link rollback: \
                     {delete_error:#}"
                );
            }
            return Err(error.context("failed to link thread to archived worktree"));
        }
    }

    // Protect archived state from GC (git: create ref, jj: no-op)
    let ref_name = archived_worktree_ref_name(archived_worktree_id);
    let main_provider = build_main_repo_provider(&root.main_repo_path, &provider, cx).await?;
    let rx = cx.update(|cx| main_provider.provider.protect_archived_state(&checkpoint, &ref_name, cx));
    rx.await
        .map_err(|_| anyhow!("protect_archived_state canceled"))
        .and_then(|r| r)
        .with_context(|| format!("failed to protect archived state on main repo"))?;

    Ok(archived_worktree_id)
}

/// A provider for the main repo, potentially with a temporary project to keep it alive.
struct MainRepoProvider {
    provider: WorkspaceProvider,
    _temp_project: Option<Entity<Project>>,
}

/// Build a WorkspaceProvider for the main repo (needed for git ref operations).
async fn build_main_repo_provider(
    main_repo_path: &Path,
    worktree_provider: &WorkspaceProvider,
    cx: &mut AsyncApp,
) -> Result<MainRepoProvider> {
    match worktree_provider {
        WorkspaceProvider::Jj {
            repo_root,
            executor,
        } => Ok(MainRepoProvider {
            provider: WorkspaceProvider::Jj {
                repo_root: repo_root.clone(),
                executor: executor.clone(),
            },
            _temp_project: None,
        }),
        WorkspaceProvider::Git { .. } => {
            let (repo, temp_project) = find_or_create_repository(main_repo_path, cx)
                .await
                .context("could not open main repo")?;
            Ok(MainRepoProvider {
                provider: WorkspaceProvider::Git { repo },
                _temp_project: temp_project,
            })
        }
    }
}

/// Undoes a successful [`persist_worktree_state`] by removing GC protection
/// and deleting the DB record.
pub async fn rollback_persist(archived_worktree_id: i64, root: &RootPlan, cx: &mut AsyncApp) {
    // Unprotect archived state (git: delete ref, jj: no-op)
    if let Some(provider) = &root.provider {
        if let Ok(main_provider) = build_main_repo_provider(&root.main_repo_path, provider, cx).await {
            let ref_name = archived_worktree_ref_name(archived_worktree_id);
            let rx = cx.update(|cx| main_provider.provider.unprotect_archived_state(&ref_name, cx));
            rx.await.ok().and_then(|r| r.log_err());
        }
    } else if let Ok((main_repo, _temp_project)) =
        find_or_create_repository(&root.main_repo_path, cx).await
    {
        let ref_name = archived_worktree_ref_name(archived_worktree_id);
        let rx = main_repo.update(cx, |repo, _cx| repo.delete_ref(ref_name));
        rx.await.ok().and_then(|r| r.log_err());
        drop(_temp_project);
    }

    // Delete the DB record
    let store = cx.update(|cx| ThreadMetadataStore::global(cx));
    if let Err(error) = store
        .read_with(cx, |store, cx| {
            store.delete_archived_worktree(archived_worktree_id, cx)
        })
        .await
    {
        log::error!("Failed to delete archived worktree DB record during rollback: {error:#}");
    }
}

/// Restores a previously archived worktree/workspace back to disk from its
/// DB record. Dispatches to git-specific or jj-specific restore based on
/// the stored `vcs_kind`.
pub async fn restore_workspace(
    row: &ArchivedWorktree,
    cx: &mut AsyncApp,
) -> Result<PathBuf> {
    match row.vcs_kind {
        VcsKind::Git => restore_workspace_git(row, cx).await,
        VcsKind::Jj => restore_workspace_jj(row, cx).await,
    }
}

async fn restore_workspace_git(
    row: &ArchivedWorktree,
    cx: &mut AsyncApp,
) -> Result<PathBuf> {
    let checkpoint = row.checkpoint()?;

    let (main_repo, _temp_project) = find_or_create_repository(&row.main_repo_path, cx).await?;
    let main_provider = WorkspaceProvider::Git {
        repo: main_repo.clone(),
    };

    let worktree_path = &row.worktree_path;
    let app_state = current_app_state(cx).context("no app state available")?;
    let already_exists = app_state.fs.metadata(worktree_path).await?.is_some();

    let created_new_worktree = if already_exists {
        let is_git_worktree =
            resolve_git_worktree_to_main_repo(app_state.fs.as_ref(), worktree_path)
                .await
                .is_some();

        if !is_git_worktree {
            let rx = cx.update(|cx| main_provider.repair_workspaces(cx));
            rx.await
                .map_err(|_| anyhow!("worktree repair was canceled"))?
                .context("failed to repair worktrees")?;
        }
        false
    } else {
        let rx = cx.update(|cx| main_provider.recreate_workspace(worktree_path.clone(), &checkpoint, cx));
        rx.await
            .map_err(|_| anyhow!("worktree creation was canceled"))?
            .context("failed to create worktree")?;
        true
    };

    let (wt_repo, _temp_wt_project) = match find_or_create_repository(worktree_path, cx).await {
        Ok(result) => result,
        Err(error) => {
            remove_new_worktree_on_error(created_new_worktree, &main_repo, worktree_path, cx).await;
            return Err(error);
        }
    };
    let wt_provider = WorkspaceProvider::Git { repo: wt_repo.clone() };

    // Switch to the branch
    if let Some(branch_name) = &row.branch_name {
        let rx = cx.update(|cx| wt_provider.restore_branch(branch_name, cx));
        if let Err(checkout_error) = rx.await.map_err(|e| anyhow!("{e}")).and_then(|r| r) {
            log::debug!(
                "restore_branch('{}') failed: {checkout_error:#}, trying create_branch_fallback",
                branch_name
            );
            let rx = cx.update(|cx| wt_provider.create_branch_fallback(branch_name, cx));
            if let Ok(Err(error)) | Err(error) = rx.await.map_err(|e| anyhow!("{e}")) {
                log::warn!(
                    "Could not create branch '{}': {error} — \
                     restored worktree will be in detached HEAD state.",
                    branch_name
                );
            }
        }
    }

    // Restore the staged/unstaged state
    let restore_rx = cx.update(|cx| wt_provider.restore_archive_checkpoint(&checkpoint, worktree_path, cx));
    if let Err(error) = restore_rx
        .await
        .map_err(|_| anyhow!("restore_archive_checkpoint canceled"))
        .and_then(|r| r)
    {
        remove_new_worktree_on_error(created_new_worktree, &main_repo, worktree_path, cx).await;
        return Err(error.context("failed to restore archive checkpoint"));
    }

    Ok(worktree_path.clone())
}

async fn restore_workspace_jj(
    row: &ArchivedWorktree,
    cx: &mut AsyncApp,
) -> Result<PathBuf> {
    let checkpoint = row.checkpoint()?;
    let worktree_path = &row.worktree_path;

    let executor = cx.update(|cx| cx.background_executor().clone());
    let provider = WorkspaceProvider::Jj {
        repo_root: row.main_repo_path.clone(),
        executor,
    };

    let app_state = current_app_state(cx).context("no app state available")?;
    let already_exists = app_state.fs.metadata(worktree_path).await?.is_some();

    if !already_exists {
        let rx = cx.update(|cx| provider.recreate_workspace(worktree_path.clone(), &checkpoint, cx));
        rx.await
            .map_err(|_| anyhow!("jj workspace recreation was canceled"))?
            .context("failed to recreate jj workspace")?;
    } else {
        // Directory exists — verify jj knows about this workspace before editing.
        // If the workspace isn't registered (e.g. due to a previous partial cleanup),
        // recreate it rather than just editing (which would affect the wrong workspace).
        let is_registered = cx
            .update(|cx| provider.is_workspace_registered(worktree_path, cx))
            .await;

        if is_registered {
            let rx = cx.update(|cx| provider.restore_archive_checkpoint(&checkpoint, worktree_path, cx));
            rx.await
                .map_err(|_| anyhow!("jj restore_archive_checkpoint was canceled"))?
                .context("failed to restore jj archive checkpoint")?;
        } else {
            // Re-register workspace and edit the archived change
            let rx = cx.update(|cx| provider.recreate_workspace(worktree_path.clone(), &checkpoint, cx));
            rx.await
                .map_err(|_| anyhow!("jj workspace re-registration was canceled"))?
                .context("failed to re-register jj workspace")?;
        }
    }

    Ok(worktree_path.clone())
}

async fn remove_new_worktree_on_error(
    created_new_worktree: bool,
    main_repo: &Entity<Repository>,
    worktree_path: &PathBuf,
    cx: &mut AsyncApp,
) {
    if created_new_worktree {
        let rx = main_repo.update(cx, |repo, _cx| {
            repo.remove_worktree(worktree_path.clone(), true)
        });
        rx.await.ok().and_then(|r| r.log_err());
    }
}

/// Removes GC protection and deletes DB records for a single archived worktree.
/// Used when an archived worktree is no longer referenced by any thread.
pub async fn cleanup_archived_worktree_record(row: &ArchivedWorktree, cx: &mut AsyncApp) {
    // Unprotect archived state (git: delete ref, jj: no-op)
    match row.vcs_kind {
        VcsKind::Git => {
            if let Ok((main_repo, _temp_project)) =
                find_or_create_repository(&row.main_repo_path, cx).await
            {
                let ref_name = archived_worktree_ref_name(row.id);
                let rx = main_repo.update(cx, |repo, _cx| repo.delete_ref(ref_name));
                match rx.await {
                    Ok(Ok(())) => {}
                    Ok(Err(error)) => log::warn!("Failed to delete archive ref: {error}"),
                    Err(_) => log::warn!("Archive ref deletion was canceled"),
                }
                drop(_temp_project);
            }
        }
        VcsKind::Jj => {
            // No GC protection to clean up for jj
        }
    }

    // Delete the DB records
    let store = cx.update(|cx| ThreadMetadataStore::global(cx));
    store
        .read_with(cx, |store, cx| store.delete_archived_worktree(row.id, cx))
        .await
        .log_err();
}

/// Cleans up all archived worktree data associated with a thread being deleted.
///
/// This unlinks the thread from all its archived worktrees and, for any
/// archived worktree that is no longer referenced by any other thread,
/// deletes the git ref and DB records.
pub async fn cleanup_thread_archived_worktrees(session_id: &acp::SessionId, cx: &mut AsyncApp) {
    let store = cx.update(|cx| ThreadMetadataStore::global(cx));

    let archived_worktrees = store
        .read_with(cx, |store, cx| {
            store.get_archived_worktrees_for_thread(session_id.0.to_string(), cx)
        })
        .await;
    let archived_worktrees = match archived_worktrees {
        Ok(rows) => rows,
        Err(error) => {
            log::error!(
                "Failed to fetch archived worktrees for thread {}: {error:#}",
                session_id.0
            );
            return;
        }
    };

    if archived_worktrees.is_empty() {
        return;
    }

    if let Err(error) = store
        .read_with(cx, |store, cx| {
            store.unlink_thread_from_all_archived_worktrees(session_id.0.to_string(), cx)
        })
        .await
    {
        log::error!(
            "Failed to unlink thread {} from archived worktrees: {error:#}",
            session_id.0
        );
        return;
    }

    for row in &archived_worktrees {
        let still_referenced = store
            .read_with(cx, |store, cx| {
                store.is_archived_worktree_referenced(row.id, cx)
            })
            .await;
        match still_referenced {
            Ok(true) => {}
            Ok(false) => {
                cleanup_archived_worktree_record(row, cx).await;
            }
            Err(error) => {
                log::error!(
                    "Failed to check if archived worktree {} is still referenced: {error:#}",
                    row.id
                );
            }
        }
    }
}

/// Collects every `Workspace` entity across all open `MultiWorkspace` windows.
pub fn all_open_workspaces(cx: &App) -> Vec<Entity<Workspace>> {
    cx.windows()
        .into_iter()
        .filter_map(|window| window.downcast::<MultiWorkspace>())
        .flat_map(|multi_workspace| {
            multi_workspace
                .read(cx)
                .map(|multi_workspace| multi_workspace.workspaces().cloned().collect::<Vec<_>>())
                .unwrap_or_default()
        })
        .collect()
}

fn current_app_state(cx: &mut AsyncApp) -> Option<Arc<AppState>> {
    cx.update(|cx| {
        all_open_workspaces(cx)
            .into_iter()
            .next()
            .map(|workspace| workspace.read(cx).app_state().clone())
    })
}
