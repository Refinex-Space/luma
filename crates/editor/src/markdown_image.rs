use super::*;
use fs::Fs;
use gpui::PathPromptOptions;
use url::Url;

enum ImageInput {
    Files(Vec<PathBuf>),
    Clipboard { bytes: Vec<u8>, extension: String },
}

impl Editor {
    pub(super) fn choose_markdown_image(
        &mut self,
        insertion: Range<multi_buffer::Anchor>,
        transaction: Option<markdown_actions::SlashTransaction>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(document) = self.target_file_abs_path(cx).filter(|_| {
            self.project
                .as_ref()
                .is_none_or(|project| project.read(cx).is_local())
        }) else {
            drop(window.prompt(
                gpui::PromptLevel::Info,
                ui::t("Save the document locally to choose an image."),
                Some(ui::t("You can also enter a Markdown image link directly.")),
                &[gpui::PromptButton::ok(ui::t("OK"))],
                cx,
            ));
            return;
        };
        let selection = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: Some(ui::t("Insert Image").into()),
        });
        self.insert_markdown_images(
            document,
            insertion,
            transaction,
            async move { Ok(ImageInput::Files(selection.await??.unwrap_or_default())) },
            window,
            cx,
        );
    }

    pub fn insert_dropped_markdown_images(
        &mut self,
        paths: &[PathBuf],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if !self.can_use_markdown_tools(cx)
            || !self
                .project()
                .is_some_and(|project| project.read(cx).is_local())
            || paths.is_empty()
            || paths
                .iter()
                .any(|path| supported_image_extension(path).is_err())
        {
            return false;
        }
        let Some(document) = self.target_file_abs_path(cx) else {
            return false;
        };
        let Some(map) = self.last_position_map.clone() else {
            return false;
        };
        let display = self.display_snapshot(cx);
        let position = map
            .point_for_position(window.mouse_position())
            .nearest_valid
            .to_offset(&display, Bias::Left);
        let anchor = display.buffer_snapshot().anchor_after(position);
        let files = paths.to_vec();
        self.insert_markdown_images(
            document,
            anchor..anchor,
            None,
            async move { Ok(ImageInput::Files(files)) },
            window,
            cx,
        );
        true
    }

    pub(super) fn paste_markdown_image_paths(
        &mut self,
        paths: &[PathBuf],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if !self.can_use_markdown_tools(cx)
            || !self
                .project()
                .is_some_and(|project| project.read(cx).is_local())
            || paths.is_empty()
            || paths
                .iter()
                .any(|path| supported_image_extension(path).is_err())
        {
            return false;
        }
        let Some(document) = self.target_file_abs_path(cx) else {
            return false;
        };
        let range = self.selections.newest_anchor().range();
        let files = paths.to_vec();
        self.insert_markdown_images(
            document,
            range,
            None,
            async move { Ok(ImageInput::Files(files)) },
            window,
            cx,
        );
        true
    }

    pub(super) fn paste_markdown_image_asset(
        &mut self,
        image: &gpui::Image,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if EditorSettings::get_global(cx)
            .markdown_image_asset_directory
            .is_empty()
            || !self.can_use_markdown_tools(cx)
            || !self
                .project()
                .is_some_and(|project| project.read(cx).is_local())
        {
            return false;
        }
        let Some(document) = self.target_file_abs_path(cx) else {
            return false;
        };
        let range = self.selections.newest_anchor().range();
        let input = ImageInput::Clipboard {
            bytes: image.bytes.clone(),
            extension: image.format.extension().to_owned(),
        };
        self.insert_markdown_images(document, range, None, async move { Ok(input) }, window, cx);
        true
    }

    fn insert_markdown_images(
        &mut self,
        document: PathBuf,
        insertion: Range<multi_buffer::Anchor>,
        transaction: Option<markdown_actions::SlashTransaction>,
        selection: impl Future<Output = Result<ImageInput>> + 'static,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let buffer = self.active_buffer(cx);
        let snapshot = self.buffer.read(cx).snapshot(cx);
        let selected: String = snapshot.text_for_range(insertion.clone()).collect();
        let asset_directory = EditorSettings::get_global(cx)
            .markdown_image_asset_directory
            .clone();
        let fs = self
            .project()
            .map(|project| project.read(cx).fs().clone())
            .unwrap_or_else(|| <dyn Fs>::global(cx));
        let task = cx.spawn_in(window, async move |editor, cx| {
            let input = selection.await?;
            if matches!(&input, ImageInput::Files(paths) if paths.is_empty()) {
                return Ok(());
            }
            let validate = |editor: &mut Editor, cx: &mut Context<Editor>| {
                let snapshot = editor.buffer.read(cx).snapshot(cx);
                anyhow::ensure!(
                    !editor.read_only(cx)
                        && editor.active_buffer(cx) == buffer
                        && editor.target_file_abs_path(cx).as_ref() == Some(&document)
                        && snapshot.can_resolve(&insertion.start)
                        && snapshot.can_resolve(&insertion.end)
                        && snapshot
                            .text_for_range(insertion.clone())
                            .collect::<String>()
                            == selected,
                    ui::t("The target text changed while choosing the image. Select it again.")
                );
                anyhow::Ok(())
            };
            // The picker can outlive its document's write permission. Check before creating
            // any assets, then check again before committing the link after asynchronous I/O.
            editor.update(cx, validate)??;
            let target = document.clone();
            let reference = cx
                .background_spawn(async move {
                    match input {
                        ImageInput::Files(paths) => {
                            let mut references = Vec::with_capacity(paths.len());
                            for path in paths {
                                references.push(
                                    import_image_reference(
                                        fs.as_ref(),
                                        &target,
                                        &path,
                                        &asset_directory,
                                    )
                                    .await?,
                                );
                            }
                            Ok::<_, anyhow::Error>(references.join("\n\n"))
                        }
                        ImageInput::Clipboard { bytes, extension } => {
                            let directory =
                                resolve_asset_directory(fs.as_ref(), &target, &asset_directory)
                                    .await?;
                            let path = store_image(
                                fs.as_ref(),
                                &directory,
                                "screenshot",
                                &extension,
                                ImageData::Bytes(&bytes),
                            )
                            .await?;
                            markdown_image_reference(&target, &path)
                        }
                    }
                })
                .await?;
            if reference.is_empty() {
                return Ok(());
            }
            editor.update_in(cx, |editor, window, cx| {
                validate(editor, cx)?;
                editor.apply_markdown_insertion(transaction, window, cx, |editor, _, cx| {
                    editor.edit([(insertion.clone(), reference)], cx)
                });
                anyhow::Ok(())
            })?
        });
        self.detach_and_notify_err(task, window, cx);
    }
}

