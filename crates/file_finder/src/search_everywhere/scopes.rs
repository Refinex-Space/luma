use std::path::{Path, PathBuf};

use project::{
    ProjectEntryId, Worktree, WorktreeId,
    java_project::{JavaProjectKind, JavaProjectSnapshot, JavaSemanticState, JavaSemanticVersion},
    lsp_store::SymbolLocation,
};
use ui::{ContextMenu, IconPosition};
use util::rel_path::RelPath;

use super::*;

#[derive(Clone)]
pub(super) struct SymbolScope {
    pub label: SharedString,
    pub(super) tree: WorktreeId,
    entity: gpui::EntityId,
    entry: (ProjectEntryId, u64),
    root: Arc<Path>,
    nested: Arc<[Arc<Path>]>,
    module: Option<ModuleScope>,
    expired: bool,
}

#[derive(Clone)]
struct ModuleScope {
    version: JavaSemanticVersion,
    model: Arc<JavaProjectSnapshot>,
    directory: PathBuf,
    relative: Arc<RelPath>,
    entry: (ProjectEntryId, u64),
}

fn nested_roots(project: &Project, root: &Path, cx: &App) -> Vec<Arc<Path>> {
    let mut nested = project
        .visible_worktrees(cx)
        .filter_map(|tree| {
            let path = tree.read(cx).abs_path();
            (path.as_ref() != root && path.starts_with(root)).then_some(path)
        })
        .collect::<Vec<_>>();
    nested.sort_unstable();
    nested
}

fn directory(
    project: &Project,
    tree: &Worktree,
    path: &RelPath,
    cx: &App,
) -> Option<(ProjectEntryId, u64)> {
    let target = ProjectPath {
        worktree_id: tree.id(),
        path: path.into(),
    };
    if !project::symbol_index::can_navigate_directory(project, &target, cx) {
        return None;
    }
    let entry = tree.entry_for_path(path)?;
    Some((entry.id, entry.inode))
}

impl SymbolScope {
    fn available(project: &Project, cx: &App) -> (Vec<Self>, Vec<Self>) {
        let mut roots = Vec::new();
        let mut modules = Vec::new();
        if !project.is_local() {
            return (roots, modules);
        }
        for handle in project.visible_worktrees(cx) {
            let tree = handle.read(cx);
            let Some(entry) = directory(project, tree, RelPath::empty(), cx) else {
                continue;
            };
            let name = tree.root_name_str();
            if !tree.is_local() || name.chars().any(char::is_control) {
                continue;
            }
            let root = tree.abs_path();
            let scope = Self {
                label: if name.is_empty() {
                    ui::t("Root {id}")
                        .replace("{id}", &tree.id().to_string())
                        .into()
                } else {
                    name.to_owned().into()
                },
                tree: tree.id(),
                entity: handle.entity_id(),
                entry,
                nested: nested_roots(project, &root, cx).into(),
                root,
                module: None,
                expired: false,
            };
            roots.push(scope);
        }
        let mut counts = collections::HashMap::<SharedString, usize>::default();
        for root in &roots {
            *counts.entry(root.label.clone()).or_default() += 1;
        }
        for root in &mut roots {
            if counts.get(&root.label).is_some_and(|count| *count > 1) {
                root.label = format!("{} #{}", root.label, root.tree).into();
            }
            let JavaSemanticState::Ready(version) = project.java_semantic_state(root.tree, None)
            else {
                continue;
            };
            let Some(model) = project
                .java_project(root.tree)
                .and_then(|state| state.snapshot())
            else {
                continue;
            };
            let Some(handle) = project.worktree_for_id(root.tree, cx) else {
                continue;
            };
            let tree = handle.read(cx);
            for module in model.modules() {
                let Ok(relative) = module.directory.strip_prefix(&root.root) else {
                    continue;
                };
                let Ok(relative) = RelPath::new(relative, project.path_style(cx)) else {
                    continue;
                };
                let Some(entry) = directory(project, tree, &relative, cx) else {
                    continue;
                };
                if module.kind == JavaProjectKind::Container
                    || root
                        .nested
                        .iter()
                        .any(|path| module.directory.starts_with(path))
                    || !module.roots.iter().any(|source| {
                        !root.nested.iter().any(|path| source.path.starts_with(path))
                            && source
                                .path
                                .strip_prefix(&root.root)
                                .ok()
                                .and_then(|relative| {
                                    RelPath::new(relative, project.path_style(cx)).ok()
                                })
                                .is_some_and(|relative| {
                                    directory(project, tree, &relative, cx).is_some()
                                })
                            && model.source_ownership(&source.path).is_some_and(
                                |(owner, source)| {
                                    owner.directory == module.directory
                                        && source.is_some_and(|source| source.generated.is_none())
                                },
                            )
                    })
                {
                    continue;
                }
                let name = module
                    .name
                    .as_deref()
                    .filter(|name| !name.trim().is_empty())
                    .or_else(|| relative.file_name())
                    .unwrap_or(&root.label);
                if name.chars().any(char::is_control)
                    || relative.as_unix_str().chars().any(char::is_control)
                {
                    continue;
                }
                let location = if relative.is_empty() {
                    root.label.to_string()
                } else {
                    format!("{}/{}", root.label, relative.as_unix_str())
                };
                modules.push(Self {
                    label: format!("{name} · {location}").into(),
                    module: Some(ModuleScope {
                        version,
                        model: model.clone(),
                        directory: module.directory.clone(),
                        relative: relative.into_arc(),
                        entry,
                    }),
                    ..root.clone()
                });
            }
        }
        (roots, modules)
    }

