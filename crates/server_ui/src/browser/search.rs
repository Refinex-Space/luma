use super::*;
use gpui::uniform_list;
use std::{collections::VecDeque, time::Duration};

const MAX_DEPTH: usize = 8;
const MAX_VISITED: usize = 20_000;
const MAX_FOLDERS: usize = 512;
const MAX_MATCHES: usize = 250;

#[derive(Default)]
struct Matches {
    entries: Vec<Entry>,
    visited: usize,
    unreadable: usize,
    truncated: bool,
    timed_out: bool,
}

async fn find(endpoint: &Endpoint, root: &Path, query: &str, hidden: bool) -> Result<Matches> {
    ensure!(
        !query.trim().is_empty() && query.len() <= 256,
        t("Enter a name of up to 256 bytes.")
    );
    let query = query.to_lowercase();
    let mut results = Matches::default();
    let mut folders = VecDeque::from([(root.to_owned(), 1)]);
    let mut queued = 1;
    let search = async {
        while let Some((folder, depth)) = folders.pop_front() {
            ensure!(endpoint.active(), t("Disconnected"));
            let mut stop = false;
            let outcome = endpoint
                .list_batches(&folder, |entries| {
                    for entry in entries {
                        if results.visited == MAX_VISITED {
                            results.truncated = true;
                            stop = true;
                            return false;
                        }
                        results.visited += 1;
                        let Some(name) = entry.path.file_name() else {
                            continue;
                        };
                        let name = name.to_string_lossy();
                        if !hidden && name.starts_with('.') {
                            continue;
                        }
                        if entry.kind == Kind::Directory {
                            if depth == MAX_DEPTH || queued == MAX_FOLDERS {
                                results.truncated = true;
                            } else {
                                folders.push_back((entry.path.clone(), depth + 1));
                                queued += 1;
                            }
                        }
                        if name.to_lowercase().contains(&query) {
                            if results.entries.len() == MAX_MATCHES {
                                results.truncated = true;
                                stop = true;
                                return false;
                            }
                            results.entries.push(entry);
                        }
                    }
                    true
                })
                .await;
            if let Err(error) = outcome {
                if folder == root || !endpoint.active() {
                    return Err(error);
                }
                results.unreadable += 1;
            }
            if stop {
                break;
            }
        }
        Ok(())
    };
    match tokio::time::timeout(Duration::from_secs(30), search).await {
        Ok(result) => result?,
        Err(_) => results.timed_out = true,
    }
    Ok(results)
}

pub(super) struct Search {
    pub(super) side: Side,
    generation: u64,
    root: PathBuf,
    query: Entity<Editor>,
    hidden: bool,
    job: Option<Task<()>>,
    matches: Option<Matches>,
    error: Option<String>,
    _edits: Subscription,
}

impl Search {
    fn clear(&mut self) {
        self.job = None;
        self.matches = None;
        self.error = None;
    }
    fn current(&self, pane: &Pane) -> bool {
        pane.endpoint.active() && self.generation == pane.generation
    }
}

impl FileBrowser {
    pub(super) fn open_search(
        &mut self,
        side: Side,
        root: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let pane = self.pane(side);
        if !pane.ready() {
            return;
        }
        let query = field(
            &pane.filter.read(cx).text(cx),
            t("File or folder name"),
            window,
            cx,
        );
        let edits = cx.subscribe(&query, |this, editor, event: &EditorEvent, cx| {
            if let Some(search) = this.search.as_mut()
                && search.query == editor
                && matches!(event, EditorEvent::Edited { .. })
            {
                search.clear();
                cx.notify();
            }
        });
        let search = Search {
            side,
            generation: pane.generation,
            root,
            hidden: pane.listing.hidden,
            query: query.clone(),
            job: None,
            matches: None,
            error: None,
            _edits: edits,
        };
        self.active = side;
        self.search = Some(search);
        window.focus(&query.focus_handle(cx), cx);
        cx.notify();
    }

