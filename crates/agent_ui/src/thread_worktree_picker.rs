use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;

use agent_settings::AgentSettings;
use fs::Fs;
use fuzzy::StringMatchCandidate;
use gpui::{
    AnyElement, App, Context, DismissEvent, Entity, EventEmitter, FocusHandle, Focusable,
    IntoElement, ParentElement, Render, SharedString, Styled, Task, Window, rems,
};
use picker::{Picker, PickerDelegate, PickerEditorPosition};
use project::Project;
use project::project_settings::ProjectSettings;
use settings::{NewThreadLocation, Settings, update_settings_file};
use ui::{
    Divider, DocumentationAside, HighlightedLabel, Label, LabelCommon, ListItem, ListItemSpacing,
    Tooltip, prelude::*,
};
use util::ResultExt as _;
use util::paths::PathExt;

use crate::ui::HoldForDefault;
use crate::workspace_provider::{self, LinkedWorkspace};
use crate::{NewWorktreeBranchTarget, StartThreadIn};

pub(crate) struct ThreadWorktreePicker {
    picker: Entity<Picker<ThreadWorktreePickerDelegate>>,
    focus_handle: FocusHandle,
    _subscription: gpui::Subscription,
    _jj_load_task: Option<Task<()>>,
}

impl ThreadWorktreePicker {
    pub fn new(
        project: Entity<Project>,
        current_target: &StartThreadIn,
        fs: Arc<dyn Fs>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let project_worktree_paths: Vec<PathBuf> = project
            .read(cx)
            .visible_worktrees(cx)
            .map(|wt| wt.read(cx).abs_path().to_path_buf())
            .collect();

        let preserved_branch_target = match current_target {
            StartThreadIn::NewWorktree { branch_target, .. } => branch_target.clone(),
            _ => NewWorktreeBranchTarget::default(),
        };

        // Count unique VCS roots (deduplicating colocated jj+git repos).
        let mut vcs_roots = std::collections::HashSet::new();
        let project_ref = project.read(cx);
        for (_, repo) in project_ref.repositories(cx).iter() {
            vcs_roots.insert(
                repo.read(cx)
                    .snapshot()
                    .work_directory_abs_path
                    .to_path_buf(),
            );
        }
        let jj_roots: Vec<PathBuf> = project_ref
            .visible_worktrees(cx)
            .filter_map(|wt| {
                let path = wt.read(cx).abs_path();
                if workspace_provider::is_jj_repo(&path) {
                    Some(path.to_path_buf())
                } else {
                    None
                }
            })
            .collect();
        for jj_root in &jj_roots {
            vcs_roots.insert(jj_root.clone());
        }
        let has_multiple_repositories = vcs_roots.len() > 1;

        // Collect git linked worktrees as LinkedWorkspace entries.
        let all_linked_workspaces: Vec<LinkedWorkspace> = if has_multiple_repositories {
            Vec::new()
        } else {
            project_ref
                .repositories(cx)
                .iter()
                .flat_map(|(_, repo)| {
                    repo.read(cx)
                        .linked_worktrees()
                        .iter()
                        .map(|wt| LinkedWorkspace {
                            path: wt.path.clone(),
                            display_name: wt.display_name().to_string(),
                            ref_name: wt.branch_name().map(|s| s.to_string()),
                        })
                        .collect::<Vec<_>>()
                })
                .collect()
        };

        let visible_workspaces: Vec<_> = all_linked_workspaces
            .iter()
            .filter(|ws| !project_worktree_paths.contains(&ws.path))
            .collect();

        let mut initial_matches = vec![
            ThreadWorktreeEntry::CurrentWorktree,
            ThreadWorktreeEntry::NewWorktree,
        ];

        if !visible_workspaces.is_empty() {
            initial_matches.push(ThreadWorktreeEntry::Separator);
            for workspace in &visible_workspaces {
                initial_matches.push(ThreadWorktreeEntry::LinkedWorktree {
                    workspace: (*workspace).clone(),
                    positions: Vec::new(),
                });
            }
        }

        let selected_index = match current_target {
            StartThreadIn::LocalProject => 0,
            StartThreadIn::NewWorktree { .. } => 1,
            StartThreadIn::LinkedWorktree { path, .. } => initial_matches
                .iter()
                .position(|entry| matches!(entry, ThreadWorktreeEntry::LinkedWorktree { workspace, .. } if workspace.path == *path))
                .unwrap_or(0),
        };

        let has_jj = !jj_roots.is_empty();
        let delegate = ThreadWorktreePickerDelegate {
            matches: initial_matches,
            all_linked_workspaces,
            has_multiple_repositories,
            has_jj,
            project_worktree_paths: project_worktree_paths.clone(),
            selected_index,
            project,
            preserved_branch_target,
            fs,
        };

        let picker = cx.new(|cx| {
            Picker::list(delegate, window, cx)
                .list_measure_all()
                .modal(false)
                .max_height(Some(rems(20.).into()))
        });

        let subscription = cx.subscribe(&picker, |_, _, _, cx| {
            cx.emit(DismissEvent);
        });

        // Spawn async loading of jj workspaces if any jj repos are detected.
        let jj_load_task = if !jj_roots.is_empty() && !has_multiple_repositories {
            let worktree_directory = ProjectSettings::get_global(cx)
                .git
                .worktree_directory
                .clone();
            let executor = cx.background_executor().clone();
            let project_worktree_paths = project_worktree_paths.clone();

            let mut workspace_tasks = Vec::new();
            for jj_root in jj_roots {
                let provider = workspace_provider::WorkspaceProvider::Jj {
                    repo_root: jj_root,
                    executor: executor.clone(),
                };
                workspace_tasks.push(provider.list_workspaces(&worktree_directory, cx));
            }

            let picker = picker.downgrade();
            Some(cx.spawn(async move |_this, cx| {
                let mut jj_workspaces = Vec::new();
                for task in workspace_tasks {
                    match task.await {
                        Ok(workspaces) => jj_workspaces.extend(workspaces),
                        Err(err) => log::warn!("Failed to list jj workspaces: {err}"),
                    }
                }

                let jj_workspaces: Vec<_> = jj_workspaces
                    .into_iter()
                    .filter(|ws| !project_worktree_paths.contains(&ws.path))
                    .collect();

                if jj_workspaces.is_empty() {
                    return;
                }

                picker
                    .update(cx, |picker, cx| {
                        let delegate = &mut picker.delegate;
                        delegate.all_linked_workspaces.extend(jj_workspaces.clone());

                        // Only add to visible matches if no query is active
                        // (empty query = initial state showing all entries).
                        let has_separator = delegate
                            .matches
                            .iter()
                            .any(|m| matches!(m, ThreadWorktreeEntry::Separator));
                        if !has_separator {
                            delegate.matches.push(ThreadWorktreeEntry::Separator);
                        }
                        for ws in jj_workspaces {
                            delegate.matches.push(ThreadWorktreeEntry::LinkedWorktree {
                                workspace: ws,
                                positions: Vec::new(),
                            });
                        }

                        cx.notify();
                    })
                    .log_err();
            }))
        } else {
            None
        };

        Self {
            focus_handle: picker.focus_handle(cx),
            picker,
            _subscription: subscription,
            _jj_load_task: jj_load_task,
        }
    }
}

