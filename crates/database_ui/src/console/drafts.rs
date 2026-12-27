use super::*;
use gpui::{DismissEvent, PathPromptOptions, WeakEntity};
use std::{
    fs::File,
    io::{Read as _, Write as _},
    path::Path,
};
use ui::{ContextMenu, ContextMenuEntry, PopoverMenu, t};

const MAX_DRAFT: usize = 1024 * 1024;
const SIZE_ERROR: &str = "Choose a regular UTF-8 .sql file up to 1 MiB";

fn sql_path(path: &Path) -> bool {
    path.extension()
        .is_some_and(|suffix| suffix.eq_ignore_ascii_case("sql"))
}

fn valid_name(name: &str) -> bool {
    name.chars().count() <= 80
        && !name.chars().any(|ch| {
            ch.is_control() || matches!(ch,'\u{202a}'..='\u{202e}'|'\u{2066}'..='\u{2069}')
        })
}

fn read(path: &Path) -> Result<(String, String), &'static str> {
    if !sql_path(path) {
        return Err(SIZE_ERROR);
    }
    let selected = path.symlink_metadata().map_err(|_| SIZE_ERROR)?;
    if !selected.is_file() || selected.len() > MAX_DRAFT as u64 {
        return Err(SIZE_ERROR);
    }
    let file = File::open(path).map_err(|_| SIZE_ERROR)?;
    let opened = file.metadata().map_err(|_| SIZE_ERROR)?;
    if !opened.is_file()
        || opened.len() != selected.len()
        || !path
            .symlink_metadata()
            .is_ok_and(|current| current.is_file())
    {
        return Err(SIZE_ERROR);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if (selected.dev(), selected.ino()) != (opened.dev(), opened.ino()) {
            return Err(SIZE_ERROR);
        }
    }
    let mut text = String::new();
    file.take(MAX_DRAFT as u64 + 1)
        .read_to_string(&mut text)
        .map_err(|_| SIZE_ERROR)?;
    if text.len() > MAX_DRAFT || text.contains('\0') {
        return Err(SIZE_ERROR);
    }
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| valid_name(name))
        .unwrap_or_else(|| t("Query"));
    if text.starts_with('\u{feff}') {
        text.remove(0);
    }
    Ok((name.to_owned(), text))
}

fn notify(message: &str, window: &mut Window, cx: &mut App) {
    drop(window.prompt(gpui::PromptLevel::Warning, t(message), None, &[t("OK")], cx));
}

impl DatabasePanel {
    pub(crate) fn open_draft(
        panel: Entity<Self>,
        source: Source,
        window: &mut Window,
        cx: &mut App,
    ) {
        let Ok((origin, _)) = panel.read(cx).query_session(&source) else {
            notify("Data source changed or disconnected", window, cx);
            return;
        };
        let dialog = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some(t("Open SQL as draft…").into()),
        });
        window
            .spawn(cx, async move |cx| {
                let result = async {
                    let Some(paths) = dialog
                        .await
                        .map_err(|_| SIZE_ERROR)?
                        .map_err(|_| SIZE_ERROR)?
                    else {
                        return Ok(None);
                    };
                    let Some(path) = paths.into_iter().next() else {
                        return Ok(None);
                    };
                    cx.background_spawn(async move { read(&path) })
                        .await
                        .map(Some)
                }
                .await;
                if matches!(&result,Ok(Some((_,text))) if text.contains('\r')){
                    let Ok(answer)=cx.update(|window,cx|window.prompt(
                        gpui::PromptLevel::Warning,t("Open with LF line endings?"),
                        Some(t("The SQL editor converts CRLF and CR to LF. This can change multiline string values.")),
                        &[t("Cancel"),t("Open")],cx
                    )) else {return};
                    if answer.await!=Ok(1){return;}
                }
                cx.update(|window, cx| match result {
                    Ok(Some((name, text))) if origin.active() => {
                        open_at(
                            panel,
                            source,
                            Operation::Query(text),
                            None,
                            Some(navigation::DefinitionAt::DraftName(name)),
                            window,
                            cx,
                        );
                    }
                    Ok(None) => {}
                    Ok(Some(_)) => notify("Data source changed or disconnected", window, cx),
                    Err(error) => notify(error, window, cx),
                })
                .log_err();
            })
            .detach();
    }
}

fn write(path: &Path, text: &str) -> Result<tempfile::NamedTempFile, &'static str> {
    if !sql_path(path) {
        return Err(t("Choose a new .sql file"));
    }
    let mut file = transfer::new_file(path)?;
    file.write_all(text.as_bytes())
        .and_then(|_| file.as_file().sync_all())
        .map_err(|_| t("Cannot save SQL draft"))?;
    Ok(file)
}