    pub(super) fn run_search(&mut self, cx: &mut Context<Self>) {
        let Some(search) = &self.search else { return };
        let pane = self.pane(search.side);
        if !search.current(pane) || search.job.is_some() {
            return;
        }
        let endpoint = pane.endpoint.clone();
        let root = search.root.clone();
        let hidden = search.hidden;
        let query = search.query.read(cx).text(cx);
        let task = Tokio::spawn_result(
            cx,
            async move { find(&endpoint, &root, &query, hidden).await },
        );
        let Some(search) = &mut self.search else {
            return;
        };
        search.clear();
        search.job = Some(cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                let Some(search) = &this.search else { return };
                if !search.current(this.pane(search.side)) {
                    this.search = None;
                } else if let Some(search) = &mut this.search {
                    search.job = None;
                    match result {
                        Ok(matches) => search.matches = Some(matches),
                        Err(error) => search.error = Some(message(&error)),
                    }
                }
                cx.notify();
            })
            .log_err();
        }));
        cx.notify();
    }

    fn reveal_match(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(search) = &self.search else { return };
        let side = search.side;
        if !search.current(self.pane(side)) {
            return;
        }
        let Some(entry) = search
            .matches
            .as_ref()
            .and_then(|matches| matches.entries.get(index))
        else {
            return;
        };
        let path = entry.path.clone();
        let Some(parent) = path.parent() else { return };
        self.search = None;
        let pane = self.pane_mut(side);
        pane.reset_filter(window, cx);
        pane.change(parent.to_owned(), true);
        window.focus(&self.focus, cx);
        self.refresh_to(side, false, Some(path), cx);
        cx.emit(());
    }

    pub(super) fn search_view(&self, search: &Search, cx: &Context<Self>) -> impl IntoElement {
        let pane = self.pane(search.side);
        let target = format!("{} · {}", machine(&pane.endpoint), display(&search.root));
        let busy = search.job.is_some();
        let enabled = !search.query.read(cx).is_empty(cx) && search.current(pane);
        let title = h_flex()
            .w_full()
            .gap_2()
            .child(Icon::new(IconName::FolderSearch).size(IconSize::Small))
            .child(
                div()
                    .id("search-root")
                    .min_w_0()
                    .flex_1()
                    .tooltip(Tooltip::text(target.clone()))
                    .child(Label::new(target).single_line().truncate()),
            )
            .child(
                IconButton::new("close-search", IconName::Close)
                    .aria_label(t("Close search"))
                    .tooltip(Tooltip::text(t("Close search")))
                    .on_click(cx.listener(|this, _, window, cx| this.dismiss(window, cx))),
            );
        let run = Button::new("run-search", if busy { t("Cancel") } else { t("Search") })
            .disabled(!busy && !enabled)
            .style(ButtonStyle::Filled)
            .on_click(cx.listener(|this, _, _, cx| {
                if let Some(search) = this.search.as_mut()
                    && search.job.is_some()
                {
                    search.clear();
                    cx.notify();
                } else {
                    this.run_search(cx);
                }
            }));
        let input = h_flex()
            .w_full()
            .gap_1()
            .child(
                div()
                    .min_w_0()
                    .flex_1()
                    .rounded_md()
                    .px_2()
                    .py_1()
                    .border_1()
                    .border_color(cx.theme().colors().border)
                    .bg(cx.theme().colors().panel_background)
                    .child(search.query.clone()),
            )
            .child(run);
        let limits =
            t("Name search · 8 levels · 512 folders · 20,000 entries · 250 results · 30 seconds");
        let mut body = v_flex()
            .flex_1()
            .min_h_0()
            .w_full()
            .gap_2()
            .p_2()
            .child(title)
            .child(input)
            .child(
                Label::new(limits)
                    .size(LabelSize::XSmall)
                    .color(Color::Muted),
            );
        if busy {
            body = body.child(Label::new(t("Searching subfolders…")).color(Color::Muted));
        }
        if let Some(error) = &search.error {
            body = body.child(
                Label::new(error.clone())
                    .size(LabelSize::Small)
                    .color(Color::Error),
            );
        }
        if let Some(matches) = &search.matches {
            let count = matches.entries.len();
            let mut status = format!(
                "{} {count} · {} {}",
                t("Matches"),
                t("Checked"),
                matches.visited
            );
            if matches.timed_out {
                status.push_str(&format!(" · {}", t("Time limit reached. Partial results.")));
            } else if matches.truncated {
                status.push_str(&format!(
                    " · {}",
                    t("Search limit reached. Partial results.")
                ));
            }
            if matches.unreadable > 0 {
                status.push_str(&format!(
                    " · {} {}",
                    t("Unreadable folders"),
                    matches.unreadable
                ));
            }
            let incomplete = matches.timed_out || matches.truncated || matches.unreadable > 0;
            body = body.child(
                Label::new(status)
                    .size(LabelSize::Small)
                    .color(if incomplete {
                        Color::Warning
                    } else {
                        Color::Muted
                    }),
            );
            if count > 0 {
                body = body.child(
                    uniform_list(
                        "server-name-results",
                        count,
                        cx.processor(|this, range: std::ops::Range<usize>, _, cx| {
                            range
                                .filter_map(|index| {
                                    let search = this.search.as_ref()?;
                                    let entry = search.matches.as_ref()?.entries.get(index)?;
                                    let relative = entry.path.strip_prefix(&search.root).ok()?;
                                    Some(
                                        h_flex()
                                            .id(("match", index))
                                            .w_full()
                                            .h_7()
                                            .gap_1()
                                            .px_1()
                                            .rounded_sm()
                                            .cursor_pointer()
                                            .hover(|style| {
                                                style.bg(cx.theme().colors().element_hover)
                                            })
                                            .child(view::icon(entry, cx).size(IconSize::Small))
                                            .child(
                                                div().min_w_0().flex_1().child(
                                                    Label::new(display(relative))
                                                        .size(LabelSize::Small)
                                                        .truncate()
                                                        .single_line(),
                                                ),
                                            )
                                            .child(
                                                Icon::new(IconName::ArrowRight)
                                                    .size(IconSize::XSmall)
                                                    .color(Color::Muted),
                                            )
                                            .tooltip(Tooltip::text(format!(
                                                "{} · {}",
                                                t("Show in folder"),
                                                display(&entry.path)
                                            )))
                                            .on_click(cx.listener(move |this, _, window, cx| {
                                                this.reveal_match(index, window, cx)
                                            })),
                                    )
                                })
                                .collect()
                        }),
                    )
                    .flex_1()
                    .w_full()
                    .min_h_0(),
                );
            }
        }
        body
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn search_stays_under_root_and_reports_depth_cutoff() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let base = temp.path().canonicalize()?;
        let root = base.join("root");
        let local = Endpoint::local();
        std::fs::create_dir_all(root.join("sub"))?;
        std::fs::create_dir_all(root.join(".hidden"))?;
        std::fs::write(root.join("sub/AnSwer.txt"), "")?;
        std::fs::write(root.join(".hidden/answer.bak"), "")?;
        std::fs::write(base.join("answer.outside"), "")?;
        #[cfg(unix)]
        std::os::unix::fs::symlink(&base, root.join("link"))?;
        let plain = find(&local, &root, "answer", false).await?;
        assert_eq!(plain.entries.len(), 1);
        assert_eq!(
            plain.entries.first().map(|entry| entry.path.clone()),
            Some(root.join("sub/AnSwer.txt"))
        );
        assert!(!plain.truncated);
        assert_eq!(find(&local, &root, "ANSWER", true).await?.entries.len(), 2);
        let mut nested = root.clone();
        for _ in 0..MAX_DEPTH {
            nested.push("next");
        }
        std::fs::create_dir_all(&nested)?;
        std::fs::write(nested.join("answer.txt"), "")?;
        let bounded = find(&local, &root, "answer", false).await?;
        assert_eq!(bounded.entries.len(), 1);
        assert!(bounded.truncated);
        assert!(find(&local, &root, " ", false).await.is_err());
        assert!(
            find(&local, &base.join("missing"), "test", false)
                .await
                .is_err()
        );
        Ok(())
    }

    #[tokio::test]
    async fn search_distinguishes_complete_and_partial_results() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        for index in 0..MAX_MATCHES {
            std::fs::write(root.join(format!("result-{index}")), "")?;
        }
        let local = Endpoint::local();
        let all = find(&local, &root, "result", false).await?;
        assert_eq!(all.entries.len(), MAX_MATCHES);
        assert!(!all.truncated);
        std::fs::write(root.join("result-extra"), "")?;
        let partial = find(&local, &root, "result", false).await?;
        assert_eq!(partial.entries.len(), MAX_MATCHES);
        assert!(partial.truncated);
        Ok(())
    }

    #[gpui::test]
    async fn search_cancel_navigate_reveal_and_restore_only_browse(cx: &mut gpui::TestAppContext) {
        let temp = tempfile::tempdir().expect("temporary root");
        let root = temp.path().canonicalize().expect("root");
        let left = root.join("project");
        let right = root.join("outputs");
        let nested = right.join("nested");
        let file = nested.join("result.txt");
        std::fs::create_dir(&left).expect("project directory");
        std::fs::create_dir_all(&nested).expect("nested directory");
        std::fs::write(&file, b"fixture").expect("fixture");
        cx.executor().allow_parking();
        cx.update(|cx| {
            let settings = settings::SettingsStore::test(cx);
            cx.set_global(settings);
            cx.set_global(db::AppDatabase::test_new());
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            editor::init(cx);
            gpui_tokio::init(cx);
            let queue = cx.new(|cx| Queue::new_at(root.join("history"), cx));
            let registry = cx.new(|_| crate::Registry {
                generation: 0,
                queue,
                catalog: Default::default(),
                loaded: true,
                saving: false,
                error: None,
                right: false,
            });
            cx.set_global(crate::Servers(registry));
        });
        let files = fs::FakeFs::new(cx.executor());
        files
            .insert_tree(&left, serde_json::json!({"main.txt":"test"}))
            .await;
        let project = project::Project::test(files, [left.as_path()], cx).await;
        let (multi, cx) = cx
            .add_window_view(|window, cx| workspace::MultiWorkspace::test_new(project, window, cx));
        let workspace = multi.read_with(cx, |multi, _| multi.workspace().clone());
        workspace.update_in(cx, crate::add_to_workspace);
        let panel = workspace
            .read_with(cx, |workspace, cx| workspace.panel::<ServerPanel>(cx))
            .expect("panel");
        cx.update(|window, cx| {
            assert_eq!(panel.read(cx).initial_local(cx), left);
            super::super::open(
                panel.downgrade(),
                Endpoint::local(),
                Some(right.clone()),
                window,
                cx,
            );
        });
        cx.run_until_parked();
        let browser = workspace
            .read_with(cx, |workspace, cx| {
                workspace.active_item_as::<FileBrowser>(cx)
            })
            .expect("browser");
        cx.condition(&browser, |this, _| this.left.ready() && this.right.ready())
            .await;
        browser.update_in(cx, |this, window, cx| this.folder_pair(false, window, cx));
        cx.condition(&browser, |this, _| this.pair_job.is_none())
            .await;
        let open_query =
            |this: &mut FileBrowser, window: &mut Window, cx: &mut Context<FileBrowser>| {
                this.open_search(Side::Right, right.clone(), window, cx);
                this.search
                    .as_ref()
                    .expect("search")
                    .query
                    .update(cx, |editor, cx| editor.set_text("result", window, cx));
            };
        browser.update_in(cx, open_query);
        browser.update(cx, |this, cx| {
            this.run_search(cx);
            let search = this.search.as_mut().expect("search");
            assert!(search.job.is_some());
            search.clear();
        });
        cx.run_until_parked();
        browser.update(cx, |this, cx| {
            assert!(
                this.search
                    .as_ref()
                    .is_some_and(|search| search.matches.is_none())
            );
            this.run_search(cx);
            this.navigate(Side::Right, nested.clone(), cx);
            assert!(this.search.is_none());
        });
        cx.condition(&browser, |this, _| this.right.ready()).await;
        browser.update(cx, |this, cx| this.history(Side::Right, true, cx));
        cx.condition(&browser, |this, _| this.right.ready()).await;
        browser.update_in(cx, open_query);
        browser.update(cx, |this, cx| this.run_search(cx));
        cx.condition(&browser, |this, _| {
            this.search
                .as_ref()
                .is_some_and(|search| search.job.is_none())
        })
        .await;
        browser.update_in(cx, |this, window, cx| this.reveal_match(0, window, cx));
        cx.condition(&browser, |this, _| this.right.ready()).await;
        browser.update_in(cx, |this, window, cx| {
            assert_eq!(this.right.folder, nested);
            assert!(this.right.listing.selection.contains(&file));
            this.folder_pair(true, window, cx);
        });
        cx.condition(&browser, |this, _| {
            this.pair_job.is_none() && this.left.ready() && this.right.ready()
        })
        .await;
        browser.read_with(cx, |this, cx| {
            assert_eq!(this.left.folder, left);
            assert_eq!(this.right.folder, right);
            assert!(!this.queue.read(cx).active_for("local"));
            assert_eq!(this.queue.read(cx).revision(), 0);
        });
    }
}