impl Focusable for ThreadWorktreePicker {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl EventEmitter<DismissEvent> for ThreadWorktreePicker {}

impl Render for ThreadWorktreePicker {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .w(rems(20.))
            .elevation_3(cx)
            .child(self.picker.clone())
            .on_mouse_down_out(cx.listener(|_, _, _, cx| {
                cx.emit(DismissEvent);
            }))
    }
}

#[derive(Clone)]
enum ThreadWorktreeEntry {
    CurrentWorktree,
    NewWorktree,
    Separator,
    LinkedWorktree {
        workspace: LinkedWorkspace,
        positions: Vec<usize>,
    },
    CreateNamed {
        name: String,
        disabled_reason: Option<String>,
    },
}

pub(crate) struct ThreadWorktreePickerDelegate {
    matches: Vec<ThreadWorktreeEntry>,
    all_linked_workspaces: Vec<LinkedWorkspace>,
    has_multiple_repositories: bool,
    has_jj: bool,
    project_worktree_paths: Vec<PathBuf>,
    selected_index: usize,
    preserved_branch_target: NewWorktreeBranchTarget,
    project: Entity<Project>,
    fs: Arc<dyn Fs>,
}

impl ThreadWorktreePickerDelegate {
    fn new_worktree_action(&self, worktree_name: Option<String>) -> StartThreadIn {
        StartThreadIn::NewWorktree {
            worktree_name,
            branch_target: self.preserved_branch_target.clone(),
        }
    }

