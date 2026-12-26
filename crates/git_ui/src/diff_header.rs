use buffer_diff::WhitespacePolicy;
use editor::SplittableEditor;
use gpui::{AnyElement, Entity, Focusable, SharedString, actions};
use multi_buffer::ToPoint as _;
use project::git_store::diff_buffer_list::DiffBase;
use ui::{ContextMenu, PopoverMenu, Tooltip, prelude::*};
use util::ResultExt as _;

actions!(
    git,
    [
        /// Moves to the previous changed file in this comparison.
        PreviousDiffFile,
        /// Moves to the next changed file in this comparison.
        NextDiffFile,
        /// Opens the current file in the working tree at the comparison cursor.
        OpenDiffSource,
    ]
);

pub(super) fn revision_names(base: &DiffBase) -> (SharedString, SharedString) {
    let local = ui::t("Working Tree");
    let index = ui::t("Staging Area");
    match base {
        DiffBase::Head => ("HEAD".into(), local.into()),
        DiffBase::Staged => ("HEAD".into(), index.into()),
        DiffBase::Index => (index.into(), local.into()),
        DiffBase::Merge { base_ref } => {
            let name = base_ref
                .strip_prefix("refs/heads/")
                .or_else(|| base_ref.strip_prefix("refs/remotes/"))
                .unwrap_or(base_ref);
            (
                format!("{} · {name}", ui::t("Merge Base")).into(),
                local.into(),
            )
        }
    }
}

pub(super) fn file_navigation(
    editor: &Entity<SplittableEditor>,
    index: usize,
    count: usize,
    path: SharedString,
    cx: &App,
) -> AnyElement {
    let focus = editor.focus_handle(cx);
    let previous = focus.clone();
    let page = if count == 0 {
        "–".to_string()
    } else {
        format!("{} / {count}", index + 1)
    };
    h_flex()
        .id("diff-file-navigation")
        .debug_selector(|| "diff-file-navigation".into())
        .gap_0p5()
        .flex_shrink_0()
        .child(
            IconButton::new("previous-diff-file", IconName::ChevronLeft)
                .icon_size(IconSize::Small)
                .aria_label(ui::t("Previous File"))
                .disabled(index == 0)
                .tooltip(Tooltip::for_action_title_in(
                    ui::t("Previous File"),
                    &PreviousDiffFile,
                    &focus,
                ))
                .on_click(move |_, window, cx| {
                    previous.focus(window, cx);
                    previous.dispatch_action(&PreviousDiffFile, window, cx);
                }),
        )
        .child(
            div()
                .id("diff-file-index")
                .child(
                    Label::new(page)
                        .size(LabelSize::Small)
                        .color(Color::Muted)
                        .single_line(),
                )
                .tooltip(move |_, cx| Tooltip::simple(path.clone(), cx)),
        )
        .child(
            IconButton::new("next-diff-file", IconName::ChevronRight)
                .icon_size(IconSize::Small)
                .aria_label(ui::t("Next File"))
                .disabled(index + 1 >= count)
                .tooltip(Tooltip::for_action_title_in(
                    ui::t("Next File"),
                    &NextDiffFile,
                    &focus,
                ))
                .on_click(move |_, window, cx| {
                    focus.focus(window, cx);
                    focus.dispatch_action(&NextDiffFile, window, cx);
                }),
        )
        .into_any_element()
}

pub(super) fn jump_to_source(
    editor: &Entity<SplittableEditor>,
    enabled: bool,
    cx: &App,
) -> AnyElement {
    let focus = editor.focus_handle(cx);
    IconButton::new("diff-jump-to-source", IconName::ArrowUpRight)
        .aria_label(ui::t("Jump to Source"))
        .icon_size(IconSize::Small)
        .disabled(!enabled)
        .tooltip(Tooltip::for_action_title_in(
            ui::t("Jump to Source"),
            &OpenDiffSource,
            &focus,
        ))
        .on_click(move |_, window, cx| {
            focus.focus(window, cx);
            focus.dispatch_action(&OpenDiffSource, window, cx);
        })
        .into_any_element()
}

pub(super) fn revision_bar(
    editor: &Entity<SplittableEditor>,
    left: SharedString,
    right: SharedString,
    cx: &App,
) -> AnyElement {
    render_bar(editor, left, right, None, None, cx)
}

pub(super) fn comparison_bar(
    editor: &Entity<SplittableEditor>,
    base: &DiffBase,
    navigation: AnyElement,
    controls: AnyElement,
    cx: &App,
) -> AnyElement {
    let (left, right) = revision_names(base);
    render_bar(editor, left, right, Some(navigation), Some(controls), cx)
}

