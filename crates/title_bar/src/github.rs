use client::github_account::{self as api, Account, Error, Page, Session};
use gpui::{
    App, Context, DismissEvent, Entity, EventEmitter, FocusHandle, Focusable, Global, KeyDownEvent,
    Render, Task, Window,
};
use platform_title_bar::TitleBarSettings;
use settings::Settings as _;
use ui::{Avatar, ButtonLike, CopyButton, Divider, Tooltip, prelude::*};
use util::ResultExt as _;
use workspace::ModalView;

use crate::{TitleBar, workbench::TitleBarWidth};

struct SharedGitHub(Entity<GitHub>);
impl Global for SharedGitHub {}

#[derive(Default)]
pub(super) struct GitHub {
    identity: Option<(Session, Account)>,
    page: Option<Page>,
    number: u32,
    error: Option<&'static str>,
    code: Option<String>,
    task: Option<Task<()>>,
    storing: bool,
    saved: bool,
    restored: bool,
    dialogs: usize,
}

fn credential_key() -> Option<String> {
    api::CLIENT_ID
        .filter(|id| !id.is_empty())
        .map(|id| format!("luma://github.com/{id}"))
}

fn message(error: Error, cli: bool) -> &'static str {
    match error {
        Error::Denied => ui::t("GitHub authorization was declined."),
        Error::Expired => ui::t("The device code expired. Start again to get a new code."),
        Error::Unavailable if cli => {
            ui::t("GitHub CLI is unavailable. Install it and sign in with gh auth login.")
        }
        Error::Unavailable => ui::t("GitHub device authorization is unavailable for this app."),
        Error::Network => ui::t("Could not reach GitHub. Check your connection and try again."),
        Error::RateLimited => ui::t("GitHub's request limit was reached. Try again later."),
        Error::Unauthorized => ui::t("GitHub authorization is no longer valid. Sign in again."),
        Error::AccountChanged => {
            ui::t("The GitHub CLI account changed. Connect again to continue.")
        }
    }
}

impl GitHub {
    pub(super) fn shared(cx: &mut App) -> Entity<Self> {
        if let Some(shared) = cx.try_global::<SharedGitHub>() {
            return shared.0.clone();
        }
        let github = cx.new(|_| Self::default());
        cx.set_global(SharedGitHub(github.clone()));
        github
    }

    pub(super) fn signed_in(&self) -> bool {
        self.identity.is_some()
    }

    fn cancel(&mut self, cx: &mut Context<Self>) {
        // Keychain mutations must finish before another session can replace them.
        if !self.storing {
            self.task = None;
            self.code = None;
            cx.notify();
        }
    }

    fn restore(&mut self, cx: &mut Context<Self>) {
        let Some(key) = credential_key() else { return };
        if self.restored || self.identity.is_some() || self.task.is_some() {
            return;
        }
        let read = cx.read_credentials(&key);
        self.task = Some(cx.spawn(async move |this, cx| {
            let result = read.await;
            this.update(cx, |this, cx| {
                this.task = None;
                this.restored = true;
                match result {
                    Ok(None) => {}
                    Ok(Some((_, token))) => {
                        this.saved = true;
                        if let Ok(token) = String::from_utf8(token) {
                            this.connect(Some(Session::Device(token)), cx);
                        } else {
                            this.error = Some(message(Error::Unauthorized, false));
                        }
                    }
                    Err(_) => {
                        this.error = Some(ui::t(
                            "Could not read the GitHub login from the system keychain.",
                        ))
                    }
                }
                cx.notify();
            })
            .log_err();
        }));
        cx.notify();
    }

    fn connect(&mut self, session: Option<Session>, cx: &mut Context<Self>) {
        if self.task.is_some() || self.identity.is_some() {
            return;
        }
        self.error = None;
        let http = cx.http_client();
        let executor = cx.background_executor().clone();
        let save = session.is_none();
        let cli = matches!(session, Some(Session::Cli));
        self.task = Some(cx.spawn(async move |this, cx| {
            let result = async {
                let session = if let Some(session) = session {
                    session
                } else {
                    let code = cx.background_spawn(api::begin(http.clone())).await?;
                    this.update(cx, |this, cx| {
                        this.code = Some(code.user_code.clone());
                        cx.notify();
                    })
                    .map_err(|_| Error::Denied)?;
                    cx.background_spawn(api::poll(http.clone(), code, executor))
                        .await?
                };
                let account = cx
                    .background_spawn(api::account(http, session.clone()))
                    .await?;
                Ok::<_, Error>((session, account))
            }
            .await;

            let mut saved = false;
            if save
                && let Ok((Session::Device(token), account)) = &result
                && let Some(key) = credential_key()
            {
                let Some(write) = this
                    .update(cx, |this, cx| {
                        this.storing = true;
                        this.code = None;
                        cx.notify();
                        cx.write_credentials(&key, &account.login, token.as_bytes())
                    })
                    .log_err()
                else {
                    return;
                };
                saved = write.await.is_ok();
            }
            this.update(cx, |this, cx| {
                this.storing = false;
                this.task = None;
                this.code = None;
                match result {
                    Ok(identity) => {
                        this.saved |= saved;
                        this.identity = Some(identity);
                        this.load(1, cx);
                    }
                    Err(error) => this.error = Some(message(error, cli)),
                }
                cx.notify();
            })
            .log_err();
        }));
        cx.notify();
    }