    fn sync_selected_index(&mut self, has_query: bool) {
        if !has_query {
            return;
        }

        if let Some(index) = self
            .matches
            .iter()
            .position(|entry| matches!(entry, ThreadWorktreeEntry::LinkedWorktree { .. }))
        {
            self.selected_index = index;
        } else if let Some(index) = self
            .matches
            .iter()
            .position(|entry| matches!(entry, ThreadWorktreeEntry::CreateNamed { .. }))
        {
            self.selected_index = index;
        } else {
            self.selected_index = 0;
        }
    }
}

impl PickerDelegate for ThreadWorktreePickerDelegate {
    type ListItem = AnyElement;

    fn placeholder_text(&self, _window: &mut Window, _cx: &mut App) -> Arc<str> {
        "Search or create worktrees…".into()
    }

    fn editor_position(&self) -> PickerEditorPosition {
        PickerEditorPosition::Start
    }

    fn match_count(&self) -> usize {
        self.matches.len()
    }

    fn selected_index(&self) -> usize {
        self.selected_index
    }

    fn set_selected_index(
        &mut self,
        ix: usize,
        _window: &mut Window,
        _cx: &mut Context<Picker<Self>>,
    ) {
        self.selected_index = ix;
    }

    fn can_select(&self, ix: usize, _window: &mut Window, _cx: &mut Context<Picker<Self>>) -> bool {
        !matches!(self.matches.get(ix), Some(ThreadWorktreeEntry::Separator))
    }