    pub(super) fn current(&self, project: &Project, cx: &App) -> bool {
        if self.expired {
            return false;
        }
        let Some(handle) = project.worktree_for_id(self.tree, cx) else {
            return false;
        };
        let tree = handle.read(cx);
        if !project.is_local()
            || !tree.is_local()
            || !tree.is_visible()
            || self.entity != handle.entity_id()
            || self.root != tree.abs_path()
            || directory(project, tree, RelPath::empty(), cx) != Some(self.entry)
            || nested_roots(project, &self.root, cx).as_slice() != self.nested.as_ref()
        {
            return false;
        }
        self.module.as_ref().is_none_or(|module| {
            directory(project, tree, &module.relative, cx) == Some(module.entry)
                && project.java_semantic_state(self.tree, None)
                    == JavaSemanticState::Ready(module.version)
                && project
                    .java_project(self.tree)
                    .and_then(|state| state.snapshot())
                    .is_some_and(|model| Arc::ptr_eq(model, &module.model))
        })
    }

    pub(super) fn contains(&self, path: &ProjectPath) -> bool {
        if self.tree != path.worktree_id {
            return false;
        }
        if self.module.is_none() && self.nested.is_empty() {
            return true;
        }
        let absolute = self.root.join(path.path.as_std_path());
        if self.nested.iter().any(|root| absolute.starts_with(root)) {
            return false;
        }
        self.module.as_ref().is_none_or(|module| {
            // Directory containment alone cannot distinguish shared, generated
            // and nested module sources.
            module
                .model
                .source_ownership(&absolute)
                .is_some_and(|(owner, source)| {
                    owner.directory == module.directory
                        && source.is_some_and(|source| source.generated.is_none())
                })
        })
    }

    pub(super) fn accepts(&self, symbol: &Symbol) -> bool {
        matches!(&symbol.path, SymbolLocation::InProject(path) if self.contains(path))
    }

    fn same_selection(&self, other: &Self) -> bool {
        self.entity == other.entity
            && self.entry == other.entry
            && self
                .module
                .as_ref()
                .map(|module| (&module.directory, module.version))
                == other
                    .module
                    .as_ref()
                    .map(|module| (&module.directory, module.version))
    }
}

impl Tab {
    pub(super) fn has_symbol_scope(self) -> bool {
        matches!(self, Tab::Classes | Tab::Symbols)
    }
}

impl SearchEverywhere {
    pub(super) fn scope(&self) -> Option<&SymbolScope> {
        self.filters
            .symbol_scope
            .as_ref()
            .filter(|_| self.tab.has_symbol_scope())
    }

    pub(super) fn include_external(&self) -> bool {
        self.scope().is_none() && self.filters.include_external
    }

    pub(super) fn symbol_progress(&self, cx: &App) -> project::symbol_index::IndexProgress {
        let index = self.index.read(cx);
        match self.scope() {
            Some(scope) => index
                .root_progress(scope.tree)
                .map(|root| root.progress)
                .unwrap_or_default(),
            None => index.progress(),
        }
    }

    pub(super) fn scope_current(&self, cx: &App) -> bool {
        self.scope()
            .is_none_or(|scope| scope.current(self.project.read(cx), cx))
    }

