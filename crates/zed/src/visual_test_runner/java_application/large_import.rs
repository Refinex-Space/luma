use super::*;
use crate::related::{Probe, marker};
use project::java_project::JavaImportProgress;
use settings_ui::ProjectStructurePreview;

const SOURCE_FILE: &str = "auto-configurations/common/spring-ai-autoconfigure-retry/src/main/java/org/springframework/ai/retry/autoconfigure/SpringAiRetryAutoConfiguration.java";
const PROPERTIES: &str = "auto-configurations/common/spring-ai-autoconfigure-retry/src/main/java/org/springframework/ai/retry/autoconfigure/SpringAiRetryProperties.java";
const UTILS: &str = "spring-ai-retry/src/main/java/org/springframework/ai/retry/RetryUtils.java";

pub(super) fn validate(root: &Path) -> Result<()> {
    ensure!(
        root.canonicalize()? == root && !root.join("mvnw").exists() && !root.join(".mvn").exists()
    );
    for file in [SOURCE_FILE, PROPERTIES, UTILS, "pom.xml"] {
        let path = root.join(file);
        ensure!(path.is_file() && path.canonicalize()? == path);
    }
    let spec: Value = serde_json::from_slice(&fs::read(root.with_file_name("setup.json"))?)?;
    let java = &spec["options"]["settings"]["java"];
    ensure!(
        java["import"]["maven"]["offline"]["enabled"] == true
            && java["autobuild"]["enabled"] == false
            && java["import"]["gradle"]["enabled"] == false
    );
    Ok(())
}

use std::sync::atomic::{AtomicUsize, Ordering};

use extension_host::{ExtensionStatus, ExtensionStore};
use project::lsp_store::JavaSupport;

pub(super) struct Support {
    opens_source: bool,
    attempts: Arc<AtomicUsize>,
    adapter: FakeLspAdapter,
    languages: Arc<language::LanguageRegistry>,
}

impl Support {
    pub(super) fn new(
        mode: &str,
        adapter: FakeLspAdapter,
        app: &AppState,
        cx: &mut VisualTestAppContext,
    ) -> Result<Self> {
        ensure!(matches!(mode, "pom" | "source"));
        let directory = paths::extensions_dir();
        ensure!(
            directory.starts_with(paths::home_dir()) && !directory.join("installed/java").exists()
        );
        fs::create_dir_all(directory.join("installed"))?;
        let fixture = env::current_dir()?.join("java-support.tar.gz");
        ensure!(fixture.canonicalize()? == fixture && fixture.metadata()?.len() < 4096);
        let archive = fs::read(fixture)?;
        let attempts = Arc::new(AtomicUsize::new(0));
        app.client.http_client().as_fake().replace_handler({
            let attempts = attempts.clone();
            move |previous, request| {
                let attempts = attempts.clone();
                let archive = archive.clone();
                async move {
                    if !request.uri().path().ends_with("/extensions/java/download") {
                        return previous(request).await;
                    }
                    ensure!(attempts.fetch_add(1, Ordering::SeqCst) > 0, "offline");
                    Ok(http_client::Response::builder()
                        .status(200)
                        .header("Content-Length", archive.len())
                        .body(http_client::AsyncBody::from(archive))?)
                }
            }
        });
        cx.update(|cx| {
            extension::init(cx);
            extension_host::init(
                Arc::new(extension::ExtensionHostProxy::new()),
                app.fs.clone(),
                app.client.clone(),
                app.managed_resources.clone(),
                cx,
            );
        });
        Ok(Self {
            opens_source: mode == "source",
            attempts,
            adapter,
            languages: app.languages.clone(),
        })
    }

    fn recover(
        self,
        scene: &Scene<'_>,
        window: gpui::AnyWindowHandle,
        cx: &mut VisualTestAppContext,
    ) -> Result<()> {
        let capture = |name, cx: &mut VisualTestAppContext| {
            super::super::java_structure::capture(window, name, scene.output, cx)
        };
        let status = |cx: &App| ExtensionStore::global(cx).read(cx).extension_status("java");
        let support = |cx: &App| {
            scene
                .workspace
                .read(cx)
                .project()
                .read(cx)
                .java_support(scene.tree, cx)
        };
        let click = |cx: &mut VisualTestAppContext| {
            cx.simulate_click(
                window,
                gpui::point(px(267.), px(503.)),
                gpui::Modifiers::none(),
            );
            cx.run_until_parked();
        };
        ensure!(
            self.attempts.load(Ordering::SeqCst) == 0
                && cx.read(status) == ExtensionStatus::NotInstalled
        );
        ensure!(cx.read(support) == Some(JavaSupport::Missing));
        capture("00-a-missing", cx)?;
        click(cx);
        spring::wait_for(cx, 5, "Java install failure", |cx| {
            Ok((self.attempts.load(Ordering::SeqCst) == 1
                && status(cx) == ExtensionStatus::NotInstalled)
                .then_some(()))
        })?;
        capture("00-b-retry", cx)?;
        click(cx);
        spring::wait_for(cx, 15, "Java extension installed", |cx| {
            Ok(matches!(status(cx), ExtensionStatus::Installed(_)).then_some(()))
        })?;
        ensure!(cx.read(support) == Some(JavaSupport::Missing));
        capture("00-c-registration", cx)?;
        self.languages
            .register_fake_lsp_adapter("Java", self.adapter);
        cx.run_until_parked();
        ensure!(cx.read(support) == Some(JavaSupport::Available));
        capture("00-d-load", cx)?;
        let empty = cx.read(|cx| {
            scene
                .workspace
                .read(cx)
                .project()
                .read(cx)
                .java_servers(scene.tree, cx)
                .is_empty()
        });
        if !self.opens_source {
            ensure!(
                empty,
                "Registering an adapter must not import a closed project"
            );
        }
        if empty {
            click(cx);
            if let Err(error) =
                spring::wait_for(cx, 30, "Java service launch from Project Structure", |cx| {
                    let project = scene.workspace.read(cx).project().read(cx);
                    Ok((!project.java_servers(scene.tree, cx).is_empty()).then_some(()))
                })
            {
                capture("00-error", cx)?;
                return Err(error);
            }
        }
        ensure!(self.attempts.load(Ordering::SeqCst) == 2);
        Ok(())
    }
}