    fn update_matches(
        &mut self,
        query: String,
        window: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Task<()> {
        let linked_workspaces: Vec<_> = if self.has_multiple_repositories {
            Vec::new()
        } else {
            self.all_linked_workspaces
                .iter()
                .filter(|ws| !self.project_worktree_paths.contains(&ws.path))
                .cloned()
                .collect()
        };

        let normalized_query = query.replace(' ', "-");
        let has_named_workspace = self
            .all_linked_workspaces
            .iter()
            .any(|ws| ws.display_name == normalized_query);
        let create_named_disabled_reason = if self.has_multiple_repositories {
            Some("Cannot create a named worktree in a project with multiple repositories".into())
        } else if has_named_workspace {
            Some("A worktree with this name already exists".into())
        } else {
            None
        };

        let mut matches = vec![
            ThreadWorktreeEntry::CurrentWorktree,
            ThreadWorktreeEntry::NewWorktree,
        ];

        if query.is_empty() {
            if !linked_workspaces.is_empty() {
                matches.push(ThreadWorktreeEntry::Separator);
            }
            for workspace in &linked_workspaces {
                matches.push(ThreadWorktreeEntry::LinkedWorktree {
                    workspace: workspace.clone(),
                    positions: Vec::new(),
                });
            }
        } else if linked_workspaces.is_empty() {
            matches.push(ThreadWorktreeEntry::Separator);
            matches.push(ThreadWorktreeEntry::CreateNamed {
                name: normalized_query,
                disabled_reason: create_named_disabled_reason,
            });
        } else {
            let candidates: Vec<_> = linked_workspaces
                .iter()
                .enumerate()
                .map(|(ix, ws)| StringMatchCandidate::new(ix, &ws.display_name))
                .collect();

            let executor = cx.background_executor().clone();
            let query_clone = query.clone();

            let task = cx.background_executor().spawn(async move {
                fuzzy::match_strings(
                    &candidates,
                    &query_clone,
                    true,
                    true,
                    10000,
                    &Default::default(),
                    executor,
                )
                .await
            });

            let linked_workspaces_clone = linked_workspaces;
            return cx.spawn_in(window, async move |picker, cx| {
                let fuzzy_matches = task.await;

                picker
                    .update_in(cx, |picker, _window, cx| {
                        let mut new_matches = vec![
                            ThreadWorktreeEntry::CurrentWorktree,
                            ThreadWorktreeEntry::NewWorktree,
                        ];

                        let has_extra_entries = !fuzzy_matches.is_empty();

                        if has_extra_entries {
                            new_matches.push(ThreadWorktreeEntry::Separator);
                        }

                        for candidate in &fuzzy_matches {
                            new_matches.push(ThreadWorktreeEntry::LinkedWorktree {
                                workspace: linked_workspaces_clone[candidate.candidate_id]
                                    .clone(),
                                positions: candidate.positions.clone(),
                            });
                        }

                        let has_exact_match = linked_workspaces_clone
                            .iter()
                            .any(|ws| ws.display_name == query);

                        if !has_exact_match {
                            if !has_extra_entries {
                                new_matches.push(ThreadWorktreeEntry::Separator);
                            }
                            new_matches.push(ThreadWorktreeEntry::CreateNamed {
                                name: normalized_query.clone(),
                                disabled_reason: create_named_disabled_reason.clone(),
                            });
                        }

                        picker.delegate.matches = new_matches;
                        picker.delegate.sync_selected_index(true);

                        cx.notify();
                    })
                    .log_err();
            });
        }

        self.matches = matches;
        self.sync_selected_index(!query.is_empty());

        Task::ready(())
    }

    fn confirm(&mut self, secondary: bool, window: &mut Window, cx: &mut Context<Picker<Self>>) {
        let Some(entry) = self.matches.get(self.selected_index) else {
            return;
        };

        match entry {
            ThreadWorktreeEntry::Separator => return,
            ThreadWorktreeEntry::CurrentWorktree => {
                if secondary {
                    update_settings_file(self.fs.clone(), cx, |settings, _| {
                        settings
                            .agent
                            .get_or_insert_default()
                            .set_new_thread_location(NewThreadLocation::LocalProject);
                    });
                }
                window.dispatch_action(Box::new(StartThreadIn::LocalProject), cx);
            }
            ThreadWorktreeEntry::NewWorktree => {
                if secondary {
                    update_settings_file(self.fs.clone(), cx, |settings, _| {
                        settings
                            .agent
                            .get_or_insert_default()
                            .set_new_thread_location(NewThreadLocation::NewWorktree);
                    });
                }
                window.dispatch_action(Box::new(self.new_worktree_action(None)), cx);
            }
            ThreadWorktreeEntry::LinkedWorktree { workspace, .. } => {
                window.dispatch_action(
                    Box::new(StartThreadIn::LinkedWorktree {
                        path: workspace.path.clone(),
                        display_name: workspace.display_name.clone(),
                    }),
                    cx,
                );
            }
            ThreadWorktreeEntry::CreateNamed {
                name,
                disabled_reason: None,
            } => {
                window.dispatch_action(Box::new(self.new_worktree_action(Some(name.clone()))), cx);
            }
            ThreadWorktreeEntry::CreateNamed {
                disabled_reason: Some(_),
                ..
            } => {
                return;
            }
        }

        cx.emit(DismissEvent);
    }

    fn dismissed(&mut self, _window: &mut Window, _cx: &mut Context<Picker<Self>>) {}

    fn render_match(
        &self,
        ix: usize,
        selected: bool,
        _window: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Option<Self::ListItem> {
        let entry = self.matches.get(ix)?;
        let project = self.project.read(cx);
        let is_new_worktree_disabled =
            project.repositories(cx).is_empty() || project.is_via_collab();

        match entry {
            ThreadWorktreeEntry::Separator => Some(
                div()
                    .py(DynamicSpacing::Base04.rems(cx))
                    .child(Divider::horizontal())
                    .into_any_element(),
            ),
            ThreadWorktreeEntry::CurrentWorktree => {
                let path_label = project.active_repository(cx).map(|repo| {
                    let path = repo.read(cx).work_directory_abs_path.clone();
                    path.compact().to_string_lossy().to_string()
                });

                Some(
                    ListItem::new("current-worktree")
                        .inset(true)
                        .spacing(ListItemSpacing::Sparse)
                        .toggle_state(selected)
                        .child(
                            v_flex()
                                .min_w_0()
                                .overflow_hidden()
                                .child(Label::new("Current Worktree"))
                                .when_some(path_label, |this, path| {
                                    this.child(
                                        Label::new(path)
                                            .size(LabelSize::Small)
                                            .color(Color::Muted)
                                            .truncate_start(),
                                    )
                                }),
                        )
                        .into_any_element(),
                )
            }
            ThreadWorktreeEntry::NewWorktree => {
                let item = ListItem::new("new-worktree")
                    .inset(true)
                    .spacing(ListItemSpacing::Sparse)
                    .toggle_state(selected)
                    .disabled(is_new_worktree_disabled)
                    .child(
                        v_flex()
                            .min_w_0()
                            .overflow_hidden()
                            .child(
                                Label::new(if self.has_jj {
                                    "New jj Workspace"
                                } else {
                                    "New Git Worktree"
                                })
                                    .when(is_new_worktree_disabled, |this| {
                                        this.color(Color::Disabled)
                                    }),
                            )
                            .child(
                                Label::new(if self.has_jj {
                                    "Get a fresh new workspace"
                                } else {
                                    "Get a fresh new worktree"
                                })
                                    .size(LabelSize::Small)
                                    .color(Color::Muted),
                            ),
                    );

                Some(
                    if is_new_worktree_disabled {
                        item.tooltip(Tooltip::text("Requires a Git or jj repository in the project"))
                    } else {
                        item
                    }
                    .into_any_element(),
                )
            }
            ThreadWorktreeEntry::LinkedWorktree {
                workspace,
                positions,
            } => {
                let display_name = &workspace.display_name;
                let first_line = display_name
                    .lines()
                    .next()
                    .unwrap_or(display_name.as_str());
                let positions: Vec<_> = positions
                    .iter()
                    .copied()
                    .filter(|&pos| pos < first_line.len())
                    .collect();
                let path = workspace.path.compact();

                Some(
                    ListItem::new(SharedString::from(format!("linked-worktree-{ix}")))
                        .inset(true)
                        .spacing(ListItemSpacing::Sparse)
                        .toggle_state(selected)
                        .child(
                            v_flex()
                                .min_w_0()
                                .overflow_hidden()
                                .child(
                                    HighlightedLabel::new(first_line.to_owned(), positions)
                                        .truncate(),
                                )
                                .child(
                                    Label::new(path.to_string_lossy().to_string())
                                        .size(LabelSize::Small)
                                        .color(Color::Muted)
                                        .truncate_start(),
                                ),
                        )
                        .into_any_element(),
                )
            }
            ThreadWorktreeEntry::CreateNamed {
                name,
                disabled_reason,
            } => {
                let is_disabled = disabled_reason.is_some();
                let item = ListItem::new("create-named-worktree")
                    .inset(true)
                    .spacing(ListItemSpacing::Sparse)
                    .toggle_state(selected)
                    .disabled(is_disabled)
                    .child(Label::new(format!("Create Worktree: \"{name}\"…")).color(
                        if is_disabled {
                            Color::Disabled
                        } else {
                            Color::Default
                        },
                    ));

                Some(
                    if let Some(reason) = disabled_reason.clone() {
                        item.tooltip(Tooltip::text(reason))
                    } else {
                        item
                    }
                    .into_any_element(),
                )
            }
        }
    }

    fn no_matches_text(&self, _window: &mut Window, _cx: &mut App) -> Option<SharedString> {
        None
    }

    fn documentation_aside(
        &self,
        _window: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Option<DocumentationAside> {
        let entry = self.matches.get(self.selected_index)?;
        let is_default = match entry {
            ThreadWorktreeEntry::CurrentWorktree => {
                let new_thread_location = AgentSettings::get_global(cx).new_thread_location;
                Some(new_thread_location == NewThreadLocation::LocalProject)
            }
            ThreadWorktreeEntry::NewWorktree => {
                let project = self.project.read(cx);
                let is_disabled = project.repositories(cx).is_empty() || project.is_via_collab();
                if is_disabled {
                    None
                } else {
                    let new_thread_location = AgentSettings::get_global(cx).new_thread_location;
                    Some(new_thread_location == NewThreadLocation::NewWorktree)
                }
            }
            _ => None,
        }?;

        let side = crate::ui::documentation_aside_side(cx);

        Some(DocumentationAside::new(
            side,
            Rc::new(move |_| {
                HoldForDefault::new(is_default)
                    .more_content(false)
                    .into_any_element()
            }),
        ))
    }

    fn documentation_aside_index(&self) -> Option<usize> {
        match self.matches.get(self.selected_index) {
            Some(ThreadWorktreeEntry::CurrentWorktree | ThreadWorktreeEntry::NewWorktree) => {
                Some(self.selected_index)
            }
            _ => None,
        }
    }
}
