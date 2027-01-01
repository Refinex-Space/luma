use crate::{
    Copy, CopyAndTrim, CopyPermalinkToLine, Cut, DisplayPoint, DisplaySnapshot, Editor,
    EvaluateSelectedText, FindAllReferences, GoToDeclaration, GoToDefinition, GoToImplementation,
    GoToTypeDefinition, Paste, Rename, RevealInFileManager, RunToCursor, SelectMode,
    SelectionEffects, SelectionExt, ToDisplayPoint, ToggleCodeActions,
    actions::{
        FindUsages, Format, FormatSelections, OpenInspections, Refactor, ShowSubtypes,
        ShowSupertypes,
    },
    selections_collection::SelectionsCollection,
};
use gpui::prelude::FluentBuilder;
use gpui::{Context, DismissEvent, Entity, Focusable as _, Pixels, Point, Subscription, Window};
use project::DisableAiSettings;
use std::{ops::Range, rc::Rc};
use text::PointUtf16;
use workspace::OpenInTerminal;
use zed_actions::agent::AddSelectionToThread;
use zed_actions::preview::{
    markdown::OpenPreview as OpenMarkdownPreview, svg::OpenPreview as OpenSvgPreview,
};

pub struct MavenMenu(
    pub fn(ui::ContextMenu, &std::path::Path, &mut Window, &mut gpui::App) -> ui::ContextMenu,
);

impl gpui::Global for MavenMenu {}

impl MavenMenu {
    pub fn append(
        menu: ui::ContextMenu,
        pom: std::path::PathBuf,
        cx: &gpui::App,
    ) -> ui::ContextMenu {
        let Some(&Self(build)) = cx.try_global::<Self>() else {
            return menu;
        };
        menu.submenu_with_colored_icon(
            "Maven",
            ui::IconName::Maven,
            ui::Color::Accent,
            move |menu, window, cx| build(menu, &pom, window, cx),
        )
    }
}

#[derive(Debug)]
pub enum MenuPosition {
    /// When the editor is scrolled, the context menu stays on the exact
    /// same position on the screen, never disappearing.
    PinnedToScreen(Point<Pixels>),
    /// When the editor is scrolled, the context menu follows the position it is associated with.
    /// Disappears when the position is no longer visible.
    PinnedToEditor {
        source: multi_buffer::Anchor,
        offset: Point<Pixels>,
    },
}

pub struct MouseContextMenu {
    pub(crate) position: MenuPosition,
    pub(crate) context_menu: Entity<ui::ContextMenu>,
    _dismiss_subscription: Subscription,
    _cursor_move_subscription: Subscription,
}

impl std::fmt::Debug for MouseContextMenu {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MouseContextMenu")
            .field("position", &self.position)
            .field("context_menu", &self.context_menu)
            .finish()
    }
}

impl MouseContextMenu {
    pub(crate) fn pinned_to_editor(
        editor: &mut Editor,
        source: multi_buffer::Anchor,
        position: Point<Pixels>,
        context_menu: Entity<ui::ContextMenu>,
        window: &mut Window,
        cx: &mut Context<Editor>,
    ) -> Option<Self> {
        let editor_snapshot = editor.snapshot(window, cx);
        let content_origin = editor.last_bounds?.origin
            + Point {
                x: editor.gutter_dimensions.width,
                y: Pixels::ZERO,
            };
        let source_position = editor.to_pixel_point(source, &editor_snapshot, window, cx)?;
        let menu_position = MenuPosition::PinnedToEditor {
            source,
            offset: position - (source_position + content_origin),
        };
        Some(MouseContextMenu::new(
            editor,
            menu_position,
            context_menu,
            window,
            cx,
        ))
    }

