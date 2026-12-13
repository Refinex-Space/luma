use client::zed_urls;
use cloud_api_types::Plan;
use futures::StreamExt as _;
use gpui::{AsyncWindowContext, Stateful};
use ui::{ContextMenu, PopoverMenu, prelude::*};
use util::ResultExt as _;
use workspace::AppState;

fn plan_name(plan: Plan) -> &'static str {
    match plan {
        Plan::ZedFree | Plan::DeltaTrial | Plan::DeltaPayAsYouGo => ui::t("Free"),
        Plan::ZedProTrial => ui::t("Pro Trial"),
        Plan::ZedPro => "Pro",
        Plan::ZedBusiness => ui::t("Business"),
        Plan::ZedVip => "VIP",
        Plan::ZedStudent => ui::t("Student"),
    }
}

fn show_error(message: &str, cx: &mut AsyncWindowContext) {
    cx.update(|window, cx| {
        drop(window.prompt(
            gpui::PromptLevel::Warning,
            message,
            None,
            &[ui::t("OK")],
            cx,
        ));
    })
    .log_err();
}

fn organization_menu(cx: &App) -> impl IntoElement {
    let user_store = AppState::global(cx).user_store.clone();
    let current = user_store.read(cx).current_organization();
    let label = current
        .map(|organization| SharedString::from(organization.name.clone()))
        .unwrap_or_else(|| ui::t("Organization").into());

    PopoverMenu::new("zed-organizations")
        .trigger(
            Button::new("zed-organization", label)
                .style(ButtonStyle::OutlinedGhost)
                .truncate(true)
                .tab_index(0isize)
                .end_icon(Icon::new(IconName::ChevronDown).size(IconSize::Small)),
        )
        .menu(move |window, cx| {
            Some(ContextMenu::build(window, cx, |mut menu, _, cx| {
                let store = user_store.read(cx);
                let current = store.current_organization();
                menu = menu.header(ui::t("Organization"));
                for organization in store.organizations() {
                    let selected = current
                        .as_ref()
                        .is_some_and(|item| item.id == organization.id);
                    let label = match store.plan_for_organization(&organization.id) {
                        Some(plan) => format!("{} · {}", organization.name, plan_name(plan)),
                        None => organization.name.to_string(),
                    };
                    let organization = organization.clone();
                    let user_store = user_store.clone();
                    menu = menu.toggleable_entry(
                        label,
                        selected,
                        IconPosition::Start,
                        None,
                        move |window, cx| {
                            let task = user_store.update(cx, |store, cx| {
                                store.set_current_organization(organization.clone(), cx)
                            });
                            window
                                .spawn(cx, async move |mut cx| {
                                    if task.await.is_err() {
                                        show_error(
                                            ui::t("Could not save the organization change to Zed."),
                                            &mut cx,
                                        );
                                    }
                                })
                                .detach();
                        },
                    );
                }
                menu
            }))
        })
}

pub(crate) fn render(window: &mut Window, cx: &mut App) -> Stateful<Div> {
    let state = AppState::global(cx);
    // UserStore only notifies once a profile is available. The client also reports the browser sign-in in progress.
    window.use_keyed_state("zed-account-status", cx, |_, cx| {
        cx.observe(&state.user_store, |_, _, cx| cx.notify())
            .detach();
        let mut status = state.client.status();
        cx.spawn(async move |this, cx| {
            status.next().await;
            while status.next().await.is_some() {
                if this.update(cx, |_, cx| cx.notify()).is_err() {
                    break;
                }
            }
        })
    });

    let store = state.user_store.read(cx);
    let status = *state.client.status().borrow();
    let row = h_flex()
        .id("zed-account")
        .w_full()
        .min_w_0()
        .gap_3()
        .justify_between();
    let title = v_flex().min_w_0().child(Label::new(ui::t("Zed Account")));

    if let Some(user_id) = state.client.user_id() {
        let user = store
            .current_user()
            .filter(|user| user.legacy_id == user_id);
        let name = user
            .as_ref()
            .map(|user| user.username.clone())
            .unwrap_or_else(|| ui::t("Signed in to Zed").into());
        let details = title.child(
            h_flex()
                .gap_2()
                .child(Label::new(name).size(LabelSize::Small).color(Color::Muted))
                .when_some(user.as_ref().and_then(|_| store.plan()), |row, plan| {
                    row.child(
                        Label::new(plan_name(plan))
                            .size(LabelSize::Small)
                            .color(Color::Accent),
                    )
                }),
        );
        return row.flex_wrap().child(details).child(
            h_flex()
                .flex_wrap()
                .gap_2()
                .when(
                    user.is_some() && !store.organizations().is_empty(),
                    |controls| controls.child(organization_menu(cx)),
                )
                .child(
                    Button::new("zed-subscription", ui::t("Manage Subscription"))
                        .style(ButtonStyle::OutlinedGhost)
                        .tab_index(0isize)
                        .end_icon(Icon::new(IconName::ArrowUpRight).size(IconSize::Small))
                        .on_click(|_, _, cx| cx.open_url(&zed_urls::account_url(cx))),
                )
                .child(
                    Button::new("zed-sign-out", ui::t("Sign Out of Zed"))
                        .tab_index(0isize)
                        .on_click(|_, window, cx| {
                            let client = AppState::global(cx).client.clone();
                            window.spawn(cx, async move |mut cx| {
                                if client.sign_out_checked(&cx).await.is_err() {
                                    show_error(
                                        ui::t("Signed out of Zed, but the saved login could not be removed."),
                                        &mut cx,
                                    );
                                }
                            }).detach();
                        }),
                ),
        );
    }

    let signing_in = status.is_signing_in();
    let label = if signing_in {
        ui::t("Signing in to Zed…")
    } else {
        ui::t("Sign In to Zed")
    };
    row.child(
        title.max_w_2_3()
            .child(Label::new(ui::t("Use Zed-hosted models. Other providers and external agents work without a Zed account."))
                .size(LabelSize::Small).color(Color::Muted)),
    )
    .child(
        Button::new("zed-sign-in", label)
            .style(ButtonStyle::OutlinedGhost)
            .tab_index(0isize)
            .disabled(signing_in)
            .end_icon(Icon::new(IconName::ArrowUpRight).size(IconSize::Small))
            .on_click(|_, window, cx| {
                let client = AppState::global(cx).client.clone();
                window.spawn(cx, async move |mut cx| {
                    if client.sign_in_with_optional_connect(false, &cx).await.is_err() {
                        show_error(ui::t("Could not sign in to Zed. Please try again."), &mut cx);
                    }
                }).detach();
            }),
    )
}