    pub(super) fn check_scope(&mut self, cx: &mut Context<Self>) -> bool {
        if self.scope_current(cx) {
            return true;
        }
        if let Some(scope) = self.filters.symbol_scope.as_mut() {
            if scope.expired && self.error.is_some() {
                return false;
            }
            scope.expired = true;
        }
        self.search = Session::default();
        self.hits.clear();
        self.selected = 0;
        self.preview_task.take();
        if let Some(preview) = &self.preview {
            preview.clear(cx);
        }
        self.error = Some(ui::t("This search scope is no longer available.").into());
        cx.notify();
        false
    }

    pub(super) fn choose_scope(
        &mut self,
        scope: Option<SymbolScope>,
        everywhere: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.tab.has_symbol_scope() {
            self.filters.symbol_scope = scope;
        }
        if self.scope().is_none() {
            self.filters.include_external = everywhere;
        }
        let include = self.include_external();
        self.index
            .update(cx, |index, cx| index.include_ignored(include, cx));
        self.refresh(window, cx);
        window.focus(&self.focus_handle(cx), cx);
    }

    pub(super) fn scope_options(
        picker: &Entity<Self>,
        window: &mut Window,
        cx: &mut App,
    ) -> Entity<ContextMenu> {
        let this = picker.read(cx);
        let (roots, modules) = SymbolScope::available(this.project.read(cx), cx);
        let current = this.scope().filter(|_| this.scope_current(cx)).cloned();
        let project = this.scope().is_none() && !this.include_external();
        let external = this.include_external();
        let request = this.search.cancelled.clone();
        let picker = picker.downgrade();
        ContextMenu::build(window, cx, move |mut menu, _, _| {
            let option = |menu: ContextMenu,
                          label: SharedString,
                          selected,
                          scope: Option<SymbolScope>,
                          everywhere| {
                let picker = picker.clone();
                let request = request.clone();
                menu.toggleable_entry(
                    label,
                    selected,
                    IconPosition::Start,
                    None,
                    move |window, cx| {
                        picker
                            .update(cx, |this, cx| {
                                if this.tab.has_symbol_scope()
                                    && Arc::ptr_eq(&request, &this.search.cancelled)
                                {
                                    this.choose_scope(scope.clone(), everywhere, window, cx);
                                }
                            })
                            .log_err();
                    },
                )
            };
            menu = option(menu, ui::t("Project").into(), project, None, false);
            menu = option(menu, ui::t("All Places").into(), external, None, true);
            for (heading, scopes) in [(ui::t("Project Roots"), roots), (ui::t("Modules"), modules)]
            {
                if !scopes.is_empty() {
                    menu = menu.separator().header(heading);
                    for scope in scopes {
                        let selected = current
                            .as_ref()
                            .is_some_and(|current| current.same_selection(&scope));
                        menu = option(menu, scope.label.clone(), selected, Some(scope), false);
                    }
                }
            }
            menu
        })
    }
}

#[cfg(test)]
#[gpui::test]
async fn module_scope_checks_nested_settings_before_entry_flags_change(
    cx: &mut gpui::TestAppContext,
) {
    use settings::{LocalSettingsKind, LocalSettingsPath, SettingsStore};
    use util::{path, rel_path::rel_path};

    let state = crate::file_finder_tests::init_test(cx);
    state
        .fs
        .as_fake()
        .insert_tree(
            path!("/root"),
            serde_json::json!({
                "modules":{"payments":{"src":{"Bill.java":"class Bill {}"}}}
            }),
        )
        .await;
    let project = Project::test(state.fs.clone(), [path!("/root").as_ref()], cx).await;
    let tree = project.read_with(cx, |project, cx| {
        project.visible_worktrees(cx).next().expect("directory")
    });
    let path = rel_path("modules/payments");
    for key in ["private_files", "file_scan_exclusions"] {
        cx.update(|cx| {
            let id = tree.read(cx).id();
            cx.update_global::<SettingsStore, _>(|store, cx| {
                store
                    .set_local_settings(
                        id,
                        LocalSettingsPath::InWorktree(rel_path("modules").into()),
                        LocalSettingsKind::Settings,
                        Some(&serde_json::json!({(key): ["**/payments"]}).to_string()),
                        cx,
                    )
                    .expect("nested policy");
            });
            let target = ProjectPath {
                worktree_id: id,
                path: path.into(),
            };
            assert!(!project::symbol_index::can_navigate_directory(
                project.read(cx),
                &target,
                cx
            ));
            assert!(
                directory(project.read(cx), tree.read(cx), path, cx).is_none(),
                "{key} exposed a hidden module name"
            );
        });
    }
}