    fn load(&mut self, number: u32, cx: &mut Context<Self>) {
        let Some((session, account)) = &self.identity else {
            return;
        };
        if self.task.is_some() {
            return;
        }
        self.page = None;
        self.error = None;
        self.number = number;
        let cli = matches!(session, Session::Cli);
        let request = api::repositories(cx.http_client(), session.clone(), account.id, number);
        self.task = Some(cx.spawn(async move |this, cx| {
            let result = cx.background_spawn(request).await;
            this.update(cx, |this, cx| {
                this.task = None;
                match result {
                    Ok(page) => this.page = Some(page),
                    Err(error) => {
                        if matches!(error, Error::Unauthorized | Error::AccountChanged) {
                            this.identity = None;
                        }
                        this.error = Some(message(error, cli));
                    }
                }
                cx.notify();
            })
            .log_err();
        }));
        cx.notify();
    }

    #[cfg(test)]
    pub(super) fn set_test_account(&mut self, cx: &mut Context<Self>) {
        self.identity = Some((
            Session::Device(String::new()),
            Account {
                login: "example".into(),
                id: 42,
            },
        ));
        self.page = Some(Page {
            repositories: vec![api::Repository {
                full_name: "example/project".into(),
                private: true,
            }],
            has_next: false,
        });
        self.number = 1;
        cx.notify();
    }

    pub(super) fn disconnect(&mut self, cx: &mut Context<Self>) {
        if self.storing {
            return;
        }
        self.cancel(cx);
        self.identity = None;
        self.page = None;
        self.error = None;
        if self.saved
            && let Some(key) = credential_key()
        {
            self.storing = true;
            let delete = cx.delete_credentials(&key);
            self.task = Some(cx.spawn(async move |this, cx| {
                let result = delete.await;
                this.update(cx, |this, cx| {
                    this.task = None;
                    this.storing = false;
                    this.saved = result.is_err();
                    if this.saved {
                        this.error =
                            Some(ui::t("Could not remove the saved GitHub login. Try again."));
                    }
                    cx.notify();
                })
                .log_err();
            }));
        }
        cx.notify();
    }
}

impl TitleBar {
    pub(super) fn github_button(&self, width: TitleBarWidth, cx: &App) -> impl IntoElement {
        let github = self.github.clone();
        let workspace = self.workspace.clone();
        let account = github
            .read(cx)
            .identity
            .as_ref()
            .map(|(_, account)| account);
        let label = if account.is_some() {
            ui::t("GitHub Repositories")
        } else {
            ui::t("Sign In with GitHub")
        };
        let avatar = account.filter(|_| TitleBarSettings::get_global(cx).show_user_picture);
        ButtonLike::new("github-account")
            .aria_label(label)
            .tab_index(0isize)
            .tooltip(Tooltip::text(label))
            .child(
                h_flex()
                    .debug_selector(|| "github-button".into())
                    .gap_1()
                    .map(|row| {
                        if let Some(account) = avatar {
                            row.child(
                                Avatar::new(SharedString::from(format!(
                                    "https://avatars.githubusercontent.com/u/{}?s=48",
                                    account.id
                                )))
                                .size(px(18.)),
                            )
                        } else {
                            row.child(Icon::new(IconName::Github).size(IconSize::Small))
                        }
                    })
                    .when(width == TitleBarWidth::Wide, |row| {
                        row.child(
                            div().max_w(rems(9.)).truncate().child(
                                Label::new(
                                    account
                                        .map(|a| a.login.clone())
                                        .unwrap_or_else(|| ui::t("Sign In").to_string()),
                                )
                                .size(LabelSize::Small),
                            ),
                        )
                    }),
            )
            .on_click(move |_, window, cx| {
                workspace
                    .update(cx, |workspace, cx| {
                        workspace.toggle_modal(window, cx, |_, cx| {
                            GitHubDialog::new(github.clone(), cx)
                        });
                    })
                    .log_err();
            })
    }
}

struct GitHubDialog {
    github: Entity<GitHub>,
    focus: FocusHandle,
}

impl Focusable for GitHubDialog {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}
impl EventEmitter<DismissEvent> for GitHubDialog {}
impl ModalView for GitHubDialog {}