fn save(view: &Entity<Console>, window: &mut Window, cx: &mut App) {
    let editor = &view.read(cx).editor;
    if editor.read(cx).buffer().read(cx).len(cx).0 > MAX_DRAFT {
        notify(SIZE_ERROR, window, cx);
        return;
    }
    let text = editor.read(cx).text(cx);
    let name = view
        .read(cx)
        .query_name
        .clone()
        .filter(|name| !name.contains(['/', '\\']) && sql_path(Path::new(name)))
        .unwrap_or_else(|| "query.sql".to_owned());
    let prompt = window.prompt(
        gpui::PromptLevel::Info, t("Save SQL draft as…"),
        Some(t("The new file will contain the entire editor text, including literals and comments. Check it for sensitive values.")),
        &[t("Cancel"),t("Choose destination…")], cx,
    );
    let weak = view.downgrade();
    window
        .spawn(cx, async move |cx| {
            if prompt.await != Ok(1) {
                return;
            }
            let result = async {
                let picker = cx
                    .update(|_, cx| {
                        cx.prompt_for_new_path(
                            &std::env::home_dir().unwrap_or_default(),
                            Some(&name),
                        )
                    })
                    .map_err(|_| t("Cannot save SQL draft"))?;
                let Some(path) = picker
                    .await
                    .map_err(|_| t("Cannot save SQL draft"))?
                    .map_err(|_| t("Cannot save SQL draft"))?
                else {
                    return Ok(None);
                };
                let (file, path) = cx
                    .background_spawn({
                        let text = text.clone();
                        async move { write(&path, &text).map(|file| (file, path)) }
                    })
                    .await?;
                if !weak
                    .read_with(cx, |view, cx| view.editor.read(cx).text(cx) == text)
                    .unwrap_or(false)
                {
                    return Err(t("The draft changed before saving. Save again."));
                }
                cx.background_spawn(async move { transfer::persist_new(file, &path) })
                    .await?;
                Ok(Some(()))
            }
            .await;
            cx.update(|window, cx| match result {
                Ok(Some(())) => {
                    weak.update(cx, |view, cx| {
                        view.panel.update(cx, |panel, cx| {
                            panel.status = Some((t("SQL draft saved").to_owned(), Color::Success));
                            cx.notify();
                        });
                    })
                    .log_err();
                }
                Ok(None) => {}
                Err(error) => notify(error, window, cx),
            })
            .log_err();
        })
        .detach();
}

impl Console {
    pub(super) fn draft_menu(&self, cx: &Context<Self>) -> impl IntoElement {
        let target = cx.weak_entity();
        let panel = self.panel.clone();
        let source = self.source.clone();
        let managed = self.query_number.is_some();
        PopoverMenu::new("query-files")
            .trigger_with_tooltip(
                tool("query-file", IconName::File, t("SQL drafts")),
                Tooltip::text(t("SQL drafts")),
            )
            .menu(move |window, cx| {
                let (panel, source) = (panel.clone(), source.clone());
                Some(ContextMenu::build(window, cx, |menu, _, _| {
                    let menu = menu.item(
                        ContextMenuEntry::new(t("Open SQL as draft…"))
                            .icon(IconName::FolderOpen)
                            .handler(move |window, cx| {
                                DatabasePanel::open_draft(panel.clone(), source.clone(), window, cx)
                            }),
                    );
                    entries(menu, target.clone(), managed)
                }))
            })
    }
}

pub(super) fn window_entries(menu: ContextMenu, view: WeakEntity<Console>) -> ContextMenu {
    entries(menu, view, true)
}

fn duplicate(copy: &WeakEntity<Console>, window: &mut Window, cx: &mut App) {
    let Some(view) = copy.upgrade() else { return };
    let view = view.read(cx);
    if !view.target_active(cx) {
        notify("Data source changed or disconnected", window, cx);
        return;
    }
    let panel = view.panel.clone();
    let source = view.source.clone();
    let text = view.editor.read(cx).text(cx);
    let name = view
        .query_name
        .clone()
        .map(navigation::DefinitionAt::DraftName);
    open_at(
        panel,
        source,
        Operation::Query(text),
        None,
        name,
        window,
        cx,
    );
}

fn entries(menu: ContextMenu, view: WeakEntity<Console>, managed: bool) -> ContextMenu {
    let rename = view.clone();
    let copy = view.clone();
    menu.item(
        ContextMenuEntry::new(t("Save SQL draft as…"))
            .icon(IconName::Download)
            .handler(move |window, cx| {
                if let Some(view) = view.upgrade() {
                    save(&view, window, cx);
                }
            }),
    )
    .item(
        ContextMenuEntry::new(t("Duplicate query"))
            .icon(IconName::Copy)
            .handler(move |window, cx| {
                duplicate(&copy, window, cx);
            }),
    )
    .when(managed, |menu| {
        menu.item(
            ContextMenuEntry::new(t("Rename query…"))
                .icon(IconName::Pencil)
                .handler(move |window, cx| {
                    rename_dialog(rename.clone(), None, window, cx);
                }),
        )
    })
}