async fn import_image_reference(
    fs: &dyn Fs,
    document: &Path,
    image: &Path,
    directory: &str,
) -> Result<String> {
    let extension = supported_image_extension(image)?;
    if directory.is_empty() {
        return markdown_image_reference(document, image);
    }
    anyhow::ensure!(
        fs.is_file(image).await,
        ui::t("Choose an existing image file")
    );
    let destination = resolve_asset_directory(fs, document, directory).await?;
    let name = image
        .file_stem()
        .and_then(|name| name.to_str())
        .context(ui::t("Invalid image filename"))?;
    let source = fs.canonicalize(image).await?;
    if source.parent() == Some(fs.canonicalize(&destination).await?.as_path()) {
        return markdown_image_reference(
            document,
            &destination.join(
                source
                    .file_name()
                    .context(ui::t("Invalid image filename"))?,
            ),
        );
    }
    let target = store_image(fs, &destination, name, &extension, ImageData::Path(image)).await?;
    markdown_image_reference(document, &target)
}

impl Editor {
    pub fn validate_markdown_image_directory(directory: &str) -> Result<()> {
        if directory == "." || directory.is_empty() {
            return Ok(());
        }
        let directory = directory.strip_prefix("./").unwrap_or(directory);
        let folder = directory.strip_suffix('/').unwrap_or(directory);
        for segment in folder.split('/') {
            let base = segment
                .split('.')
                .next()
                .unwrap_or_default()
                .to_ascii_uppercase();
            let reserved = matches!(base.as_str(), "CON" | "PRN" | "AUX" | "NUL")
                || matches!(
                    base.as_bytes(),
                    [b'C', b'O', b'M', b'1'..=b'9'] | [b'L', b'P', b'T', b'1'..=b'9']
                );
            anyhow::ensure!(
                !reserved,
                ui::t("Choose a folder name supported on both macOS and Windows.")
            );
            anyhow::ensure!(
                !segment.is_empty()
                    && segment.trim() == segment
                    && !segment.ends_with('.')
                    && !segment.contains(['\\', ':', '<', '>', '"', '|', '?', '*'])
                    && !segment.chars().any(char::is_control),
                ui::t(
                    "Use a folder relative to the document, such as images/notes or {stem}.assets."
                )
            );
        }
        Ok(())
    }
}

