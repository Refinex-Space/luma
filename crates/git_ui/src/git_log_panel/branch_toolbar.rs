use super::*;
use crate::{
    BranchNameAction, BranchNameModal,
    branch_actions::{OperationTarget, branch_menu},
};
use git::repository::BranchOperation;
use ui::PopoverMenu;
use util::ResultExt as _;

impl GitLogPanel {
    fn selected_branch<'a>(&self, repository: &'a Repository, cx: &App) -> Option<&'a Branch> {
        match self.active_graph()?.read(cx).log_filter() {
            LogSource::Branch(reference) if reference != "HEAD" => repository
                .branch_list
                .iter()
                .find(|branch| &branch.ref_name == reference),
            _ => repository.branch.as_ref(),
        }
    }

    fn locate_current_branch(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(reference) = self.references.current.clone() else {
            return;
        };
        if let Some(search) = &self.branch_search {
            search.update(cx, |editor, cx| editor.clear(window, cx));
        }
        if let Some(index) = self.references.reveal(&reference) {
            self.branch_scroll
                .scroll_to_item(index, ScrollStrategy::Center);
        }
        if let Some(graph) = self.active_graph() {
            graph.update(cx, |graph, cx| {
                graph.set_log_filter(LogSource::Branch(reference), cx)
            });
            window.focus(&graph.focus_handle(cx), cx);
        }
        cx.notify();
    }

    pub(super) fn render_branch_toolbar(
        &self,
        expanded: bool,
        header_height: Pixels,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let colors = cx.theme().colors();
        let toggle_title = if expanded {
            ui::t("Hide Branches")
        } else {
            ui::t("Show Branches")
        };
        let toolbar = v_flex()
            .h_full()
            .w(rems(2.25))
            .flex_shrink_0()
            .items_center()
            .when(expanded, |bar| {
                bar.border_r_1().border_color(colors.border_variant)
            })
            .child(
                h_flex()
                    .w_full()
                    .flex_shrink_0()
                    .h(header_height)
                    .justify_center()
                    .border_b_1()
                    .border_color(colors.border_variant)
                    .child(
                        IconButton::new(
                            "git-log-branches",
                            if expanded {
                                IconName::ChevronLeft
                            } else {
                                IconName::ChevronRight
                            },
                        )
                        .aria_label(toggle_title)
                        .tooltip(Tooltip::text(toggle_title))
                        .on_click(cx.listener(
                            move |this, _, window, cx| {
                                this.show_branches = Some(!expanded);
                                if expanded {
                                    window.focus(&this.activation_focus_handle(cx), cx);
                                } else if let Some(search) = &this.branch_search {
                                    window.focus(&search.focus_handle(cx), cx);
                                }
                                cx.notify();
                            },
                        )),
                    ),
            );
        let Some((repository, _)) = self.graph.as_ref().filter(|_| expanded) else {
            return toolbar;
        };

        let branch = self.selected_branch(repository.read(cx), cx);
        let reference = branch.map(|branch| branch.ref_name.clone());
        let tip =
            branch.and_then(|branch| branch.most_recent_commit.as_ref()?.sha.parse::<Oid>().ok());
        let writable = tip
            .and_then(|tip| {
                OperationTarget::capture(&self.workspace, repository, reference.clone(), tip, cx)
            })
            .filter(|target| target.validate(cx).is_ok());
        let can_switch = writable.is_some() && branch.is_some_and(|branch| !branch.is_head);
        let remote = branch.is_some_and(Branch::is_remote);
        let favorite = reference
            .as_ref()
            .is_some_and(|name| self.references.favorites.contains(name));
        let workspace = self.workspace.clone();
        let branch_name = branch.map(|branch| branch.name().to_owned());
        let button = |id: &'static str, icon: IconName, title: &'static str| {
            IconButton::new(id, icon)
                .icon_size(IconSize::Small)
                .aria_label(title)
                .tooltip(Tooltip::text(title))
        };
        let new_branch = button(
            "git-log-new-branch",
            IconName::Plus,
            ui::t("New Branch from Here…"),
        )
        .disabled(writable.is_none())
        .on_click({
            let target = writable.clone();
            let workspace = workspace.clone();
            move |_, window, cx| {
                let Some(target) = target.clone() else { return };
                let Some(name) = branch_name.clone() else {
                    return;
                };
                workspace
                    .update(cx, |workspace, cx| {
                        workspace.toggle_modal(window, cx, |window, cx| {
                            BranchNameModal::new(
                                name,
                                BranchNameAction::CreateFrom(target),
                                window,
                                cx,
                            )
                        });
                    })
                    .log_err();
            }
        });
        let switch = button(
            "git-log-switch-branch",
            IconName::ArrowRightLeft,
            if remote {
                ui::t("Check Out Tracking Branch")
            } else {
                ui::t("Switch to Branch")
            },
        )
        .disabled(!can_switch)
        .on_click({
            let target = writable.clone();
            move |_, window, cx| {
                if let Some(target) = &target {
                    target.execute(BranchOperation::Switch, window, cx);
                }
            }
        });
        let delete = button(
            "git-log-delete-branch",
            IconName::Trash,
            ui::t("Delete Branch…"),
        )
        .disabled(!can_switch || remote)
        .on_click(move |_, window, cx| {
            if let Some(target) = &writable {
                target.execute(BranchOperation::Delete, window, cx);
            }
        });
        let actions = PopoverMenu::new("git-log-branch-actions")
            .trigger_with_tooltip(
                IconButton::new("git-log-action-menu", IconName::Ellipsis)
                    .aria_label(ui::t("Branch Actions"))
                    .disabled(reference.is_none())
                    .icon_size(IconSize::Small),
                Tooltip::text(ui::t("Branch Actions")),
            )
            .menu({
                let repository = repository.clone();
                let reference = reference.clone();
                move |window, cx| {
                    branch_menu(&workspace, &repository, reference.as_ref()?, window, cx)
                }
            });
        let jump = button(
            "git-log-jump-to-tip",
            IconName::ArrowUpRight,
            ui::t("Jump to Branch Tip"),
        )
        .disabled(tip.is_none())
        .on_click(cx.listener({
            let repository = repository.clone();
            move |this, _, window, cx| {
                if let Some(tip) = tip
                    && let Some(graph) = this.active_graph()
                    && this.git_store.read(cx).active_repository().as_ref() == Some(&repository)
                {
                    graph.update(cx, |graph, cx| graph.reveal_log_commit(tip, window, cx));
                    window.focus(&graph.focus_handle(cx), cx);
                    cx.notify();
                }
            }
        }));
        let toggle_favorite = button(
            "git-log-favorite",
            if favorite {
                IconName::StarFilled
            } else {
                IconName::Star
            },
            if favorite {
                ui::t("Remove from Favorites")
            } else {
                ui::t("Add to Favorites")
            },
        )
        .disabled(reference.is_none())
        .when(favorite, |button| button.icon_color(Color::Warning))
        .on_click(cx.listener(move |this, _, _, cx| {
            if let Some(reference) = reference.as_ref() {
                this.references.toggle_favorite(reference.clone());
                if let Some(index) = this
                    .references
                    .rows
                    .iter()
                    .position(|row| &row.key == reference)
                {
                    this.branch_scroll
                        .scroll_to_item(index, ScrollStrategy::Nearest);
                }
                cx.notify();
            }
        }));
        let locate = button(
            "git-log-locate-current",
            IconName::Crosshair,
            ui::t("Locate Current Branch"),
        )
        .disabled(self.references.current.is_none())
        .on_click(cx.listener(|this, _, window, cx| this.locate_current_branch(window, cx)));
        let expand = |expand: bool| {
            let (id, icon, title) = if expand {
                (
                    "git-log-expand-all",
                    IconName::ChevronUpDown,
                    ui::t("Expand All"),
                )
            } else {
                (
                    "git-log-collapse-all",
                    IconName::ChevronDownUp,
                    ui::t("Collapse All"),
                )
            };
            button(id, icon, title).on_click(cx.listener(move |this, _, _, cx| {
                this.references.expand_all(expand);
                this.branch_scroll.scroll_to_item(0, ScrollStrategy::Top);
                cx.notify();
            }))
        };
        toolbar.child(
            v_flex()
                .id("git-log-branch-tools")
                .w_full()
                .min_h_0()
                .flex_1()
                .overflow_y_scroll()
                .py_1()
                .gap_0p5()
                .items_center()
                .child(new_branch)
                .child(switch)
                .child(delete)
                .child(actions)
                .child(jump)
                .child(toggle_favorite)
                .child(locate)
                .child(div().w_4().h_px().my_0p5().bg(colors.border_variant))
                .child(expand(true))
                .child(expand(false)),
        )
    }
}