pub(super) fn revision_label(
    name: SharedString,
    read_only: bool,
    id: &'static str,
) -> impl IntoElement {
    let help = if read_only {
        ui::t("Read Only")
    } else {
        ui::t("Editable")
    };
    h_flex()
        .id(id)
        .min_w_0()
        .gap_1()
        .overflow_hidden()
        .child(
            Icon::new(if read_only {
                IconName::Lock
            } else {
                IconName::Pencil
            })
            .size(IconSize::XSmall)
            .color(if read_only {
                Color::Muted
            } else {
                Color::Accent
            }),
        )
        .child(Label::new(name.clone()).size(LabelSize::Small).truncate())
        .tooltip(move |_, cx| Tooltip::with_meta(name.clone(), None, help, cx))
}

pub(super) fn hunk_position(editor: &SplittableEditor, cx: &App) -> Option<(usize, usize)> {
    // Split mode mirrors the cursor into the right editor. Its buffer IDs
    // also identify the Git diff, including when the left editor has focus.
    let editor = editor.rhs_editor().read(cx);
    let snapshot = editor.buffer().read(cx).snapshot(cx);
    let cursor = editor.selections.newest_anchor().head().to_point(&snapshot);
    let (anchor, _) = snapshot.anchor_to_buffer_anchor(editor.selections.newest_anchor().head())?;
    let id = anchor.buffer_id;
    let bounds = snapshot.range_for_buffer(id)?;
    let mut current = 0;
    let mut total = 0;
    for hunk in snapshot
        .diff_hunks_in_range(bounds)
        .filter(|hunk| hunk.buffer_id == id)
    {
        total += 1;
        if hunk.row_range.start.0 <= cursor.row {
            current = total;
        }
    }
    (total > 0).then_some((current.max(1), total))
}

fn render_bar(
    editor: &Entity<SplittableEditor>,
    left: SharedString,
    right: SharedString,
    navigation: Option<AnyElement>,
    controls: Option<AnyElement>,
    cx: &App,
) -> AnyElement {
    let split = editor.read(cx);
    let ratio = split.split_ratio(cx);
    let read_only = split.rhs_editor().read(cx).read_only(cx);
    let focus = editor.focus_handle(cx);
    let border = cx.theme().colors().border_variant;
    let left = revision_label(left, true, "before-revision");
    let right = revision_label(right, read_only, "after-revision");
    let mut row = h_flex()
        .id("git-diff-revisions")
        .debug_selector(|| "git-diff-revisions".into())
        .w_full()
        .h_8()
        .flex_shrink_0()
        .overflow_hidden()
        .border_b_1()
        .border_color(border)
        .bg(cx.theme().colors().toolbar_background);
    let mut titles = h_flex()
        .min_w_0()
        .px_2()
        .gap_1p5()
        .h_full()
        .overflow_hidden();
    let mut actions = h_flex()
        .min_w_0()
        .pl_2()
        .pr_1()
        .gap_1()
        .h_full()
        .overflow_hidden();
    if let Some(ratio) = ratio {
        titles = titles
            .w(relative(ratio))
            .border_r_1()
            .border_color(border)
            .child(left)
            .child(div().flex_1())
            .children(navigation);
        actions = actions.flex_1().child(right).child(div().flex_1());
    } else {
        titles = titles
            .flex_1()
            .child(left)
            .child(
                Icon::new(IconName::ArrowRight)
                    .size(IconSize::XSmall)
                    .color(Color::Muted),
            )
            .child(right)
            .child(div().flex_1())
            .children(navigation);
    }
    actions = actions
        .when_some(hunk_position(split, cx), |actions, (index, total)| {
            actions.child(
                div()
                    .id("diff-position")
                    .child(
                        Label::new(format!("{index} / {total}"))
                            .size(LabelSize::Small)
                            .color(Color::Muted)
                            .single_line(),
                    )
                    .tooltip(Tooltip::text(ui::t("Difference in Current File"))),
            )
        })
        .children(controls)
        .child(
            IconButton::new("diff-soft-wrap", IconName::TextWrap)
                .aria_label(ui::t("Toggle Soft Wrap"))
                .tooltip(Tooltip::text(ui::t("Toggle Soft Wrap")))
                .icon_size(IconSize::Small)
                .on_click(move |_, window, cx| {
                    focus.focus(window, cx);
                    focus.dispatch_action(&editor::actions::ToggleSoftWrap, window, cx);
                }),
        );
    row = row.child(titles).child(actions);
    row.into_any_element()
}