    pub(crate) fn new(
        editor: &Editor,
        position: MenuPosition,
        context_menu: Entity<ui::ContextMenu>,
        window: &mut Window,
        cx: &mut Context<Editor>,
    ) -> Self {
        let context_menu_focus = context_menu.focus_handle(cx);

        // Since `ContextMenu` is rendered in a deferred fashion its focus
        // handle is not linked to the Editor's until after the deferred draw
        // callback runs.
        // We need to wait for that to happen before focusing it, so that
        // calling `contains_focused` on the editor's focus handle returns
        // `true` when the `ContextMenu` is focused.
        let focus_handle = context_menu_focus.clone();
        let source = window.focused(cx);
        let menu_id = context_menu.entity_id();
        cx.on_next_frame(window, move |_, window, cx| {
            cx.on_next_frame(window, move |editor, window, cx| {
                if editor
                    .mouse_context_menu
                    .as_ref()
                    .is_some_and(|menu| menu.context_menu.entity_id() == menu_id)
                    && window.focused(cx) == source
                    && focus_handle.is_rendered(window)
                {
                    window.focus(&focus_handle, cx);
                }
            });
        });

        let _dismiss_subscription = cx.subscribe_in(&context_menu, window, {
            let context_menu_focus = context_menu_focus.clone();
            move |editor, _, _event: &DismissEvent, window, cx| {
                editor.mouse_context_menu.take();
                if context_menu_focus.contains_focused(window, cx) {
                    window.focus(&editor.focus_handle(cx), cx);
                }
            }
        });

        let selection_init = *editor.selections.newest_anchor();

        let _cursor_move_subscription = cx.subscribe_in(
            &cx.entity(),
            window,
            move |editor, _, event: &crate::EditorEvent, window, cx| {
                let crate::EditorEvent::SelectionsChanged { local: true } = event else {
                    return;
                };
                let display_snapshot = &editor
                    .display_map
                    .update(cx, |display_map, cx| display_map.snapshot(cx));
                let selection_init_range = selection_init.display_range(display_snapshot);
                let selection_now_range = editor
                    .selections
                    .newest_anchor()
                    .display_range(display_snapshot);
                if selection_now_range == selection_init_range {
                    return;
                }
                editor.mouse_context_menu.take();
                if context_menu_focus.contains_focused(window, cx) {
                    window.focus(&editor.focus_handle(cx), cx);
                }
            },
        );

        Self {
            position,
            context_menu,
            _dismiss_subscription,
            _cursor_move_subscription,
        }
    }
}

fn display_ranges<'a>(
    display_map: &'a DisplaySnapshot,
    selections: &'a SelectionsCollection,
) -> impl Iterator<Item = Range<DisplayPoint>> + 'a {
    let pending = selections.pending_anchor();
    selections
        .disjoint_anchors()
        .iter()
        .chain(pending)
        .map(move |s| s.start.to_display_point(display_map)..s.end.to_display_point(display_map))
}

pub fn deploy_context_menu(
    editor: &mut Editor,
    position: Option<Point<Pixels>>,
    point: DisplayPoint,
    window: &mut Window,
    cx: &mut Context<Editor>,
) {
    if !editor.is_focused(window) {
        window.focus(&editor.focus_handle(cx), cx);
    }

    let display_map = editor.display_snapshot(cx);
    let source_anchor = display_map.display_point_to_anchor(point, text::Bias::Right);
    let context_menu = if let Some(custom) = editor.custom_context_menu.take() {
        let menu = custom(editor, point, window, cx);
        editor.custom_context_menu = Some(custom);
        let Some(menu) = menu else {
            return;
        };
        menu
    } else if (editor.markdown_writing_surface || editor.project.is_none())
        && editor.can_use_markdown_tools(cx)
    {
        if !display_ranges(&display_map, &editor.selections).any(|range| range.contains(&point)) {
            editor.change_selections(SelectionEffects::no_scroll(), window, cx, |selections| {
                selections.select_anchor_ranges([source_anchor..source_anchor]);
            });
        }
        editor.markdown_context_menu(window, cx)
    } else {
        // Don't show context menu for inline editors (only applies to default menu)
        if !editor.mode().is_full() {
            return;
        }

        // Don't show the context menu if there isn't a project associated with this editor
        if editor.project.is_none() {
            return;
        }

        let snapshot = editor.snapshot(window, cx);
        let display_map = editor.display_snapshot(cx);
        let buffer = snapshot.buffer_snapshot();
        let anchor = buffer.anchor_before(point.to_point(&display_map));
        if !display_ranges(&display_map, &editor.selections).any(|r| r.contains(&point)) {
            // Move the cursor to the clicked location so that dispatched actions make sense
            editor.change_selections(SelectionEffects::no_scroll(), window, cx, |s| {
                s.clear_disjoint();
                s.set_pending_anchor_range(anchor..anchor, SelectMode::Character);
            });
        }

        editor.build_editor_menu(anchor, None, window, cx)
    };

    editor.mouse_context_menu = match position {
        Some(position) => MouseContextMenu::pinned_to_editor(
            editor,
            source_anchor,
            position,
            context_menu,
            window,
            cx,
        ),
        None => {
            let character_size = editor.character_dimensions(window, cx);
            let menu_position = MenuPosition::PinnedToEditor {
                source: source_anchor,
                offset: gpui::point(character_size.em_width, character_size.line_height),
            };
            Some(MouseContextMenu::new(
                editor,
                menu_position,
                context_menu,
                window,
                cx,
            ))
        }
    };
    cx.notify();
}

type DispatchFromSource = Rc<dyn Fn(Box<dyn gpui::Action>, &mut Window, &mut gpui::App)>;

