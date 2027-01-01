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

impl Scene<'_> {
    pub(super) fn import_reactor(&self, root: &Path, cx: &mut VisualTestAppContext) -> Result<()> {
        self.open_path(root.join(SOURCE_FILE), cx)?;
        self.keys("cmd-;", cx);
        let structure = spring::wait_for(cx, 25, "Project Structure", |cx| {
            Ok(cx.windows().into_iter().find(|handle| {
                ProjectStructurePreview::read(*handle, cx).is_some_and(|view| !view.loading)
            }))
        })?;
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