pub(super) fn comparison_modes(editor: &Entity<SplittableEditor>, cx: &App) -> AnyElement {
    let controls = h_flex()
        .h_7()
        .border_1()
        .border_color(cx.theme().colors().border)
        .rounded_md()
        .bg(cx.theme().colors().panel_background)
        .px_0p5()
        .children(
            [
                (true, IconName::DiffSplit, ui::t("Side by Side")),
                (false, IconName::DiffUnified, ui::t("Unified")),
            ]
            .into_iter()
            .map(|(split, icon, label)| {
                let selected = split == editor.read(cx).is_split();
                let editor = editor.clone();
                div()
                    .id(("comparison-style", usize::from(split)))
                    .debug_selector(move || {
                        if split {
                            "git-diff-side-by-side".into()
                        } else {
                            "git-diff-unified".into()
                        }
                    })
                    .role(gpui::Role::Button)
                    .aria_label(label)
                    .aria_selected(selected)
                    .h_6()
                    .w_9()
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .rounded_sm()
                    .when(selected, |cell| {
                        cell.bg(cx.theme().colors().element_selected)
                    })
                    .when(!selected, |cell| {
                        cell.hover(|style| style.bg(cx.theme().colors().element_hover))
                    })
                    .tooltip(Tooltip::text(label))
                    .child(Icon::new(icon).size(IconSize::Small).color(if selected {
                        Color::Accent
                    } else {
                        Color::Muted
                    }))
                    .on_click(move |_, window, cx| {
                        editor.update(cx, |editor, cx| {
                            editor.set_comparison_mode(split, window, cx)
                        });
                    })
            }),
        );
    controls.into_any_element()
}

pub(super) fn whitespace_name(policy: WhitespacePolicy) -> &'static str {
    match policy {
        WhitespacePolicy::Exact => ui::t("Do Not Ignore Whitespace"),
        WhitespacePolicy::TrimEdges => ui::t("Ignore Leading and Trailing Whitespace"),
        WhitespacePolicy::IgnoreAll => ui::t("Ignore All Whitespace"),
    }
}

pub(super) fn whitespace_picker<T: 'static>(
    policy: WhitespacePolicy,
    disabled: bool,
    cx: &Context<T>,
    select: fn(&mut T, WhitespacePolicy, &mut Window, &mut Context<T>),
) -> AnyElement {
    let target = cx.weak_entity();
    let title = format!("{} · {}", ui::t("Whitespace"), whitespace_name(policy));
    div()
        .debug_selector(|| "diff-whitespace-policy".into())
        .flex_shrink_0()
        .child(
            PopoverMenu::new("diff-whitespace-options")
                .anchor(gpui::Anchor::TopRight)
                .trigger_with_tooltip(
                    IconButton::new("diff-whitespace", IconName::Space)
                        .icon_size(IconSize::Small)
                        .aria_label(title.clone())
                        .disabled(disabled)
                        .when(policy != WhitespacePolicy::Exact, |button| {
                            button.icon_color(Color::Accent).toggle_state(true)
                        })
                        .selected_style(ButtonStyle::Tinted(ui::TintColor::Accent)),
                    Tooltip::text(title),
                )
                .menu(move |window, cx| {
                    Some(ContextMenu::build(window, cx, |mut menu, _, _| {
                        menu = menu.header(ui::t("Whitespace"));
                        for choice in [
                            WhitespacePolicy::Exact,
                            WhitespacePolicy::TrimEdges,
                            WhitespacePolicy::IgnoreAll,
                        ] {
                            let target = target.clone();
                            menu = menu.toggleable_entry(
                                whitespace_name(choice),
                                choice == policy,
                                IconPosition::Start,
                                None,
                                move |window, cx| {
                                    target
                                        .update(cx, |view, cx| select(view, choice, window, cx))
                                        .log_err();
                                },
                            );
                        }
                        menu
                    }))
                }),
        )
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn revision_titles_distinguish_head_index_and_working_tree() {
        let head = revision_names(&DiffBase::Head);
        let staged = revision_names(&DiffBase::Staged);
        let unstaged = revision_names(&DiffBase::Index);
        assert_eq!(head.0, staged.0);
        assert_eq!(head.1, unstaged.1);
        assert_eq!(staged.1, unstaged.0);
        assert_ne!(staged.1, unstaged.1);
        let branch = revision_names(&DiffBase::Merge {
            base_ref: "refs/remotes/origin/topic".into(),
        });
        assert!(branch.0.ends_with("origin/topic"));
        assert_eq!(branch.1, head.1);
    }
}