impl Scene<'_> {
    pub(super) fn import_reactor(
        &self,
        root: &Path,
        support: Option<Support>,
        cx: &mut VisualTestAppContext,
    ) -> Result<()> {
        self.open_path(
            root.join(
                if support
                    .as_ref()
                    .is_some_and(|support| !support.opens_source)
                {
                    "pom.xml"
                } else {
                    SOURCE_FILE
                },
            ),
            cx,
        )?;
        self.keys("cmd-;", cx);
        let structure = spring::wait_for(cx, 25, "Project Structure", |cx| {
            Ok(cx.windows().into_iter().find(|handle| {
                ProjectStructurePreview::read(*handle, cx).is_some_and(|view| !view.loading)
            }))
        })?;
        if let Some(support) = support {
            support.recover(self, structure, cx)?;
        }
        let started = Instant::now();
        let mut captured = false;
        loop {
            cx.run_until_parked();
            let (progress, state) = cx.read(|cx| {
                let project = self.workspace.read(cx).project().read(cx);
                (
                    project
                        .java_project(self.tree)
                        .and_then(|state| state.import_progress()),
                    project.java_semantic_state(self.tree, None),
                )
            });
            if !captured
                && matches!(
                    progress,
                    Some(JavaImportProgress::SourceRoots { modules: 168 })
                )
            {
                super::super::java_structure::capture(
                    structure,
                    "01-source-roots",
                    self.output,
                    cx,
                )?;
                captured = true;
            }
            if matches!(state, JavaSemanticState::Ready(_)) {
                let count = cx.read(|cx| {
                    self.workspace
                        .read(cx)
                        .project()
                        .read(cx)
                        .java_project(self.tree)
                        .and_then(|state| state.snapshot())
                        .map(|s| s.modules().count())
                });
                ensure!(count == Some(169), "Unexpected module count {count:?}");
                println!(
                    "Validated {count:?} modules at {} ms",
                    started.elapsed().as_millis()
                );
                break;
            }
            if matches!(
                state,
                JavaSemanticState::Failed | JavaSemanticState::Restricted
            ) || started.elapsed() > Duration::from_secs(250)
            {
                super::super::java_structure::capture(structure, "import-failed", self.output, cx)?;
                anyhow::bail!("Java model did not become ready: {state:?} {progress:?}");
            }
            cx.advance_clock(Duration::from_millis(25));
            std::thread::sleep(Duration::from_millis(25));
        }
        super::super::java_structure::capture(structure, "02-ready", self.output, cx)?;
        cx.simulate_keystrokes(structure, "escape");
        cx.run_until_parked();
        ensure!(captured, "No visible source-root import stage");
        Ok(())
    }

    pub(super) fn navigate_reactor(
        &self,
        root: &Path,
        cx: &mut VisualTestAppContext,
    ) -> Result<()> {
        let probe = Probe {
            handle: self.handle,
            workspace: self.workspace.clone(),
            root,
            output: self.output,
        };
        for (site, word, target, definition, shot) in [
            (
                "getMaxAttempts()",
                "getMaxAttempts",
                PROPERTIES,
                "getMaxAttempts()",
                "03-method",
            ),
            (
                "RetryUtils;",
                "RetryUtils",
                UTILS,
                "RetryUtils {",
                "04-module",
            ),
        ] {
            let (mut point, mut initial) = marker(&root.join(SOURCE_FILE), site)?;
            point.column += 2;
            initial.character += 2;
            probe.open_source(SOURCE_FILE, point, cx)?;
            let (_, position) = marker(&root.join(target), definition)?;
            let start = Instant::now();
            self.keys("cmd-b", cx);
            spring::wait_for(cx, 20, word, |cx| {
                let workspace = self.workspace.read(cx);
                let path = root.join(target);
                Ok(spring::selected(workspace, &path, position, word, cx)
                    .or_else(|| spring::selected(workspace, &path, position, "", cx)))
            })?;
            println!(
                "Verified {word} at {}:{} in {} ms",
                position.line + 1,
                position.character + 1,
                start.elapsed().as_millis()
            );
            self.capture(shot, cx)?;
            self.keys("cmd-alt-left", cx);
            probe.expect_source(SOURCE_FILE, initial, "", cx)?;
        }
        self.capture("05-back", cx)?;
        Ok(())
    }
}