async fn resolve_asset_directory(fs: &dyn Fs, document: &Path, directory: &str) -> Result<PathBuf> {
    let stem = document
        .file_stem()
        .and_then(|name| name.to_str())
        .context(ui::t("Missing document name"))?;
    let folder = directory.replace("{stem}", stem);
    Editor::validate_markdown_image_directory(&folder)?;
    let parent = document
        .parent()
        .context(ui::t("Save the document before importing images"))?;
    let root = fs.canonicalize(parent).await?;
    let mut destination = parent.to_owned();
    for part in Path::new(&folder).components() {
        match part {
            std::path::Component::CurDir => continue,
            std::path::Component::Normal(name) => destination.push(name),
            _ => anyhow::bail!(ui::t("Image folder must be relative to the document")),
        }
        fs.create_dir(&destination).await?;
        anyhow::ensure!(
            !fs.is_symlink(&destination).await?
                && fs.canonicalize(&destination).await?.starts_with(&root),
            ui::t(
                "Choose an image directory inside the document folder without symlinks or junctions"
            )
        );
    }
    Ok(destination)
}

enum ImageData<'a> {
    Path(&'a Path),
    Bytes(&'a [u8]),
}

async fn store_image(
    fs: &dyn Fs,
    destination: &Path,
    name: &str,
    extension: &str,
    input: ImageData<'_>,
) -> Result<PathBuf> {
    // Stage beside the final file so the no-overwrite rename also works across volumes.
    let temporary = destination.join(format!(".markdown-image-{}.tmp", uuid::Uuid::new_v4()));
    fs.create_file(&temporary, Default::default()).await?;
    let publish = async {
        match input {
            ImageData::Path(path) => {
                fs.copy_file(
                    path,
                    &temporary,
                    fs::CopyOptions {
                        overwrite: true,
                        ..Default::default()
                    },
                )
                .await?
            }
            ImageData::Bytes(bytes) => fs.write(&temporary, bytes).await?,
        }
        for suffix in 0u32.. {
            let file = if suffix == 0 {
                format!("{name}.{extension}")
            } else {
                format!("{name}-{suffix}.{extension}")
            };
            let target = destination.join(file);
            match fs.rename(&temporary, &target, Default::default()).await {
                Ok(()) => return Ok(target),
                Err(err)
                    if err
                        .downcast_ref::<std::io::Error>()
                        .is_some_and(|err| err.kind() == std::io::ErrorKind::AlreadyExists) =>
                {
                    continue;
                }
                Err(err) => return Err(err),
            }
        }
        anyhow::bail!(ui::t("No available filename for the image"))
    }
    .await;
    if publish.is_err() {
        fs.remove_file(
            &temporary,
            fs::RemoveOptions {
                ignore_if_not_exists: true,
                ..Default::default()
            },
        )
        .await
        .log_err();
    }
    publish
}

fn supported_image_extension(path: &Path) -> Result<String> {
    let extension = path
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    anyhow::ensure!(
        gpui::Img::extensions().contains(&extension.as_str()),
        ui::t("Choose a supported image file.")
    );
    Ok(extension)
}

fn markdown_image_reference(document: &Path, path: &Path) -> Result<String> {
    supported_image_extension(path)?;
    let document =
        Url::from_file_path(document).map_err(|_| anyhow!(ui::t("Invalid document path")))?;
    let image = Url::from_file_path(path).map_err(|_| anyhow!(ui::t("Invalid image path")))?;
    let destination = document
        .make_relative(&image)
        .context(ui::t("Choose an image on the same volume as the document"))?;
    anyhow::ensure!(
        document.join(&destination).ok().as_ref() == Some(&image),
        ui::t("Choose an image on the same volume or choose an image folder to copy it")
    );
    let alt = path
        .file_stem()
        .and_then(|name| name.to_str())
        .unwrap_or(ui::t("Image"))
        .replace('\\', "\\\\")
        .replace('[', "\\[")
        .replace(']', "\\]")
        .replace(['\r', '\n'], " ");
    Ok(format!(
        "![{alt}](<{}>)",
        destination.replace('<', "%3C").replace('>', "%3E")
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[gpui::test]
    async fn markdown_images_default_to_assert(cx: &mut gpui::TestAppContext) {
        use crate::{editor_tests::init_test, test::editor_test_context::EditorTestContext};

        init_test(cx, |_| {});
        let mut view = EditorTestContext::new(cx).await;
        let (fs, directory) = view.update_editor(|editor, _, cx| {
            let buffer = editor.active_buffer(cx).expect("document");
            buffer.update(cx, |buffer, cx| {
                buffer.set_language(
                    Some(Arc::new(Language::new(
                        language::LanguageConfig {
                            name: "Markdown".into(),
                            ..Default::default()
                        },
                        None,
                    ))),
                    cx,
                );
            });
            let directory = editor
                .target_file_abs_path(cx)
                .expect("document path")
                .with_file_name("assert");
            (
                editor.project().expect("project").read(cx).fs().clone(),
                directory,
            )
        });
        let image = gpui::Image::from_bytes(gpui::ImageFormat::Png, vec![1, 2, 3]);
        view.update_editor(|editor, window, cx| {
            editor.paste_item(&ClipboardItem::new_image(&image), window, cx);
        });
        view.run_until_parked();
        assert!(
            view.buffer_text().contains("assert/"),
            "{}",
            view.buffer_text()
        );
        assert_eq!(
            fs.load_bytes(&directory.join("screenshot.png"))
                .await
                .expect("created screenshot"),
            image.bytes
        );

        let selected = directory.with_file_name("photo.png");
        fs.write(&selected, &image.bytes)
            .await
            .expect("image source");
        view.set_state("ˇ");
        view.update_editor(|editor, window, cx| {
            let target = editor.selections.newest_anchor().range();
            editor.choose_markdown_image(target, None, window, cx);
        });
        cx.simulate_path_prompt_response(|_| Some(vec![selected.clone()]));
        view.run_until_parked();
        assert_eq!(view.buffer_text(), "![photo](<assert/photo.png>)");

        view.set_state("ˇ");
        view.update_editor(|editor, window, cx| {
            assert!(editor.insert_dropped_markdown_images(&[selected], window, cx));
        });
        view.run_until_parked();
        assert_eq!(view.buffer_text(), "![photo-1](<assert/photo-1.png>)");
        assert_eq!(
            fs.load_bytes(&directory.join("photo-1.png"))
                .await
                .expect("dropped image"),
            image.bytes
        );
    }

    #[gpui::test]
    async fn markdown_image_picker_rechecks_read_only_before_copy(cx: &mut gpui::TestAppContext) {
        use crate::{editor_tests::init_test, test::editor_test_context::EditorTestContext};

        init_test(cx, |_| {});
        let mut view = EditorTestContext::new(cx).await;
        view.set_state("ˇ");
        let (fs, document) = view.update_editor(|editor, window, cx| {
            let buffer = editor.active_buffer(cx).expect("document");
            buffer.update(cx, |buffer, cx| {
                buffer.set_language(Some(language::markdown_lang()), cx)
            });
            editor.choose_markdown_image(
                editor.selections.newest_anchor().range(),
                None,
                window,
                cx,
            );
            editor.set_read_only(true);
            (
                editor.project().expect("project").read(cx).fs().clone(),
                editor.target_file_abs_path(cx).expect("document path"),
            )
        });
        let image = document.with_file_name("photo.png");
        fs.write(&image, &[1, 2, 3]).await.expect("image");
        cx.simulate_path_prompt_response(|_| Some(vec![image]));
        view.run_until_parked();
        assert_eq!(view.buffer_text(), "");
        assert!(
            !fs.is_file(&document.with_file_name("assert").join("photo.png"))
                .await
        );
    }

    #[gpui::test]
    async fn copied_image_name_collisions_preserve_original_bytes(cx: &mut gpui::TestAppContext) {
        let fs = fs::RealFs::new(None, cx.executor());
        cx.executor().allow_parking();
        let root = tempfile::tempdir().unwrap();
        let document = root.path().join("guide.md");
        let image = root.path().join("map.png");
        std::fs::write(&image, b"first").unwrap();
        assert!(
            import_image_reference(fs.as_ref(), &document, &image, "{stem}.assets")
                .await
                .unwrap()
                .contains("guide.assets/map.png")
        );
        std::fs::write(&image, b"second").unwrap();
        assert!(
            import_image_reference(fs.as_ref(), &document, &image, "{stem}.assets")
                .await
                .unwrap()
                .contains("guide.assets/map-1.png")
        );
        assert_eq!(
            std::fs::read(root.path().join("guide.assets/map.png")).unwrap(),
            b"first"
        );
        assert!(
            import_image_reference(fs.as_ref(), &document, &image, "../outside")
                .await
                .is_err()
        );
    }

    #[gpui::test]
    async fn markdown_image_locations_validate_paths_and_reject_symlinks(
        cx: &mut gpui::TestAppContext,
    ) {
        use util::path;
        let fs = fs::FakeFs::new(cx.executor());
        let root = Path::new(path!("/notes"));
        let document = root.join("guide.md");
        let outside = PathBuf::from(path!("/other"));
        fs.create_dir(root).await.expect("notes");
        fs.create_dir(&outside).await.expect("other");
        fs.create_symlink(&root.join("link"), outside.clone())
            .await
            .expect("symlink");
        for folder in [
            "../escape",
            "image/../escape",
            "/absolute",
            "C:/absolute",
            "link/subdir",
            "CON",
            "aux.png",
            "images//test",
            "a\\b",
        ] {
            assert!(
                resolve_asset_directory(fs.as_ref(), &document, folder)
                    .await
                    .is_err(),
                "{folder}"
            );
        }
        assert!(!fs.is_dir(&outside.join("subdir")).await);
        for (folder, relative) in [
            (".", ""),
            ("assets", "assets"),
            ("./assets", "assets"),
            ("{stem}.assets", "guide.assets"),
            ("notes/{stem}/", "notes/guide"),
        ] {
            let destination = resolve_asset_directory(fs.as_ref(), &document, folder)
                .await
                .expect("directory");
            assert_eq!(destination, root.join(relative));
            assert!(fs.is_dir(&destination).await);
        }
    }

    #[test]
    fn image_link_is_relative_and_preserves_special_characters() {
        let root = std::env::temp_dir();
        let link = markdown_image_reference(
            &root.join("notes/doc.md"),
            &root.join("images/demo [1](a)#.png"),
        )
        .unwrap();
        assert!(link.starts_with("![demo \\[1\\](a)#](<../images/demo%20"));
        assert!(link.ends_with("(a)%23.png>)"));
        assert!(markdown_image_reference(&root.join("doc.md"), &root.join("file.txt")).is_err());
    }
}