struct RenderedDocument {
    target: markdown::MarkdownMenuTarget,
    dispatch: DispatchFromSource,
}

impl Editor {
    /// Translate a right click in a writing excerpt back into its document buffer.
    pub fn markdown_context_range(
        &self,
        position: Point<Pixels>,
        cx: &mut gpui::App,
    ) -> Option<Range<usize>> {
        if !self.last_bounds.as_ref()?.contains(&position) {
            return None;
        }
        let point = self
            .last_position_map
            .as_ref()?
            .point_for_position(position)
            .nearest_valid;
        let display = self.display_snapshot(cx);
        let offset = point.to_offset(&display, text::Bias::Left);
        let selection = self
            .selections
            .newest::<multi_buffer::MultiBufferOffset>(&display)
            .range();
        let range = if selection.contains(&offset) {
            selection
        } else {
            offset..offset
        };
        let (_, range) = display.buffer_snapshot().range_to_buffer_range(range)?;
        Some(range)
    }

    pub fn rendered_markdown_menu(
        &mut self,
        target: markdown::MarkdownMenuTarget,
        dispatch: impl Fn(Box<dyn gpui::Action>, &mut Window, &mut gpui::App) + 'static,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<ui::ContextMenu> {
        let selection = multi_buffer::MultiBufferOffset(target.range.start)
            ..multi_buffer::MultiBufferOffset(target.range.end);
        self.change_selections(SelectionEffects::no_scroll(), window, cx, |selections| {
            selections.select_ranges([selection])
        });
        let anchor = self.selections.newest_anchor().head();
        self.build_editor_menu(
            anchor,
            Some(RenderedDocument {
                target,
                dispatch: Rc::new(dispatch),
            }),
            window,
            cx,
        )
    }