pub(super) fn rename_result(
    target: WeakEntity<Console>,
    id: usize,
    label: String,
    window: &mut Window,
    cx: &mut App,
) {
    rename_dialog(target, Some((id, label)), window, cx);
}

fn rename_dialog(
    target: WeakEntity<Console>,
    result: Option<(usize, String)>,
    window: &mut Window,
    cx: &mut App,
) {
    window.defer(cx, move |window, cx| {
        let Some(view) = target.upgrade() else { return };
        let Some(workspace) = view.read(cx).panel.read(cx).workspace.upgrade() else {
            return;
        };
        let (result_id, name) = match result {
            Some((id, name)) => (Some(id), name),
            None => (None, view.read(cx).query_name.clone().unwrap_or_default()),
        };
        workspace.update(cx, |workspace, cx| {
            workspace.toggle_modal(window, cx, |window, cx| {
                let input = cx.new(|cx| {
                    let mut editor = Editor::single_line(window, cx);
                    editor.set_text(name, window, cx);
                    editor.set_placeholder_text(
                        if result_id.is_some() {
                            t("Results")
                        } else {
                            t("Query")
                        },
                        window,
                        cx,
                    );
                    editor.set_show_edit_predictions(Some(false), window, cx);
                    editor
                });
                Rename {
                    input,
                    target,
                    result_id,
                    invalid: false,
                }
            })
        });
    });
}

struct Rename {
    result_id: Option<usize>,
    input: Entity<Editor>,
    target: WeakEntity<Console>,
    invalid: bool,
}

impl Rename {
    fn confirm(&mut self, cx: &mut Context<Self>) {
        let name = self.input.read(cx).text(cx);
        if !valid_name(&name) {
            self.invalid = true;
            cx.notify();
            return;
        }
        self.target
            .update(cx, |view, cx| {
                let name = name.trim();
                let name = (!name.is_empty()).then(|| name.to_owned());
                if let Some(id) = self.result_id {
                    view.rename_result(id, name, cx);
                } else {
                    view.query_name = name;
                    cx.notify();
                }
            })
            .log_err();
        cx.emit(DismissEvent);
    }
}

impl workspace::ModalView for Rename {}
impl EventEmitter<DismissEvent> for Rename {}
impl Focusable for Rename {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.input.focus_handle(cx)
    }
}
impl Render for Rename {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .key_context("DatabaseRenameQuery")
            .elevation_2(cx)
            .w(rems(27.))
            .max_w(window.viewport_size().width - px(24.))
            .p_3()
            .gap_2()
            .on_action(cx.listener(|this, _: &menu::Confirm, _, cx| this.confirm(cx)))
            .on_action(cx.listener(|_, _: &menu::Cancel, _, cx| cx.emit(DismissEvent)))
            .child(
                Label::new(if self.result_id.is_some() {
                    t("Rename result…")
                } else {
                    t("Rename query…")
                })
                .weight(gpui::FontWeight::MEDIUM),
            )
            .child(h_flex().child(crate::connection::input(&self.input, cx)))
            .when(self.invalid, |body| {
                body.child(Label::new(t("Enter a name of up to 80 characters")).color(Color::Error))
            })
            .child(
                h_flex()
                    .gap_2()
                    .justify_end()
                    .child(
                        Button::new("cancel-rename", t("Cancel"))
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(DismissEvent))),
                    )
                    .child(
                        Button::new("rename", t("Rename"))
                            .style(ButtonStyle::Filled)
                            .on_click(cx.listener(|this, _, _, cx| this.confirm(cx))),
                    ),
            )
    }
}