impl GitHubDialog {
    fn new(github: Entity<GitHub>, cx: &mut Context<Self>) -> Self {
        cx.observe(&github, |_, _, cx| cx.notify()).detach();
        github.update(cx, |github, cx| {
            github.dialogs += 1;
            if github.dialogs == 1 && matches!(github.identity, Some((Session::Cli, _))) {
                github.load(github.number, cx);
            } else {
                github.restore(cx);
            }
        });
        cx.on_release(|this, cx| {
            this.github.update(cx, |github, cx| {
                github.dialogs = github.dialogs.saturating_sub(1);
                if github.dialogs == 0 && !github.signed_in() {
                    github.cancel(cx);
                }
            });
        })
        .detach();
        Self {
            github,
            focus: cx.focus_handle(),
        }
    }
}

impl Render for GitHubDialog {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let github = self.github.read(cx);
        let busy = github.task.is_some();
        let mut body = v_flex().gap_3().min_h_0().p_4();
        if let Some(error) = github.error {
            body = body.child(Label::new(error).color(Color::Error));
        }

        if let Some((session, account)) = &github.identity {
            let cli = matches!(session, Session::Cli);
            let page = github.number;
            let next = github.page.as_ref().is_some_and(|page| page.has_next);
            body =
                body.child(
                    h_flex()
                        .justify_between()
                        .gap_2()
                        .child(Label::new(format!("@{}", account.login)).truncate())
                        .child(
                            Button::new(
                                "disconnect-github",
                                if cli {
                                    ui::t("Disconnect GitHub CLI")
                                } else {
                                    ui::t("Sign Out of GitHub")
                                },
                            )
                            .tab_index(0isize)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.github.update(cx, GitHub::disconnect)
                            })),
                        ),
                );
            if !cli && !github.saved {
                body = body.child(
                    Label::new(ui::t(
                        "Keychain unavailable. Signed in for this session only.",
                    ))
                    .color(Color::Warning),
                );
            }
            if let Some(results) = &github.page {
                if results.repositories.is_empty() {
                    body = body.child(
                        Label::new(ui::t("No repositories available to this account."))
                            .color(Color::Muted),
                    );
                } else {
                    body = body.child(
                        v_flex()
                            .id(("github-repositories", page as usize))
                            .max_h(window.viewport_size().height * 0.46)
                            .overflow_y_scroll()
                            .children(results.repositories.iter().enumerate().map(
                                |(index, repository)| {
                                    let name = repository.full_name.clone();
                                    let url = format!("https://github.com/{name}");
                                    let visibility = if repository.private {
                                        ui::t("Private")
                                    } else {
                                        ui::t("Public")
                                    };
                                    ButtonLike::new(("github-repository", index))
                                        .full_width()
                                        .aria_label(format!("{name} · {visibility}"))
                                        .tab_index(0isize)
                                        .tooltip(Tooltip::text(url.clone()))
                                        .child(
                                            h_flex()
                                                .debug_selector(move || {
                                                    format!("github-repo-{index}")
                                                })
                                                .w_full()
                                                .gap_2()
                                                .child(
                                                    Icon::new(if repository.private {
                                                        IconName::Lock
                                                    } else {
                                                        IconName::Public
                                                    })
                                                    .size(IconSize::Small)
                                                    .color(Color::Muted),
                                                )
                                                .child(
                                                    div()
                                                        .flex_1()
                                                        .min_w_0()
                                                        .child(Label::new(name).truncate()),
                                                )
                                                .child(
                                                    Label::new(visibility)
                                                        .size(LabelSize::Small)
                                                        .color(Color::Muted),
                                                )
                                                .child(
                                                    Icon::new(IconName::ArrowUpRight)
                                                        .size(IconSize::XSmall)
                                                        .color(Color::Muted),
                                                ),
                                        )
                                        .on_click(move |_, _, cx| cx.open_url(&url))
                                },
                            )),
                    );
                }
            }
            body = body.child(
                h_flex()
                    .gap_2()
                    .justify_between()
                    .child(
                        Button::new("reload-github", ui::t("Refresh"))
                            .tab_index(0isize)
                            .loading(busy)
                            .disabled(busy)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.github.update(cx, |github, cx| github.load(page, cx))
                            })),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .child(
                                IconButton::new("github-previous", IconName::ChevronLeft)
                                    .tooltip(Tooltip::text(ui::t("Previous Page")))
                                    .tab_index(0isize)
                                    .disabled(busy || page <= 1)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.github.update(cx, |github, cx| {
                                            github.load(page.saturating_sub(1).max(1), cx)
                                        })
                                    })),
                            )
                            .child(Label::new(page.to_string()))
                            .child(
                                IconButton::new("github-next", IconName::ChevronRight)
                                    .tooltip(Tooltip::text(ui::t("Next Page")))
                                    .tab_index(0isize)
                                    .disabled(busy || !next)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.github.update(cx, |github, cx| {
                                            github.load(page.saturating_add(1), cx)
                                        })
                                    })),
                            ),
                    ),
            );
        } else if let Some(code) = &github.code {
            body = body
                .child(Label::new(ui::t(
                    "Enter this code on GitHub to authorize Luma.",
                )))
                .child(
                    h_flex()
                        .gap_2()
                        .child(Label::new(code.clone()).size(LabelSize::Large))
                        .child(CopyButton::new("copy-github-code", code.clone())),
                )
                .child(
                    h_flex()
                        .justify_between()
                        .child(
                            Button::new("open-github", ui::t("Open GitHub"))
                                .tab_index(0isize)
                                .style(ButtonStyle::Filled)
                                .end_icon(Icon::new(IconName::ArrowUpRight))
                                .on_click(|_, _, cx| {
                                    cx.open_url("https://github.com/login/device")
                                }),
                        )
                        .child(
                            Button::new("cancel-github", ui::t("Cancel"))
                                .tab_index(0isize)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.github.update(cx, GitHub::cancel)
                                })),
                        ),
                );
        } else if busy {
            body = body.child(Label::new(ui::t("Connecting to GitHub…")).color(Color::Muted));
        } else if github.saved {
            body = body.child(
                h_flex()
                    .justify_between()
                    .child(
                        Button::new("retry-github", ui::t("Retry"))
                            .tab_index(0isize)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.github.update(cx, |github, cx| {
                                    github.restored = false;
                                    github.error = None;
                                    github.restore(cx);
                                })
                            })),
                    )
                    .child(
                        Button::new("forget-github", ui::t("Sign Out of GitHub"))
                            .tab_index(0isize)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.github.update(cx, GitHub::disconnect)
                            })),
                    ),
            );
        } else {
            let native = credential_key().is_some();
            let subtitle = ui::t(
                "Browse your GitHub repositories. Settings and extensions stay on this device.",
            );
            let hint =
                ui::t("Use the active github.com account from gh auth login for this session.");
            body = body
                .child(Label::new(subtitle).color(Color::Muted))
                .when(native, |body| {
                    body.child(
                        Button::new("github-device", ui::t("Sign In with GitHub"))
                            .tab_index(0isize)
                            .style(ButtonStyle::Filled)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.github
                                    .update(cx, |github, cx| github.connect(None, cx))
                            })),
                    )
                })
                .child(
                    h_flex()
                        .gap_2()
                        .justify_between()
                        .child(
                            Button::new("github-cli", ui::t("Connect GitHub CLI"))
                                .tab_index(0isize)
                                .style(if native {
                                    ButtonStyle::Outlined
                                } else {
                                    ButtonStyle::Filled
                                })
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.github.update(cx, |github, cx| {
                                        github.connect(Some(Session::Cli), cx)
                                    })
                                })),
                        )
                        .child(
                            Button::new("github-cli-help", ui::t("Set Up GitHub CLI"))
                                .tab_index(0isize)
                                .end_icon(Icon::new(IconName::ArrowUpRight).size(IconSize::Small))
                                .on_click(|_, _, cx| {
                                    cx.open_url("https://cli.github.com/manual/gh_auth_login")
                                }),
                        ),
                )
                .child(Label::new(hint).size(LabelSize::Small).color(Color::Muted));
        }
        v_flex()
            .id("github-dialog")
            .debug_selector(|| "github-dialog".into())
            .track_focus(&self.focus)
            .elevation_3(cx)
            .w(rems(32.))
            .max_w(window.viewport_size().width * 0.92)
            .max_h(window.viewport_size().height * 0.78)
            .overflow_y_scroll()
            .on_key_down(cx.listener(|_, event: &KeyDownEvent, _, cx| {
                if event.keystroke.key == "escape" {
                    cx.emit(DismissEvent);
                    cx.stop_propagation();
                }
            }))
            .on_mouse_down_out(cx.listener(|_, _, _, cx| cx.emit(DismissEvent)))
            .child(
                h_flex()
                    .px_4()
                    .py_2()
                    .gap_2()
                    .child(Icon::new(IconName::Github))
                    .child(div().flex_1().child(
                        Label::new(ui::t("GitHub Repositories")).weight(gpui::FontWeight::SEMIBOLD),
                    ))
                    .child(
                        IconButton::new("close-github", IconName::Close)
                            .tab_index(0isize)
                            .tooltip(Tooltip::text(ui::t("Close")))
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(DismissEvent))),
                    ),
            )
            .child(Divider::horizontal())
            .child(body)
    }
}