    fn build_editor_menu(
        &self,
        anchor: multi_buffer::Anchor,
        rendered: Option<RenderedDocument>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<ui::ContextMenu> {
        let focus = window.focused(cx);
        let has_reveal_target = self.target_file(cx).is_some();
        let display = self.display_snapshot(cx);
        let buffer = display.buffer_snapshot();
        let has_selections = self
            .selections
            .all::<PointUtf16>(&display)
            .into_iter()
            .any(|s| !s.is_empty());
        let has_git_repo = buffer
            .anchor_to_buffer_anchor(anchor)
            .is_some_and(|(anchor, _)| {
                self.project.as_ref().is_some_and(|project| {
                    project
                        .read(cx)
                        .git_store()
                        .read(cx)
                        .repository_and_path_for_buffer_id(anchor.buffer_id, cx)
                        .is_some()
                })
            });
        let evaluate_selection = window.is_action_available(&EvaluateSelectedText, cx);
        let run_to_cursor = window.is_action_available(&RunToCursor, cx);
        let format_selections = window.is_action_available(&FormatSelections, cx)
            || (rendered.is_some() && has_selections);
        let singleton = self.buffer.read(cx).as_singleton();
        let disable_ai = DisableAiSettings::is_ai_disabled_for_buffer(singleton.as_ref(), cx);
        let is_java = singleton.as_ref().is_some_and(|buffer| {
            (buffer.read(cx).file().is_some() || self.contains_java_class(cx))
                && buffer
                    .read(cx)
                    .language()
                    .is_some_and(|language| language.name() == "Java")
        });
        let origins = rendered.is_none()
            && window.is_action_available(&crate::actions::TraceSymbolOrigins, cx)
            && singleton
                .as_ref()
                .and_then(|buffer| buffer.read(cx).language())
                .is_some_and(|language| {
                    matches!(
                        language.name().as_ref(),
                        "Rust" | "Java" | "TypeScript" | "TSX" | "JavaScript"
                    )
                });
        let value_flow = rendered.is_none()
            && window.is_action_available(&crate::actions::ShowValueSources, cx)
            && singleton
                .as_ref()
                .and_then(|buffer| buffer.read(cx).language())
                .is_some_and(|language| {
                    language.grammar().is_some()
                        && matches!(
                            language.name().as_ref(),
                            "Java" | "Rust" | "TypeScript" | "TSX"
                        )
                });
        let related =
            rendered.is_none() && window.is_action_available(&crate::actions::GoToRelated, cx);
        let local_history = window.is_action_available(&crate::actions::ShowLocalHistory, cx);
        let analyze_impact =
            is_java && window.is_action_available(&crate::actions::AnalyzeSymbolImpact, cx);
        let gradle_file = rendered.is_none()
            && window.is_action_available(&crate::actions::ShowGradleProjects, cx)
            && singleton.as_ref().is_some_and(|buffer| {
                buffer.read(cx).file().is_some_and(|file| {
                    let name = file.file_name(cx);
                    name.ends_with(".gradle")
                        || name.ends_with(".gradle.kts")
                        || name.ends_with(".versions.toml")
                        || matches!(name, "gradle.properties" | "gradle-wrapper.properties")
                })
            });
        let persistence_file = rendered.is_none()
            && window.is_action_available(&crate::actions::ShowPersistence, cx)
            && singleton.as_ref().is_some_and(|buffer| {
                buffer.read(cx).file().is_some_and(|file| {
                    let ext = std::path::Path::new(file.file_name(cx)).extension();
                    ext.is_some_and(|value| value == "xml" || value == "java")
                })
            });
        let spring_file = singleton
            .as_ref()
            .and_then(|buffer| buffer.read(cx).file())
            .filter(|file| {
                let path = std::path::Path::new(file.file_name(cx));
                // @PropertySource can point at a properties file with a custom name.
                rendered.is_none()
                    && (is_java
                        || project::spring::is_configuration_file(path)
                        || path
                            .extension()
                            .is_some_and(|extension| extension == "properties"))
                    && self.project().is_some_and(|project| {
                        project
                            .read(cx)
                            .spring_project(file.worktree_id(cx))
                            .is_some_and(|spring| !spring.modules.is_empty())
                    })
            });
        let is_spring = spring_file.is_some();
        let show_spring_configuration =
            spring_file.is_some_and(|file| file.is_local() && !file.is_private());
        let is_markdown = singleton
            .as_ref()
            .and_then(|buffer| buffer.read(cx).language())
            .is_some_and(|language| language.name() == "Markdown");
        let is_svg = singleton
            .as_ref()
            .and_then(|buffer| buffer.read(cx).file())
            .is_some_and(|file| {
                std::path::Path::new(file.file_name(cx))
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("svg"))
            });
        let editor = cx.weak_entity();
        let read_only = self.read_only(cx);
        let check = self.capture_action_check(editor.clone(), cx);
        let code_action_reason = self
            .action_availability(&ToggleCodeActions::default(), cx)
            .reason();
        let source_focus = self.focus_handle(cx);
        ui::ContextMenu::build(window, cx, |mut menu, _, cx| {
            let menu_id = cx.entity_id();
            let source_editor = editor.clone();
            if rendered.is_none() {
                menu = menu.on_blur_subscription(Subscription::new(|| {}));
            }
            if self.can_use_markdown_tools(cx) {
                menu = self.markdown_submenus(menu, editor.clone(), cx).separator();
            }
            let dispatch = rendered.as_ref().map(|document| document.dispatch.clone());
            let action = move |menu: ui::ContextMenu,
                               label: &'static str,
                               action: Box<dyn gpui::Action>,
                               disabled: bool| {
                if let Some(dispatch) = &dispatch {
                    let dispatch = dispatch.clone();
                    menu.item(
                        ui::ContextMenuEntry::new(label)
                            .action(action.boxed_clone())
                            .disabled(disabled)
                            .handler(move |window, cx| dispatch(action.boxed_clone(), window, cx)),
                    )
                } else {
                    let reason = if action.as_any().is::<ToggleCodeActions>() {
                        code_action_reason
                    } else if disabled
                        && read_only
                        && (action.as_any().is::<Format>()
                            || action.as_any().is::<FormatSelections>()
                            || action.as_any().is::<Rename>()
                            || action.as_any().is::<Cut>()
                            || action.as_any().is::<Paste>())
                    {
                        Some(ui::t("This tab is read-only"))
                    } else {
                        None
                    };
                    let check = check.clone();
                    let focus = source_focus.clone();
                    let editor = source_editor.clone();
                    menu.item(
                        ui::ContextMenuEntry::new(label)
                            .handler_for_action(action.boxed_clone(), move |window, cx| {
                                if editor.upgrade().is_some_and(|editor| {
                                    editor.read(cx).mouse_context_menu.as_ref().is_some_and(
                                        |menu| menu.context_menu.entity_id() == menu_id,
                                    )
                                }) {
                                    Editor::dispatch_checked_action(
                                        &check, &focus, &*action, window, cx,
                                    );
                                }
                            })
                            .disabled(disabled)
                            .when_some(reason, |entry, reason| entry.disabled_with_reason(reason)),
                    )
                }
            };
            // Preserve the IDE commands, but keep the first screen of a Markdown
            // menu available for text formatting and clipboard operations.
            let document_menu = is_markdown || rendered.is_some();
            let mut secondary = Vec::new();
            let mut source_action = |menu, label, command: Box<dyn gpui::Action>, disabled| {
                if document_menu {
                    secondary.push((label, command, disabled));
                    menu
                } else {
                    action(menu, label, command, disabled)
                }
            };
            if run_to_cursor {
                menu = action(menu, ui::t("Run to Cursor"), Box::new(RunToCursor), false);
            }
            if evaluate_selection && has_selections {
                menu = action(
                    menu,
                    ui::t("Evaluate Selection"),
                    Box::new(EvaluateSelectedText),
                    false,
                );
            }
            if run_to_cursor || (evaluate_selection && has_selections) {
                menu = menu.separator();
            }
            menu = action(
                menu,
                ui::t("Go to Definition"),
                Box::new(GoToDefinition::default()),
                false,
            );
            menu = source_action(
                menu,
                ui::t("Go to Declaration"),
                Box::new(GoToDeclaration::default()),
                false,
            );
            menu = source_action(
                menu,
                ui::t("Go to Type Definition"),
                Box::new(GoToTypeDefinition::default()),
                false,
            );
            menu = source_action(
                menu,
                ui::t("Go to Implementation"),
                Box::new(GoToImplementation::default()),
                false,
            );
            if related {
                menu = source_action(
                    menu,
                    ui::t("Go to Related Symbol"),
                    Box::new(crate::actions::GoToRelated),
                    false,
                );
            }
            if is_java {
                menu = source_action(
                    menu,
                    ui::t("Go to Super Method or Class"),
                    Box::new(crate::actions::GoToSuper),
                    false,
                );
            }
            menu = source_action(
                menu,
                ui::t("Find All References"),
                Box::new(FindAllReferences::default()),
                false,
            );
            if value_flow {
                menu = source_action(
                    menu,
                    ui::t("Value Sources"),
                    Box::new(crate::actions::ShowValueSources),
                    false,
                );
                menu = source_action(
                    menu,
                    ui::t("Value Uses"),
                    Box::new(crate::actions::ShowValueSinks),
                    false,
                );
            }
            if origins {
                menu = source_action(
                    menu,
                    ui::t("Trace Symbol Origins"),
                    Box::new(crate::actions::TraceSymbolOrigins),
                    false,
                );
            }
            if rendered.is_none()
                && !read_only
                && let Some(file) = singleton.as_ref().and_then(|buffer| buffer.read(cx).file())
                && file.file_name(cx) == "pom.xml"
                && file.is_local()
                && !file.is_private()
                && let Some(project) = self.project().map(|project| project.read(cx))
                && project.is_local()
                && !project.is_shared()
                && let Some(path) =
                    project.absolute_path(&project::ProjectPath::from_file(file.as_ref(), cx), cx)
            {
                menu = MavenMenu::append(menu, path, cx);
            }
            if gradle_file {
                menu = action(
                    menu,
                    ui::t("Gradle Projects"),
                    Box::new(crate::actions::ShowGradleProjects),
                    false,
                );
            }
            if persistence_file {
                menu = action(
                    menu,
                    ui::t("Go to Persistence Mapping"),
                    Box::new(crate::actions::GoToPersistenceMapping),
                    false,
                );
                menu = action(
                    menu,
                    ui::t("Java Persistence"),
                    Box::new(crate::actions::ShowPersistence),
                    false,
                );
            }
            if is_java && rendered.is_none() {
                menu = action(menu, ui::t("Find Java Usages"), Box::new(FindUsages), false);
                if analyze_impact {
                    menu = action(
                        menu,
                        ui::t("Analyze Impact and Related Tests"),
                        Box::new(crate::actions::AnalyzeSymbolImpact),
                        false,
                    );
                }
                menu = action(
                    menu,
                    ui::t("Java Refactoring"),
                    Box::new(Refactor),
                    read_only,
                );
                menu = action(
                    menu,
                    ui::t("Java Inspections"),
                    Box::new(OpenInspections),
                    false,
                );
                menu = action(
                    menu,
                    ui::t("Java Annotation Processing"),
                    Box::new(crate::actions::ShowAnnotationProcessing),
                    false,
                );
                menu = action(
                    menu,
                    ui::t("JVM Intelligence"),
                    Box::new(crate::actions::ShowJvmIntelligence),
                    false,
                );
                menu = action(
                    menu,
                    ui::t("Show Supertypes"),
                    Box::new(ShowSupertypes),
                    false,
                );
                menu = action(menu, ui::t("Show Subtypes"), Box::new(ShowSubtypes), false);
                menu = action(
                    menu,
                    ui::t("Method Hierarchy"),
                    Box::new(crate::actions::ShowMethodHierarchy),
                    false,
                );
                if is_spring {
                    menu = action(
                        menu.separator(),
                        ui::t("Spring Beans"),
                        Box::new(crate::actions::ShowSpringBeans),
                        false,
                    );
                    menu = action(
                        menu,
                        ui::t("Spring Bean Graph"),
                        Box::new(crate::actions::ShowSpringBeanGraph),
                        false,
                    );
                    menu = action(
                        menu,
                        ui::t("REST Endpoint Explorer"),
                        Box::new(crate::actions::ShowSpringEndpoints),
                        false,
                    );
                    menu = action(
                        menu,
                        ui::t("Go to Spring Bean"),
                        Box::new(crate::actions::GoToSpringBean),
                        false,
                    );
                    menu = action(
                        menu,
                        ui::t("Find Spring Injections"),
                        Box::new(crate::actions::FindSpringInjections),
                        false,
                    );
                }
            }
            if show_spring_configuration {
                menu = action(
                    if is_java { menu } else { menu.separator() },
                    ui::t("Spring Configuration"),
                    Box::new(crate::actions::ShowSpringConfiguration),
                    false,
                );

                menu = action(
                    menu,
                    ui::t("Microservices Explorer"),
                    Box::new(crate::actions::ShowMicroservices),
                    false,
                );
            }
            menu = source_action(
                menu,
                ui::t("Show Incoming Calls"),
                Box::new(zed_actions::ShowIncomingCalls),
                false,
            );
            menu = source_action(
                menu,
                ui::t("Show Outgoing Calls"),
                Box::new(zed_actions::ShowOutgoingCalls),
                false,
            );
            menu = source_action(
                if document_menu {
                    menu
                } else {
                    menu.separator()
                },
                ui::t("Rename Symbol"),
                Box::new(Rename),
                read_only,
            );
            menu = action(menu, ui::t("Format Buffer"), Box::new(Format), read_only);
            if format_selections {
                menu = action(
                    menu,
                    ui::t("Format Selections"),
                    Box::new(FormatSelections),
                    read_only,
                );
            }
            menu = source_action(
                menu,
                ui::t("Show Code Actions"),
                Box::new(ToggleCodeActions {
                    deployed_from: None,
                    quick_launch: false,
                }),
                false,
            );
            if rendered.is_none()
                && !read_only
                && let Some(file) = singleton.as_ref().and_then(|buffer| buffer.read(cx).file())
                && file.is_local()
                && !file.is_private()
                && let Some(project) = self.project().map(|project| project.read(cx))
                && project.is_local()
                && !project.is_shared()
                && local_history
            {
                menu = action(
                    menu,
                    ui::t("Local History"),
                    Box::new(crate::actions::ShowLocalHistory),
                    false,
                );
            }
            if !disable_ai && has_selections {
                menu = action(
                    menu,
                    ui::t("Add to Agent Thread"),
                    Box::new(AddSelectionToThread),
                    false,
                );
            }
            menu = menu.separator();
            if let Some(document) = &rendered {
                let cut = editor.clone();
                let copy = editor.clone();
                let trim = editor.clone();
                let plain = document.target.plain_text.clone();
                menu = menu
                    .item(
                        ui::ContextMenuEntry::new(ui::t("Cut"))
                            .disabled(read_only)
                            .action(Box::new(Cut))
                            .handler(move |window, cx| {
                                if let Some(editor) = cut.upgrade() {
                                    editor.update(cx, |editor, cx| editor.cut(&Cut, window, cx));
                                }
                            }),
                    )
                    .entry(ui::t("Copy"), Some(Box::new(Copy)), move |window, cx| {
                        if let Some(text) = &plain {
                            cx.write_to_clipboard(gpui::ClipboardItem::new_string(
                                text.to_string(),
                            ));
                        } else if let Some(editor) = copy.upgrade() {
                            editor.update(cx, |editor, cx| editor.copy(&Copy, window, cx));
                        }
                    })
                    .entry(
                        ui::t("Copy and Trim"),
                        Some(Box::new(CopyAndTrim)),
                        move |window, cx| {
                            if let Some(editor) = trim.upgrade() {
                                editor.update(cx, |editor, cx| {
                                    editor.copy_and_trim(&CopyAndTrim, window, cx)
                                });
                            }
                        },
                    )
                    .when_some(document.target.markdown.clone(), |menu, text| {
                        menu.entry(
                            ui::t("Copy as Markdown"),
                            Some(Box::new(markdown::CopyAsMarkdown)),
                            move |_, cx| {
                                cx.write_to_clipboard(gpui::ClipboardItem::new_string(
                                    text.to_string(),
                                ))
                            },
                        )
                    })
                    .when_some(document.target.link.clone(), |menu, url| {
                        menu.entry(ui::t("Copy Link"), None, move |_, cx| {
                            cx.write_to_clipboard(gpui::ClipboardItem::new_string(url.to_string()))
                        })
                    })
                    .item(
                        ui::ContextMenuEntry::new(ui::t("Paste"))
                            .disabled(read_only)
                            .action(Box::new(Paste))
                            .handler(move |window, cx| {
                                if let Some(editor) = editor.upgrade() {
                                    editor
                                        .update(cx, |editor, cx| editor.paste(&Paste, window, cx));
                                }
                            }),
                    );
            } else {
                menu = action(menu, ui::t("Cut"), Box::new(Cut), read_only);
                menu = action(menu, ui::t("Copy"), Box::new(Copy), false);
                menu = action(menu, ui::t("Copy and Trim"), Box::new(CopyAndTrim), false);
                menu = action(menu, ui::t("Paste"), Box::new(Paste), read_only);
                menu = action(
                    menu,
                    ui::t("Paste from History…"),
                    Box::new(crate::PasteFromHistory),
                    read_only,
                );
                menu = action(
                    menu,
                    ui::t("Paste as Plain Text"),
                    Box::new(crate::PastePlainText),
                    read_only,
                );
            }
            menu = action(
                menu.separator(),
                ui::utils::reveal_in_file_manager_label(false),
                Box::new(RevealInFileManager),
                !has_reveal_target,
            );
            if is_markdown && rendered.is_none() {
                menu = menu.action(
                    ui::t("Open Markdown Preview"),
                    Box::new(OpenMarkdownPreview),
                );
            }
            if is_svg {
                menu = menu.action(ui::t("Open SVG Preview"), Box::new(OpenSvgPreview));
            }
            menu = source_action(
                menu,
                ui::t("Open in Terminal"),
                Box::new(OpenInTerminal),
                !has_reveal_target,
            );
            menu = source_action(
                menu,
                ui::t("Copy Permalink to Line"),
                Box::new(CopyPermalinkToLine),
                !has_git_repo,
            );
            menu = source_action(
                menu,
                ui::t("View File History"),
                Box::new(git::FileHistory),
                !has_git_repo,
            );
            if !secondary.is_empty() {
                menu = menu.submenu_with_icon(
                    ui::t("More actions"),
                    ui::IconName::Ellipsis,
                    move |menu, _, _| {
                        secondary
                            .iter()
                            .fold(menu, |menu, (label, command, disabled)| {
                                action(menu, label, command.boxed_clone(), *disabled)
                            })
                    },
                );
            }
            menu.when_some(focus, |menu, focus| menu.context(focus))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        editor_tests::init_test,
        test::{
            editor_lsp_test_context::EditorLspTestContext, editor_test_context::EditorTestContext,
        },
    };
    use indoc::indoc;

    #[gpui::test]
    async fn context_menu_pending_focus_cannot_revive_a_closed_menu(cx: &mut gpui::TestAppContext) {
        init_test(cx, |_| {});
        let mut cx = EditorLspTestContext::new_rust(Default::default(), cx).await;
        cx.set_state("leˇft + right");
        let point = cx.display_point("leˇft + right");
        let dismissed = cx.update_editor(|editor, window, cx| {
            deploy_context_menu(editor, None, point, window, cx);
            let menu = editor.mouse_context_menu.take().expect("opened menu");
            let focus = menu.context_menu.focus_handle(cx);
            window.focus(&editor.focus_handle(cx), cx);
            cx.notify();
            focus
        });
        for _ in 0..3 {
            cx.update(|window, cx| window.simulate_next_frame(cx));
            cx.run_until_parked();
        }
        cx.editor(|editor, window, cx| {
            assert!(!dismissed.is_focused(window));
            assert!(editor.focus_handle(cx).is_focused(window));
        });
    }

    #[gpui::test]
    async fn context_menu_shortcut_rechecks_the_original_text(cx: &mut gpui::TestAppContext) {
        init_test(cx, |_| {});
        let mut cx = EditorLspTestContext::new_rust(Default::default(), cx).await;
        for replace in [false, true] {
            cx.set_state("«alphaˇ»");
            let point = cx.display_point("alˇpha");
            let menu = cx.update_editor(|editor, window, cx| {
                deploy_context_menu(editor, None, point, window, cx);
                editor
                    .mouse_context_menu
                    .as_ref()
                    .expect("opened menu")
                    .context_menu
                    .clone()
            });
            cx.run_until_parked();
            if replace {
                cx.set_state("«omegaˇ»");
            }
            menu.update_in(&mut cx.cx.cx, |menu, window, cx| {
                menu.on_action_dispatch(&Cut, window, cx);
            });
            cx.run_until_parked();
            cx.executor()
                .advance_clock(std::time::Duration::from_millis(100));
            cx.run_until_parked();
            assert_eq!(cx.buffer_text(), if replace { "omega" } else { "" });
        }
    }

    #[gpui::test]
    async fn context_menu_describes_a_read_only_code_action(cx: &mut gpui::TestAppContext) {
        init_test(cx, |_| {});
        let mut cx = EditorLspTestContext::new_rust(Default::default(), cx).await;
        cx.set_state("leˇft + right");
        let point = cx.display_point("leˇft + right");
        cx.simulate_resize(gpui::size(gpui::px(1600.), gpui::px(1800.)));
        cx.simulate_accessibility_activation();
        cx.update_editor(|editor, window, cx| {
            editor.set_read_only(true);
            deploy_context_menu(editor, None, point, window, cx);
        });
        for _ in 0..3 {
            cx.update(|window, cx| window.simulate_next_frame(cx));
            cx.run_until_parked();
        }
        cx.update(|window, cx| {
            window.draw(cx).clear(cx);
            let tree = window.debug_a11y_tree_json().expect("accessibility tree");
            let tree: serde_json::Value = serde_json::from_str(&tree).expect("tree");
            let action = tree["nodes"]
                .as_object()
                .expect("nodes")
                .values()
                .find(|node| {
                    node["aria"]["role"] == "MenuItem"
                        && node["aria"]["label"] == ui::t("Show Code Actions")
                })
                .expect("code action menu entry");
            assert_eq!(
                action["aria"]["description"],
                ui::t("This tab is read-only")
            );
        });
    }

    #[gpui::test]
    async fn test_mouse_context_menu(cx: &mut gpui::TestAppContext) {
        init_test(cx, |_| {});

        let mut cx = EditorLspTestContext::new_rust(
            lsp::ServerCapabilities {
                hover_provider: Some(lsp::HoverProviderCapability::Simple(true)),
                ..Default::default()
            },
            cx,
        )
        .await;

        cx.set_state(indoc! {"
            fn teˇst() {
                do_work();
            }
        "});
        let point = cx.display_point(indoc! {"
            fn test() {
                do_wˇork();
            }
        "});
        cx.editor(|editor, _window, _app| assert!(editor.mouse_context_menu.is_none()));

        cx.update_editor(|editor, window, cx| {
            deploy_context_menu(editor, Some(Default::default()), point, window, cx);

            // Assert that, even after deploying the editor's mouse context
            // menu, the editor's focus handle still contains the focused
            // element. The pane's tab bar relies on this to determine whether
            // to show the tab bar buttons and there was a small flicker when
            // deploying the mouse context menu that would cause this to not be
            // true, making it so that the buttons would disappear for a couple
            // of frames.
            assert!(editor.focus_handle.contains_focused(window, cx));
        });

        cx.assert_editor_state(indoc! {"
            fn test() {
                do_wˇork();
            }
        "});
        cx.editor(|editor, _window, _app| assert!(editor.mouse_context_menu.is_some()));
    }

    #[gpui::test]
    async fn test_mouse_context_menu_at_pixel_snapped_scroll_position(
        cx: &mut gpui::TestAppContext,
    ) {
        init_test(cx, |_| {});

        let mut cx = EditorTestContext::new(cx).await;
        cx.set_state(&format!("ˇ{}", "aaaaa\n".repeat(100)));
        cx.update(|window, _| window.set_scale_factor(1.25));
        cx.update_editor(|editor, _, cx| {
            editor.set_text_style_refinement(gpui::TextStyleRefinement {
                font_size: Some(gpui::px(14.).into()),
                line_height: Some(gpui::relative(1.3)),
                ..Default::default()
            });
            cx.notify();
        });
        cx.run_until_parked();

        cx.update_editor(|editor, window, cx| {
            assert_eq!(window.scale_factor(), 1.25);
            let line_height = editor
                .style(cx)
                .text
                .line_height_in_pixels(window.rem_size());
            assert_eq!(line_height, gpui::px(18.));
            assert!(window.pixel_snap_f64(f64::from(line_height)) / f64::from(line_height) < 1.);
            editor.set_scroll_position(gpui::point(0., 1.), window, cx);
            assert_eq!(editor.snapshot(window, cx).scroll_position().y, 1.);

            deploy_context_menu(
                editor,
                Some(gpui::point(gpui::px(200.), gpui::px(200.))),
                DisplayPoint::new(crate::display_map::DisplayRow(5), 0),
                window,
                cx,
            );
            assert!(editor.mouse_context_menu.is_some());
        });
        cx.run_until_parked();

        assert!(cx.debug_bounds("MENU_ITEM-Copy").is_some());
    }
}