#[cfg(all(test, target_os = "macos"))]
pub(super) fn visual_rename(
    workspace: &Entity<workspace::Workspace>,
    cx: &mut gpui::HeadlessAppContext,
    handle: gpui::AnyWindowHandle,
    output: &Path,
) -> anyhow::Result<()> {
    use crate::search::visual::capture;
    use anyhow::Context as _;
    cx.run_until_parked();
    let dialog = workspace
        .read_with(&*cx, |workspace, cx| workspace.active_modal::<Rename>(cx))
        .context("Missing rename dialog")?;
    cx.update_window(handle, |_, window, cx| {
        dialog
            .read(cx)
            .input
            .clone()
            .update(cx, |editor, cx| editor.set_text("客户核对", window, cx));
    })?;
    capture(cx, handle, output, "query-rename")?;
    dialog.update(cx, |dialog, cx| dialog.confirm(cx));
    cx.run_until_parked();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::execution::tests::sqlite_console;
    use super::*;
    use std::time::Duration;

    #[test]
    fn draft_files_reject_non_sql_invalid_bytes_links_and_overwrites() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let original = directory.path().join("用户.SQL");
        let text = "SELECT '李尧';\n";
        std::fs::write(&original, format!("\u{feff}{text}"))?;
        assert_eq!(read(&original), Ok(("用户.SQL".into(), text.into())));
        assert!(write(&original, "replacement").is_err());
        assert!(write(&directory.path().join("not-a-script.txt"), text).is_err());
        assert!(!valid_name("invisible\u{202e}"));
        for (name, data) in [
            ("binary.sql", vec![0xff]),
            ("null.sql", vec![0]),
            ("huge.sql", vec![b'x'; MAX_DRAFT + 1]),
        ] {
            let file = directory.path().join(name);
            std::fs::write(&file, data)?;
            assert!(read(&file).is_err());
        }
        #[cfg(unix)]
        {
            let link = directory.path().join("copy.sql");
            std::os::unix::fs::symlink(&original, &link)?;
            assert!(read(&link).is_err());
            assert!(write(&link, "replacement").is_err());
        }
        Ok(())
    }

    #[gpui::test]
    async fn drafts_save_and_reopen_without_running_or_sharing_state(
        cx: &mut gpui::TestAppContext,
    ) {
        let directory = tempfile::tempdir().expect("fixture");
        let (view, cx) = sqlite_console(cx, &directory, database_core::Grant::None).await;
        let path = directory.path().join("inventory.sql");
        let text = "SELECT '李尧';\nSELECT 42;";
        let (panel, source) = view.update_in(cx, |view, window, cx| {
            view.editor
                .update(cx, |editor, cx| editor.set_text(text, window, cx));
            (view.panel.clone(), view.source.clone())
        });
        let workspace = panel
            .read_with(cx, |state, _| state.workspace.upgrade())
            .expect("workspace");
        cx.update(|window, cx| save(&view, window, cx));
        cx.simulate_prompt_answer("Cancel");
        cx.run_until_parked();
        assert!(!path.exists());
        cx.update(|window, cx| save(&view, window, cx));
        cx.simulate_prompt_answer("Choose destination…");
        cx.run_until_parked();
        cx.simulate_new_path_selection(|_| Some(path.clone()));
        let deadline = Instant::now() + Duration::from_secs(12);
        while !path.exists() {
            cx.run_until_parked();
            assert!(Instant::now() < deadline);
            std::thread::yield_now();
        }
        assert_eq!(std::fs::read_to_string(&path).expect("saved"), text);
        let legacy = directory.path().join("windows.sql");
        std::fs::write(&legacy, "SELECT 'a\r\nb';").expect("CRLF fixture");
        cx.update(|window, cx| {
            DatabasePanel::open_draft(panel.clone(), source.clone(), window, cx)
        });
        cx.simulate_path_prompt_response(|_| Some(vec![legacy]));
        while !cx.has_pending_prompt() {
            cx.run_until_parked();
            assert!(Instant::now() < deadline);
            std::thread::yield_now();
        }
        cx.simulate_prompt_answer("Cancel");
        cx.run_until_parked();
        assert_eq!(
            workspace.read_with(cx, |workspace, cx| workspace.active_item_as::<Console>(cx)),
            Some(view.clone())
        );
        cx.update(|window, cx| DatabasePanel::open_draft(panel, source, window, cx));
        cx.simulate_path_prompt_response(|_| Some(vec![path]));
        let active = |cx: &mut gpui::VisualTestContext| {
            workspace
                .read_with(cx, |workspace, cx| workspace.active_item_as::<Console>(cx))
                .expect("active query")
        };
        while active(cx) == view {
            cx.run_until_parked();
            assert!(Instant::now() < deadline);
            std::thread::yield_now();
        }
        let opened = active(cx);
        opened.read_with(cx, |view, cx| {
            assert_eq!(view.editor.read(cx).text(cx), text);
            assert_eq!(view.query_name.as_deref(), Some("inventory.sql"));
            assert!(view.page.is_none() && view.running.is_none() && !view.execution.manual());
        });
        cx.update(|window, cx| duplicate(&opened.downgrade(), window, cx));
        cx.run_until_parked();
        let copy = active(cx);
        assert_ne!(opened, copy);
        copy.update_in(cx, |view, window, cx| {
            assert_eq!(view.editor.read(cx).text(cx), text);
            view.editor
                .update(cx, |editor, cx| editor.set_text("SELECT 7", window, cx));
        });
        assert_eq!(
            opened.read_with(cx, |view, cx| view.editor.read(cx).text(cx)),
            text
        );
        assert!(!cx.has_pending_prompt());
    }
}
