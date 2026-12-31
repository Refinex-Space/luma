// Allow blocking process commands in this binary - it's a synchronous test runner
#![allow(clippy::disallowed_methods)]

//! Visual Test Runner
//!
//! This binary runs visual regression tests for Zed's UI. It captures screenshots
//! of real Zed windows and compares them against baseline images.
//!
//! **Note: This tool is macOS-only** because it uses `VisualTestAppContext` which
//! depends on the macOS Metal renderer for accurate screenshot capture.
//!
//! ## How It Works
//!
//! This tool uses `VisualTestAppContext` which combines:
//! - Real Metal/compositor rendering for accurate screenshots
//! - Deterministic task scheduling via TestDispatcher
//! - Controllable time via `advance_clock` for testing time-based behaviors
//!
//! This approach:
//! - Does NOT require Screen Recording permission
//! - Does NOT require the window to be visible on screen
//! - Captures raw GPUI output without system window chrome
//! - Is fully deterministic - tooltips, animations, etc. work reliably
//!
//! ## Usage
//!
//! Run the visual tests:
//!   cargo run -p zed --bin zed-visual-test-runner --features visual-tests
//!
//! Update baseline images (when UI intentionally changes):
//!   UPDATE_BASELINE=1 cargo run -p zed --bin zed-visual-test-runner --features visual-tests
//!
//! ## Environment Variables
//!
//!   UPDATE_BASELINE - Set to update baseline images instead of comparing
//!   VISUAL_TEST_OUTPUT_DIR - Directory to save test output (default: target/visual_tests)
//!   LUMA_TOOL_WINDOWS_VISUAL - Capture the workbench in a dark, light, compact, rust,
//!   transfer, split-dark, split-light, symbols-dark, symbols-light, selection-dark,
//!   selection-light, scope-dark, scope-light, structure-dark, structure-light,
//!   navigation-dark, navigation-light, completion-dark or completion-light directory.
//!     Completion previews read LUMA_JDT_COMPLETION_REPLAY (with signature and hover
//!     responses for each example) and the grammar in LUMA_JAVA_TEST_GRAMMAR.
//!     Use activity/{light,dark,compact} with the packaged Code Quality runtime to exercise analysis.
//!     Use {en,zh-CN}/welcome-{light,dark} for the project home and first-launch controls.
//!     Use {en,zh-CN}/recents-{light,dark} for recent navigation and semantic popups.
//!     Use {en,zh-CN}/run-{light,dark} for task output without opening a shell.
//!     Use {en,zh-CN}/keymap-{light,dark} for Settings and shortcut editing.
//!     Use {en,zh-CN}/settings-{light,dark} for personal and project settings.
//!     Use {en,zh-CN}/java-keys-{light,dark} with LUMA_JAVA_TEST_GRAMMAR and LUMA_JAVA_KEYS_CAPTURE.
//!     Use {en,zh-CN}/inspection-{light,dark} for offline inspection scopes and quick fixes.
//!     Use dense or scaled for narrow toolbars, long result titles and keyboard overflow.
//!   LUMA_LOCAL_HISTORY_VISUAL - Exercise file and directory history in a private workspace.
//!   LUMA_SEARCH_VISUAL - Capture native search interactions in a light, dark or compact directory.
//!   LUMA_MARKDOWN_VISUAL - Exercise the Markdown document in an absolute light, dark or compact directory.
//!   LUMA_GIT_VISUAL - Capture the isolated Git workbench in an absolute dark, light, or compact directory.
//!   LUMA_JAVA_STRUCTURE_VISUAL - Test project structure and build environment recovery in hidden windows.
//!   LUMA_JDK_VISUAL - Capture the isolated JDK manager in this absolute directory.
//!   LUMA_JDK_17, LUMA_JDK_21, LUMA_JDK_25 - Optional absolute homes for sample metadata.
//!   LUMA_MAVEN_NAVIGATOR_HOME - Use an installed Maven home with the isolated inventory tree fixture.
//!   LUMA_MAVEN_VISUAL - Capture the Maven dock in this directory. Requires the isolated
//!   LUMA_MAVEN_FIXTURE, LUMA_MAVEN_IMPORTER and LUMA_MAVEN_RUNNER absolute paths.
//!   LUMA_JAVA_APPLICATION_VISUAL - Capture the offline dual-module Application
//!   configuration, editor shortcuts and real JVM in an isolated local workspace.
//!   LUMA_JAVA_DEBUG_VISUAL - Capture Java test discovery, an offline Surefire run
//!   and debug.json in this absolute directory. Requires the same Maven inputs and
//!   LUMA_JAVA_BUNDLES pointing to the verified Java debug and test JAR directory,
//!   and LUMA_JAVA_TEST_RECORDING pointing to the matching JDT discovery replies.
//!   LUMA_JAVA_SEMANTIC_VISUAL - Capture Java hierarchy and usages with a simulated
//!   JDT LS in this absolute directory. Reads a local Spring PetClinic checkout at
//!   LUMA_JAVA_SEMANTIC_FIXTURE (default: target/java-integration/petclinic/project).
//!   LUMA_JAVA_INSPECTION_VISUAL - Capture Java inspections and import previews in
//!   this absolute directory using the same PetClinic fixture and a simulated JDT LS.
//!   LUMA_JAVA_INSPECTION_LANGUAGE - Optional UI language override (en or zh-CN).
//!   LUMA_JAVA_QUALITY_VISUAL - Capture local Java report review in an absolute
//!   directory ending in wide or compact, using only the bundled offline fixtures.
//!   LUMA_JAVA_CONTEXT_VISUAL - Capture Java context and an unsent Agent draft in
//!   an absolute wide or compact directory using isolated JDT and Agent peers.
//!   LUMA_JAVA_REFACTOR_VISUAL - Capture Java refactoring in this absolute directory.
//!   LUMA_JAVA_REFACTOR_CAPTURE - Optional local JDT LS recording with call hierarchy and signature replies.
//!   LUMA_JAVA_REFACTOR_FIXTURE - Optional local copy of the original Spring Guides reactor.
//!   Replays T08 JDT LS responses on a private copy of target/maven-intelligence/fixtures/reactor.
//!   LUMA_JVM_PROBE - Use prepared offline JVM samples in the Java visual fixture.
//!   LUMA_APT_PROBE - Inspect the isolated Maven sample, generated sources and
//!   recorded JDT LS replies in this directory with LUMA_SPRING_VISUAL.
//!   LUMA_ORM_PROBE - Inspect the prepared two-module persistence fixture with
//!   LUMA_SPRING_VISUAL, a recorded JDT import and no saved data sources.
//!   LUMA_RELATED_PROBE - Use "links" for related symbols or "1" for tool windows
//!   with platform bindings.
//!   The ORM sample requires a read-only customers.sqlite fixture.
//!   LUMA_MICROSERVICES_PROBE - Inspect the two-service fixture with
//!   LUMA_SPRING_VISUAL and an offline cloud classpath. No registry is queried.
//!   LUMA_BUILD_REOPEN_VISUAL - Inspect read-only structure in an isolated Maven or Gradle fixture.
//!   LUMA_GRADLE_VISUAL - Inspect a captured Gradle model in the isolated
//!   multiproject fixture. The output directory name selects wide or compact.
//!   LUMA_SPRING_VISUAL - Capture Spring navigation in this absolute directory.
//!   Uses real Spring Tools and recorded JDT LS replies. Set LUMA_TEST_SPRING_ROOT
//!   (target/java-integration/complete), LUMA_TEST_SPRING_JAR, LUMA_TEST_SPRING_JDK,
//!   JAVA_8_HOME and MAVEN_REPO_LOCAL to absolute paths, as in the integration test.
//!   LUMA_NATIVE_VISUAL - Capture the isolated native runtime scenario into this directory.
//!   LUMA_NATIVE_REPLAY - Synthetic timeline or stress case (see script/agent-replay.mjs).
//!   LUMA_NATIVE_HISTORY - With LUMA_NATIVE_VISUAL, capture Classic chat and thread history.
//!   LUMA_NATIVE_GALLERY - Check inline images, turn boundaries, menus and permissions.
//!   LUMA_NATIVE_DETAILS - Exercise the session inspector and native runtime settings.
//!   LUMA_NATIVE_LIGHT - Use the bundled Luma Light theme in the native fixture.
//!   LUMA_NATIVE_SIGNED_OUT - Capture only the sign-in prompt with the simulated server.

#[cfg(target_os = "macos")]
#[path = "visual_test_runner/annotation_processing.rs"]
mod annotation_processing;

#[cfg(target_os = "macos")]
#[path = "visual_test_runner/completion.rs"]
mod completion;

#[cfg(target_os = "macos")]
#[path = "visual_test_runner/git_workbench.rs"]
mod git_workbench;

#[cfg(target_os = "macos")]
#[path = "visual_test_runner/inspection_scope.rs"]
mod inspection_scope;

#[cfg(target_os = "macos")]
#[path = "visual_test_runner/welcome.rs"]
mod welcome;

#[cfg(target_os = "macos")]
#[path = "visual_test_runner/recent_navigation.rs"]
mod recent_navigation;

#[cfg(target_os = "macos")]
#[path = "visual_test_runner/run_panel.rs"]
mod run_panel;

#[cfg(target_os = "macos")]
#[path = "visual_test_runner/java_keys.rs"]
mod java_keys;

#[cfg(target_os = "macos")]
#[path = "visual_test_runner/keymap.rs"]
mod keymap;

#[cfg(target_os = "macos")]
#[path = "visual_test_runner/settings.rs"]
mod settings_preview;

#[cfg(target_os = "macos")]
#[path = "visual_test_runner/navigation.rs"]
mod navigation;

#[cfg(target_os = "macos")]
#[path = "visual_test_runner/project_views.rs"]
mod project_views;

#[cfg(target_os = "macos")]
#[path = "visual_test_runner/local_history.rs"]
mod history_preview;

#[cfg(target_os = "macos")]
#[path = "visual_test_runner/java_application.rs"]
mod java_application;

#[cfg(target_os = "macos")]
#[path = "visual_test_runner/java_structure.rs"]
mod java_structure;

#[cfg(target_os = "macos")]
#[path = "visual_test_runner/search_workbench.rs"]
mod search_workbench;

#[cfg(target_os = "macos")]
#[path = "visual_test_runner/split_dock.rs"]
mod split_dock;

#[cfg(target_os = "macos")]
#[path = "visual_test_runner/symbol_scope.rs"]
mod symbol_scope;

#[cfg(target_os = "macos")]
#[path = "visual_test_runner/symbol_selection.rs"]
mod symbol_selection;

#[cfg(target_os = "macos")]
#[path = "visual_test_runner/symbol_status.rs"]
mod symbol_status;

#[cfg(target_os = "macos")]
fn keyboard_workbench(output: &std::path::Path) -> bool {
    welcome::requested(output)
        || recent_navigation::requested(output)
        || java_keys::requested(output)
        || keymap::requested(output)
        || settings_preview::requested(output)
        || run_panel::requested(output)
}

#[cfg(target_os = "macos")]
fn in_memory_workbench(output: &std::path::Path) -> bool {
    keyboard_workbench(output)
        || symbol_status::requested(output)
        || symbol_selection::requested(output)
        || symbol_scope::requested(output)
        || project_views::requested(output)
        || navigation::requested(output)
        || completion::requested(output)
}

#[cfg(target_os = "macos")]
#[path = "visual_test_runner/window_transfer.rs"]
mod window_transfer;

#[cfg(target_os = "macos")]
#[path = "zed"]
mod editor_controls {
    pub(super) mod quick_action_bar;
}

#[cfg(target_os = "macos")]
#[path = "visual_test_runner/markdown_document.rs"]
mod markdown_document;

#[cfg(target_os = "macos")]
#[path = "acp_relay.rs"]
mod acp_relay;

#[cfg(target_os = "macos")]
#[path = "visual_test_runner/agent_replay.rs"]
mod agent_replay;

#[cfg(target_os = "macos")]
#[path = "visual_test_runner/build_reopen.rs"]
mod build_reopen;

#[cfg(target_os = "macos")]
#[path = "visual_test_runner/gradle.rs"]
mod gradle;

#[cfg(target_os = "macos")]
#[path = "visual_test_runner/java_context.rs"]
mod java_context;

#[cfg(target_os = "macos")]
#[path = "visual_test_runner/java_inspection.rs"]
mod java_inspection;

#[cfg(target_os = "macos")]
#[path = "visual_test_runner/java_orm.rs"]
mod java_orm;

#[cfg(target_os = "macos")]
#[path = "visual_test_runner/java_semantic.rs"]
mod java_semantic;

#[cfg(target_os = "macos")]
#[path = "visual_test_runner/jvm.rs"]
mod jvm;

#[cfg(target_os = "macos")]
#[path = "visual_test_runner/microservices.rs"]
mod microservices;

#[cfg(target_os = "macos")]
#[path = "visual_test_runner/quality_review.rs"]
mod quality_review;

#[cfg(target_os = "macos")]
#[path = "visual_test_runner/related.rs"]
mod related;

#[cfg(target_os = "macos")]
#[path = "visual_test_runner/spring.rs"]
mod spring;

// Stub main for non-macOS platforms
#[cfg(not(target_os = "macos"))]
fn main() {
    eprintln!("Visual test runner is only supported on macOS");
    std::process::exit(1);
}

#[cfg(target_os = "macos")]
fn main() {
    use agent_servers::NativeProvider;
    if acp_relay::run_if_requested() {
        return;
    }
    let argument = std::env::args().nth(1);
    if argument.as_deref() == Some("--acp-fixture") {
        if let Err(error) = agent_replay::acp::fixture() {
            eprintln!("ACP replay fixture failed: {error:#}");
            std::process::exit(1);
        }
        return;
    }
    let fixture = match argument.as_deref() {
        Some("--claude-fixture") => Some(NativeProvider::Claude),
        Some("--opencode-fixture") => Some(NativeProvider::OpenCode),
        _ => None,
    };
    if let Some(provider) = fixture {
        if let Err(error) = agent_replay::sdk::fixture(provider) {
            eprintln!("SDK replay fixture failed: {error:#}");
            std::process::exit(1);
        }
        return;
    }
    if argument.as_deref() == Some("app-server") {
        if let Err(error) = native_runtime_fixture() {
            eprintln!("Native fixture failed: {error}");
            std::process::exit(1);
        }
        return;
    }
    // Set ZED_STATELESS early to prevent file system access to real config directories
    // This must be done before any code accesses zed_env_vars::ZED_STATELESS
    // SAFETY: We're at the start of main(), before any threads are spawned
    unsafe {
        std::env::set_var("ZED_STATELESS", "1");
    }

    env_logger::builder()
        .filter_level(log::LevelFilter::Info)
        .init();

    if let Some(output) = std::env::var_os("LUMA_LOCAL_HISTORY_VISUAL") {
        if let Err(error) = history_preview::run_isolated(Path::new(&output)) {
            eprintln!("Local history visual test failed: {error:#}");
            std::process::exit(1);
        }
        return;
    }

    if let Some(output) = std::env::var_os("LUMA_SEARCH_VISUAL") {
        if let Err(error) = search_workbench::run_isolated(Path::new(&output)) {
            eprintln!("Search visual test failed: {error:#}");
            std::process::exit(1);
        }
        return;
    }

    if let Some(output) = std::env::var_os("LUMA_MARKDOWN_VISUAL") {
        if let Err(error) = markdown_document::run_isolated(Path::new(&output)) {
            eprintln!("Markdown visual test failed: {error:#}");
            std::process::exit(1);
        }
        return;
    }

    if let Some(output) = std::env::var_os("LUMA_GIT_VISUAL") {
        if let Err(error) = git_workbench::run_isolated(Path::new(&output)) {
            eprintln!("Git workbench visual test failed: {error:#}");
            std::process::exit(1);
        }
        return;
    }

    if let Some(output) = std::env::var_os("LUMA_JAVA_CONTEXT_VISUAL") {
        if let Err(error) = java_context::run_isolated(Path::new(&output)) {
            eprintln!("Java context visual test failed: {error:#}");
            std::process::exit(1);
        }
        return;
    }
    if let Some(output) = std::env::var_os("LUMA_JAVA_QUALITY_VISUAL") {
        if let Err(error) = quality_review::run_isolated(Path::new(&output)) {
            eprintln!("Java quality visual test failed: {error:#}");
            std::process::exit(1);
        }
        return;
    }

    if let Some(output) = std::env::var_os("LUMA_JAVA_APPLICATION_VISUAL") {
        if let Err(error) = java_application::isolated(Path::new(&output)) {
            eprintln!("Java application visual test failed: {error:#}");
            std::process::exit(1);
        }
        return;
    }

    if let Some(output) = std::env::var_os("LUMA_JAVA_STRUCTURE_VISUAL")
        .or_else(|| std::env::var_os("LUMA_JDK_VISUAL"))
    {
        if let Err(error) = run_isolated_jdk_visual(Path::new(&output)) {
            eprintln!("JDK visual test failed: {error:#}");
            std::process::exit(1);
        }
        return;
    }

    if let Some(output) = std::env::var_os("LUMA_BUILD_REOPEN_VISUAL") {
        if let Err(error) = build_reopen::isolated(Path::new(&output)) {
            eprintln!("Build reopen visual test failed: {error:#}");
            std::process::exit(1);
        }
        return;
    }

    if let Some(output) = std::env::var_os("LUMA_GRADLE_VISUAL") {
        if let Err(error) = gradle::run_isolated(Path::new(&output)) {
            eprintln!("Gradle visual test failed: {error:#}");
            std::process::exit(1);
        }
        return;
    }

    if let Some(output) =
        std::env::var_os("LUMA_JAVA_DEBUG_VISUAL").or_else(|| std::env::var_os("LUMA_MAVEN_VISUAL"))
    {
        if let Err(error) = run_isolated_maven_visual(Path::new(&output)) {
            eprintln!("Maven visual test failed: {error:#}");
            std::process::exit(1);
        }
        return;
    }

    if let Some(output) = std::env::var_os("LUMA_JAVA_SEMANTIC_VISUAL") {
        if let Err(error) = java_semantic::run_isolated(Path::new(&output)) {
            eprintln!("Java semantic visual test failed: {error:#}");
            std::process::exit(1);
        }
        return;
    }

    if let Some(output) = std::env::var_os("LUMA_JAVA_INSPECTION_VISUAL") {
        if let Err(error) = java_inspection::run_isolated(Path::new(&output)) {
            eprintln!("Java inspection visual test failed: {error:#}");
            std::process::exit(1);
        }
        return;
    }

    if let Some(output) = std::env::var_os("LUMA_JAVA_REFACTOR_VISUAL") {
        if let Err(error) = java_refactor::run_isolated(Path::new(&output)) {
            eprintln!("Java refactoring visual test failed: {error:#}");
            std::process::exit(1);
        }
        return;
    }

    if let Some(output) = std::env::var_os("LUMA_SPRING_VISUAL") {
        if let Err(error) = spring::run_isolated(Path::new(&output)) {
            eprintln!("Spring visual test failed: {error:#}");
            std::process::exit(1);
        }
        return;
    }

    let update_baseline = std::env::var("UPDATE_BASELINE").is_ok();

    // Create a temporary directory for test files
    // Canonicalize the path to resolve symlinks (on macOS, /var -> /private/var)
    // which prevents "path does not exist" errors during worktree scanning
    // Use keep() to prevent auto-cleanup - background worktree tasks may still be running
    // when tests complete, so we let the OS clean up temp directories on process exit
    let temp_dir = tempfile::tempdir().expect("Failed to create temp directory");
    let temp_path = temp_dir.keep();
    let canonical_temp = temp_path
        .canonicalize()
        .expect("Failed to canonicalize temp directory");
    if let Some(output) = std::env::var_os("LUMA_TOOL_WINDOWS_VISUAL") {
        let rust = Path::new(&output).ends_with("rust");
        let project_path = canonical_temp.join(if rust { "workbench" } else { "inventory" });
        let home = canonical_temp.join("home");
        std::fs::create_dir_all(home.join("bin")).expect("isolated home");
        // SAFETY: before GPUI starts. Never load the developer's Maven or database configuration.
        unsafe {
            for key in ["HOME", "CFFIXED_USER_HOME"] {
                std::env::set_var(key, &home);
            }
            std::env::set_var("PATH", home.join("bin"));
        }
        let inspections = inspection_scope::requested(Path::new(&output));
        ui::i18n::init(
            if (inspections || keyboard_workbench(Path::new(&output)))
                && Path::new(&output)
                    .parent()
                    .is_some_and(|path| path.ends_with("en"))
            {
                ui::i18n::Locale::English
            } else {
                ui::i18n::Locale::SimplifiedChinese
            },
        );
        assert!(paths::settings_file().starts_with(&home) && paths::data_dir().starts_with(&home));
        if inspections || in_memory_workbench(Path::new(&output)) {
            if let Err(error) = run_visual_tests(project_path, false) {
                eprintln!("Workbench preview failed: {error:#}");
                std::process::exit(1);
            }
            return;
        }
        if rust {
            let fixture = project_path.join("crates/cli/tests/fixtures");
            std::fs::create_dir_all(&fixture).expect("fixture directory");
            std::fs::write(fixture.join("pom.xml"), "<project/>").expect("fixture POM");
            std::fs::write(
                project_path.join("Cargo.toml"),
                "[workspace]\nmembers = [\"crates/cli\"]\n",
            )
            .expect("Rust workspace");
            if let Err(error) = run_visual_tests(project_path, false) {
                eprintln!("Rust workbench preview failed: {error:#}");
                std::process::exit(1);
            }
            return;
        }
        let config = project_path
            .join("inventory-service/src/main/resources/config/warehouse/stock/reservations");
        std::fs::create_dir_all(&config).expect("sample resources");
        std::fs::write(
            config.join("application-inventory.properties"),
            "spring.application.name=inventory\n",
        )
        .expect("sample configuration");
        for module in ["inventory-api", "inventory-service", "inventory-store"] {
            std::fs::create_dir_all(project_path.join(module).join("src/main")).expect("module");
        }
        std::fs::write(
            project_path.join("pom.xml"),
            r#"<project>
    <modelVersion>4.0.0</modelVersion>
    <groupId>org.example</groupId>
    <artifactId>inventory</artifactId>
    <version>1.0.0-SNAPSHOT</version>
    <packaging>pom</packaging>

    <modules>
        <module>inventory-api</module>
        <module>inventory-service</module>
        <module>inventory-store</module>
    </modules>

    <properties>
        <maven.compiler.release>21</maven.compiler.release>
        <project.build.sourceEncoding>UTF-8</project.build.sourceEncoding>
    </properties>
</project>"#,
        )
        .expect("sample POM");
        if let Err(error) = run_visual_tests(project_path, false) {
            eprintln!("Tool windows preview failed: {error:#}");
            std::process::exit(1);
        }
        return;
    }
    let project_path = canonical_temp.join("project");
    if std::env::var_os("LUMA_NATIVE_VISUAL").is_some() {
        // The native launcher resolves only the synthetic server. Do not inherit
        // an installed provider, account directory or real credentials.
        let isolated = canonical_temp.join("fixture");
        std::fs::create_dir_all(&isolated).expect("fixture directory");
        std::os::unix::fs::symlink(
            std::env::current_exe().expect("runner"),
            isolated.join("codex"),
        )
        .expect("fixture executable");
        // SAFETY: GPUI and its executors have not been started yet.
        unsafe {
            for name in ["HOME", "CODEX_HOME", "PATH"] {
                std::env::set_var(name, &isolated);
            }
            if std::env::var("LUMA_NATIVE_REPLAY").as_deref() == Ok("ide-420") {
                std::env::set_var("PATH", "/usr/bin:/bin");
            }
        }
        ui::i18n::init(
            if std::env::var("LUMA_NATIVE_REPLAY").is_ok_and(|case| case.ends_with("-en")) {
                ui::i18n::Locale::English
            } else {
                ui::i18n::Locale::SimplifiedChinese
            },
        );
    }
    std::fs::create_dir_all(&project_path).expect("Failed to create project directory");

    // Create test files in the real filesystem
    create_test_files(&project_path);

    let test_result = std::panic::catch_unwind(|| run_visual_tests(project_path, update_baseline));

    // Note: We don't delete temp_path here because background worktree tasks may still
    // be running. The directory will be cleaned up when the process exits or by the OS.

    match test_result {
        Ok(Ok(())) => {}
        Ok(Err(e)) => {
            eprintln!("Visual tests failed: {}", e);
            std::process::exit(1);
        }
        Err(_) => {
            eprintln!("Visual tests panicked");
            std::process::exit(1);
        }
    }
}

// All macOS-specific imports grouped together
#[cfg(target_os = "macos")]
use {
    acp_thread::{AgentConnection, StubAgentConnection},
    agent_client_protocol::v2::schema as acp_v2,
    agent_servers::{AgentServer, AgentServerDelegate},
    anyhow::{Context as _, Result},
    assets::Assets,
    editor::display_map::DisplayRow,
    feature_flags::FeatureFlagAppExt as _,
    futures::FutureExt as _,
    git_ui::project_diff::ProjectDiff,
    gpui::{
        App, AppContext as _, Bounds, Entity, Focusable as _, KeyBinding, Modifiers, Render,
        VisualTestAppContext, WindowBounds, WindowHandle, WindowOptions, point, px, size,
    },
    image::RgbaImage,
    project::{AgentId, Project},
    project_panel::ProjectPanel,
    settings::{NotifyWhenAgentWaiting, PlaySoundWhenAgentDone, Settings as _},
    settings_ui::SettingsWindow,
    std::{
        any::Any,
        path::{Path, PathBuf},
        rc::Rc,
        sync::Arc,
        time::Duration,
    },
    util::ResultExt as _,
    workspace::{AppState, MultiWorkspace, Workspace},
    zed_actions::OpenSettingsAt,
};

#[cfg(target_os = "macos")]
fn open_visual_window<V: Render + 'static>(
    cx: &mut VisualTestAppContext,
    options: WindowOptions,
    build_root_view: impl FnOnce(&mut gpui::Window, &mut App) -> Entity<V> + 'static,
) -> Result<WindowHandle<V>> {
    let task = cx.update(|cx| cx.open_window(options, build_root_view));
    cx.run_until_parked();
    task.now_or_never()
        .context("Window creation did not complete")?
}

// All macOS-specific constants grouped together
#[cfg(target_os = "macos")]
mod constants {
    use std::time::Duration;

    /// Baseline images are stored relative to this file
    pub const BASELINE_DIR: &str = "crates/zed/test_fixtures/visual_tests";

    /// Embedded test image (Zed app icon) for visual tests.
    pub const EMBEDDED_TEST_IMAGE: &[u8] = include_bytes!("../resources/app-icon.png");

    /// Threshold for image comparison (0.0 to 1.0)
    /// Images must match at least this percentage to pass
    pub const MATCH_THRESHOLD: f64 = 0.99;

    /// Tooltip show delay - must match TOOLTIP_SHOW_DELAY in gpui/src/elements/div.rs
    pub const TOOLTIP_SHOW_DELAY: Duration = Duration::from_millis(500);
}

#[cfg(target_os = "macos")]
use constants::*;

#[cfg(target_os = "macos")]
fn run_visual_tests(project_path: PathBuf, update_baseline: bool) -> Result<()> {
    // Create the visual test context with deterministic task scheduling
    // Use real Assets so that SVG icons render properly
    let mut cx = VisualTestAppContext::with_asset_source(
        gpui_platform::current_platform(false),
        Arc::new(Assets),
    );

    if std::env::var_os("LUMA_NATIVE_VISUAL").is_some()
        || std::env::var_os("LUMA_BUILD_REOPEN_VISUAL").is_some()
        || std::env::var_os("LUMA_ORM_PROBE").is_some()
        || std::env::var_os("LUMA_TOOL_WINDOWS_VISUAL").is_some()
        || std::env::var_os("LUMA_SEARCH_VISUAL").is_some()
        || std::env::var_os("LUMA_LOCAL_HISTORY_VISUAL").is_some()
        || std::env::var_os("LUMA_JAVA_APPLICATION_VISUAL").is_some()
        || std::env::var_os("LUMA_JAVA_STRUCTURE_VISUAL").is_some()
        || std::env::var_os("LUMA_MARKDOWN_VISUAL").is_some()
        || std::env::var_os("LUMA_GIT_VISUAL").is_some()
        || std::env::var_os("LUMA_JAVA_CONTEXT_VISUAL").is_some()
    {
        cx.update(|cx| cx.set_global(db::AppDatabase::test_new()));
    }

    // Load embedded fonts (IBM Plex Sans, Lilex, etc.) so UI renders with correct fonts
    cx.update(|cx| {
        Assets.load_fonts(cx).unwrap();
    });

    // Initialize settings store with real default settings (not test settings)
    // Test settings use Courier font, but we want the real Zed fonts for visual tests
    cx.update(|cx| {
        settings::init(cx);
    });
    if std::env::var_os("LUMA_JAVA_INSPECTION_VISUAL").is_some() {
        java_inspection::configure(&mut cx)?;
    }
    if let Some(output) = std::env::var_os("LUMA_JAVA_QUALITY_VISUAL")
        .or_else(|| std::env::var_os("LUMA_JAVA_CONTEXT_VISUAL"))
    {
        quality_review::configure(Path::new(&output), &mut cx)?;
    }

    // Create AppState using the test initialization
    let app_state = cx.update(|cx| init_app_state(cx));

    // Set the global app state so settings_ui and other subsystems can find it
    cx.update(|cx| {
        AppState::set_global(app_state.clone(), cx);
    });

    // Initialize all Zed subsystems
    cx.update(|cx| {
        gpui_tokio::init(cx);
        theme_settings::init(theme::LoadThemes::JustBase, cx);
        client::init(&app_state.client, cx);
        audio::init(cx);
        workspace::init(app_state.clone(), cx);
        release_channel::init(semver::Version::new(0, 0, 0), cx);
        command_palette::init(cx);
        editor::init(cx);
        call::init(app_state.client.clone(), app_state.user_store.clone(), cx);
        title_bar::init(cx);
        project_panel::init(cx);
        outline_panel::init(cx);
        terminal_view::init(cx);
        image_viewer::init(cx);
        search::init(cx);
        lsp_locations::init(cx);
        cx.set_global(workspace::PaneSearchBarCallbacks {
            setup_search_bar: |languages, toolbar, window, cx| {
                let search_bar = cx.new(|cx| search::BufferSearchBar::new(languages, window, cx));
                toolbar.update(cx, |toolbar, cx| {
                    toolbar.add_item(search_bar, window, cx);
                });
            },
            wrap_div_with_search_actions: search::buffer_search::register_pane_search_actions,
        });
        language_model::init(cx);
        client::RefreshLlmTokenListener::register(
            app_state.client.clone(),
            app_state.user_store.clone(),
            cx,
        );
        language_models::init(app_state.user_store.clone(), app_state.client.clone(), cx);
        git_ui::init(cx);
        project::AgentRegistryStore::init_global(
            cx,
            app_state.fs.clone(),
            app_state.client.http_client(),
        );
        agent_ui::init(app_state.fs.clone(), app_state.languages.clone(), true, cx);
        settings_ui::init(cx);

        // Load default keymaps so tooltips can show keybindings like "f9" for ToggleBreakpoint
        // We load a minimal set of editor keybindings needed for visual tests
        cx.bind_keys([KeyBinding::new(
            "f9",
            editor::actions::ToggleBreakpoint,
            Some("Editor"),
        )]);

        // Disable agent notifications during visual tests to avoid popup windows
        agent_settings::AgentSettings::override_global(
            agent_settings::AgentSettings {
                notify_when_agent_waiting: NotifyWhenAgentWaiting::Never,
                play_sound_when_agent_done: PlaySoundWhenAgentDone::Never,
                ..agent_settings::AgentSettings::get_global(cx).clone()
            },
            cx,
        );
    });

    // Run until all initialization tasks complete
    cx.run_until_parked();
    if let Some(output) = std::env::var_os("LUMA_JAVA_APPLICATION_VISUAL") {
        return java_application::preview(&project_path, Path::new(&output), app_state, &mut cx);
    }
    if let Some(output) = std::env::var_os("LUMA_JAVA_STRUCTURE_VISUAL") {
        return java_structure::preview(&project_path, Path::new(&output), app_state, &mut cx);
    }
    if let Some(output) = std::env::var_os("LUMA_JDK_VISUAL") {
        return run_jdk_preview(&project_path, Path::new(&output), app_state, &mut cx);
    }
    if let Some(output) = std::env::var_os("LUMA_TOOL_WINDOWS_VISUAL") {
        if Path::new(&output).ends_with("transfer") {
            return window_transfer::preview(&project_path, Path::new(&output), app_state, &mut cx);
        }
        if welcome::requested(Path::new(&output)) {
            return welcome::preview(Path::new(&output), app_state, &mut cx);
        }
        if run_panel::requested(Path::new(&output)) {
            return run_panel::preview(Path::new(&output), app_state, &mut cx);
        }
        if java_keys::requested(Path::new(&output)) {
            return java_keys::preview(Path::new(&output), app_state, &mut cx);
        }
        if keymap::requested(Path::new(&output)) {
            cx.update(keymap_editor::init);
            return keymap::preview(Path::new(&output), app_state, &mut cx);
        }
        if settings_preview::requested(Path::new(&output)) {
            return settings_preview::preview(Path::new(&output), app_state, &mut cx);
        }
        if recent_navigation::requested(Path::new(&output)) {
            cx.update(file_finder::init);
            cx.update(diagnostics::init);
            return recent_navigation::preview(Path::new(&output), app_state, &mut cx);
        }
        if split_dock::requested(Path::new(&output)) {
            return split_dock::preview(&project_path, Path::new(&output), app_state, &mut cx);
        }
        if symbol_status::requested(Path::new(&output)) {
            return symbol_status::preview(Path::new(&output), app_state, &mut cx);
        }
        if symbol_selection::requested(Path::new(&output)) {
            return symbol_selection::preview(Path::new(&output), app_state, &mut cx);
        }
        if symbol_scope::requested(Path::new(&output)) {
            return symbol_scope::preview(Path::new(&output), app_state, &mut cx);
        }
        if project_views::requested(Path::new(&output)) {
            return project_views::preview(Path::new(&output), app_state, &mut cx);
        }
        if navigation::requested(Path::new(&output)) {
            return navigation::preview(Path::new(&output), app_state, &mut cx);
        }
        if completion::requested(Path::new(&output)) {
            return completion::preview(Path::new(&output), app_state, &mut cx);
        }
        if inspection_scope::requested(Path::new(&output)) {
            return inspection_scope::preview(
                &project_path,
                Path::new(&output),
                app_state,
                &mut cx,
            );
        }
        return run_tool_window_preview(&project_path, Path::new(&output), app_state, &mut cx);
    }
    if let Some(output) = std::env::var_os("LUMA_LOCAL_HISTORY_VISUAL") {
        return history_preview::preview(&project_path, Path::new(&output), app_state, &mut cx);
    }
    if let Some(output) = std::env::var_os("LUMA_SEARCH_VISUAL") {
        return search_workbench::preview(&project_path, Path::new(&output), app_state, &mut cx);
    }
    if let Some(output) = std::env::var_os("LUMA_MARKDOWN_VISUAL") {
        return markdown_document::preview(&project_path, Path::new(&output), app_state, &mut cx);
    }
    if let Some(output) = std::env::var_os("LUMA_GIT_VISUAL") {
        return git_workbench::preview(&project_path, Path::new(&output), app_state, &mut cx);
    }
    if let Some(output) = std::env::var_os("LUMA_BUILD_REOPEN_VISUAL") {
        return build_reopen::preview(&project_path, Path::new(&output), app_state, &mut cx);
    }
    if let Some(output) = std::env::var_os("LUMA_GRADLE_VISUAL") {
        return gradle::preview(&project_path, Path::new(&output), app_state, &mut cx);
    }
    if let Some(output) = std::env::var_os("LUMA_MAVEN_VISUAL") {
        return run_maven_preview(&project_path, Path::new(&output), app_state, &mut cx);
    }
    if let Some(output) = std::env::var_os("LUMA_JAVA_SEMANTIC_VISUAL") {
        return java_semantic::preview(&project_path, Path::new(&output), app_state, &mut cx);
    }
    if let Some(output) = std::env::var_os("LUMA_JAVA_INSPECTION_VISUAL") {
        return java_inspection::preview(&project_path, Path::new(&output), app_state, &mut cx);
    }
    if let Some(output) = std::env::var_os("LUMA_JAVA_QUALITY_VISUAL") {
        return quality_review::preview(&project_path, Path::new(&output), app_state, &mut cx);
    }
    if let Some(output) = std::env::var_os("LUMA_JAVA_CONTEXT_VISUAL") {
        return java_context::preview(&project_path, Path::new(&output), app_state, &mut cx);
    }
    if let Some(output) = std::env::var_os("LUMA_JAVA_REFACTOR_VISUAL") {
        return java_refactor::preview(&project_path, Path::new(&output), app_state, &mut cx);
    }
    if let Some(output) = std::env::var_os("LUMA_SPRING_VISUAL") {
        return spring::preview(&project_path, Path::new(&output), app_state, &mut cx);
    }
    if let Some(output) = std::env::var_os("LUMA_NATIVE_VISUAL") {
        return run_native_runtime_preview(&project_path, Path::new(&output), app_state, &mut cx);
    }

    // Open workspace window
    let window_size = size(px(1280.0), px(800.0));
    let bounds = Bounds {
        origin: point(px(0.0), px(0.0)),
        size: window_size,
    };

    // Create a project for the workspace
    let project = cx.update(|cx| {
        project::Project::local(
            app_state.client.clone(),
            app_state.managed_resources.clone(),
            app_state.user_store.clone(),
            app_state.languages.clone(),
            app_state.fs.clone(),
            None,
            project::LocalProjectFlags {
                init_worktree_trust: false,
                ..Default::default()
            },
            cx,
        )
    });

    let project_for_window = project;
    let app_state_for_window = app_state.clone();
    let workspace_window: WindowHandle<Workspace> = open_visual_window(
        &mut cx,
        WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            focus: false,
            show: false,
            ..Default::default()
        },
        move |window, cx| {
            cx.new(|cx| Workspace::new(None, project_for_window, app_state_for_window, window, cx))
        },
    )
    .context("Failed to open workspace window")?;

    cx.run_until_parked();

    // Add the test project as a worktree
    let add_worktree_task = workspace_window
        .update(&mut cx, |workspace, _window, cx| {
            let project = workspace.project().clone();
            project.update(cx, |project, cx| {
                project.find_or_create_worktree(&project_path, true, cx)
            })
        })
        .context("Failed to start adding worktree")?;

    // Use block_test to wait for the worktree task
    // block_test runs both foreground and background tasks, which is needed because
    // worktree creation spawns foreground tasks via cx.spawn
    // Allow parking since filesystem operations happen outside the test dispatcher
    cx.background_executor.allow_parking();
    let worktree_result = cx.foreground_executor.block_test(add_worktree_task);
    cx.background_executor.forbid_parking();
    worktree_result.context("Failed to add worktree")?;

    cx.run_until_parked();

    // Create and add the project panel
    let (weak_workspace, async_window_cx) = workspace_window
        .update(&mut cx, |workspace, window, cx| {
            (workspace.weak_handle(), window.to_async(cx))
        })
        .context("Failed to get workspace handle")?;

    cx.background_executor.allow_parking();
    let panel = cx
        .foreground_executor
        .block_test(ProjectPanel::load(weak_workspace, async_window_cx))
        .context("Failed to load project panel")?;
    cx.background_executor.forbid_parking();

    workspace_window
        .update(&mut cx, |workspace, window, cx| {
            workspace.add_panel(panel, window, cx);
        })
        .log_err();

    cx.run_until_parked();

    // Open the project panel
    workspace_window
        .update(&mut cx, |workspace, window, cx| {
            workspace.open_panel::<ProjectPanel>(window, cx);
        })
        .log_err();

    cx.run_until_parked();

    // Open main.rs in the editor
    let open_file_task = workspace_window
        .update(&mut cx, |workspace, window, cx| {
            let worktree = workspace.project().read(cx).worktrees(cx).next();
            if let Some(worktree) = worktree {
                let worktree_id = worktree.read(cx).id();
                let rel_path: std::sync::Arc<util::rel_path::RelPath> =
                    util::rel_path::rel_path("src/main.rs").into();
                let project_path: project::ProjectPath = (worktree_id, rel_path).into();
                Some(workspace.open_path(project_path, None, true, window, cx))
            } else {
                None
            }
        })
        .log_err()
        .flatten();

    if let Some(task) = open_file_task {
        cx.background_executor.allow_parking();
        let block_result = cx.foreground_executor.block_test(task);
        cx.background_executor.forbid_parking();
        if let Ok(item) = block_result {
            workspace_window
                .update(&mut cx, |workspace, window, cx| {
                    let pane = workspace.active_pane().clone();
                    pane.update(cx, |pane, cx| {
                        if let Some(index) = pane.index_for_item(item.as_ref()) {
                            pane.activate_item(index, true, true, window, cx);
                        }
                    });
                })
                .log_err();
        }
    }

    cx.run_until_parked();

    // Request a window refresh
    cx.update_window(workspace_window.into(), |_, window, _cx| {
        window.refresh();
    })
    .log_err();

    cx.run_until_parked();

    // Track test results
    let mut passed = 0;
    let mut failed = 0;
    let mut updated = 0;

    // Run Test 1: Project Panel (with project panel visible)
    println!("\n--- Test 1: project_panel ---");
    match run_visual_test(
        "project_panel",
        workspace_window.into(),
        &mut cx,
        update_baseline,
    ) {
        Ok(TestResult::Passed) => {
            println!("✓ project_panel: PASSED");
            passed += 1;
        }
        Ok(TestResult::BaselineUpdated(_)) => {
            println!("✓ project_panel: Baseline updated");
            updated += 1;
        }
        Err(e) => {
            eprintln!("✗ project_panel: FAILED - {}", e);
            failed += 1;
        }
    }

    // Run Test 2: Workspace with Editor
    println!("\n--- Test 2: workspace_with_editor ---");

    // Close project panel for this test
    workspace_window
        .update(&mut cx, |workspace, window, cx| {
            workspace.close_panel::<ProjectPanel>(window, cx);
        })
        .log_err();

    cx.run_until_parked();

    match run_visual_test(
        "workspace_with_editor",
        workspace_window.into(),
        &mut cx,
        update_baseline,
    ) {
        Ok(TestResult::Passed) => {
            println!("✓ workspace_with_editor: PASSED");
            passed += 1;
        }
        Ok(TestResult::BaselineUpdated(_)) => {
            println!("✓ workspace_with_editor: Baseline updated");
            updated += 1;
        }
        Err(e) => {
            eprintln!("✗ workspace_with_editor: FAILED - {}", e);
            failed += 1;
        }
    }

    // Run Test: ThreadItem branch names visual test
    println!("\n--- Test: thread_item_branch_names ---");
    match run_thread_item_branch_name_visual_tests(app_state.clone(), &mut cx, update_baseline) {
        Ok(TestResult::Passed) => {
            println!("✓ thread_item_branch_names: PASSED");
            passed += 1;
        }
        Ok(TestResult::BaselineUpdated(_)) => {
            println!("✓ thread_item_branch_names: Baseline updated");
            updated += 1;
        }
        Err(e) => {
            eprintln!("✗ thread_item_branch_names: FAILED - {}", e);
            failed += 1;
        }
    }

    // Run Test 3: Multi-workspace sidebar visual tests
    println!("\n--- Test 3: multi_workspace_sidebar ---");
    match run_multi_workspace_sidebar_visual_tests(app_state.clone(), &mut cx, update_baseline) {
        Ok(TestResult::Passed) => {
            println!("✓ multi_workspace_sidebar: PASSED");
            passed += 1;
        }
        Ok(TestResult::BaselineUpdated(_)) => {
            println!("✓ multi_workspace_sidebar: Baselines updated");
            updated += 1;
        }
        Err(e) => {
            eprintln!("✗ multi_workspace_sidebar: FAILED - {}", e);
            failed += 1;
        }
    }

    // Run Test 4: Error wrapping visual tests
    println!("\n--- Test 4: error_message_wrapping ---");
    match run_error_wrapping_visual_tests(app_state.clone(), &mut cx, update_baseline) {
        Ok(TestResult::Passed) => {
            println!("✓ error_message_wrapping: PASSED");
            passed += 1;
        }
        Ok(TestResult::BaselineUpdated(_)) => {
            println!("✓ error_message_wrapping: Baselines updated");
            updated += 1;
        }
        Err(e) => {
            eprintln!("✗ error_message_wrapping: FAILED - {}", e);
            failed += 1;
        }
    }

    // Run Test 5: Agent Thread View tests
    #[cfg(feature = "visual-tests")]
    {
        println!("\n--- Test 5: agent_thread_with_image (collapsed + expanded) ---");
        match run_agent_thread_view_test(app_state.clone(), &mut cx, update_baseline) {
            Ok(TestResult::Passed) => {
                println!("✓ agent_thread_with_image (collapsed + expanded): PASSED");
                passed += 1;
            }
            Ok(TestResult::BaselineUpdated(_)) => {
                println!("✓ agent_thread_with_image: Baselines updated (collapsed + expanded)");
                updated += 1;
            }
            Err(e) => {
                eprintln!("✗ agent_thread_with_image: FAILED - {}", e);
                failed += 1;
            }
        }
    }

    // Run Test 6: Breakpoint Hover visual tests
    println!("\n--- Test 6: breakpoint_hover (3 variants) ---");
    match run_breakpoint_hover_visual_tests(app_state.clone(), &mut cx, update_baseline) {
        Ok(TestResult::Passed) => {
            println!("✓ breakpoint_hover: PASSED");
            passed += 1;
        }
        Ok(TestResult::BaselineUpdated(_)) => {
            println!("✓ breakpoint_hover: Baselines updated");
            updated += 1;
        }
        Err(e) => {
            eprintln!("✗ breakpoint_hover: FAILED - {}", e);
            failed += 1;
        }
    }

    // Run Test 7: Diff Review Button visual tests
    println!("\n--- Test 7: diff_review_button (3 variants) ---");
    match run_diff_review_visual_tests(app_state.clone(), &mut cx, update_baseline) {
        Ok(TestResult::Passed) => {
            println!("✓ diff_review_button: PASSED");
            passed += 1;
        }
        Ok(TestResult::BaselineUpdated(_)) => {
            println!("✓ diff_review_button: Baselines updated");
            updated += 1;
        }
        Err(e) => {
            eprintln!("✗ diff_review_button: FAILED - {}", e);
            failed += 1;
        }
    }

    // Run Test 8: ThreadItem icon decorations visual tests
    println!("\n--- Test 8: thread_item_icon_decorations ---");
    match run_thread_item_icon_decorations_visual_tests(app_state.clone(), &mut cx, update_baseline)
    {
        Ok(TestResult::Passed) => {
            println!("✓ thread_item_icon_decorations: PASSED");
            passed += 1;
        }
        Ok(TestResult::BaselineUpdated(_)) => {
            println!("✓ thread_item_icon_decorations: Baseline updated");
            updated += 1;
        }
        Err(e) => {
            eprintln!("✗ thread_item_icon_decorations: FAILED - {}", e);
            failed += 1;
        }
    }

    // Run Test: Sidebar with duplicate project names
    println!("\n--- Test: sidebar_duplicate_names ---");
    match run_sidebar_duplicate_project_names_visual_tests(
        app_state.clone(),
        &mut cx,
        update_baseline,
    ) {
        Ok(TestResult::Passed) => {
            println!("✓ sidebar_duplicate_names: PASSED");
            passed += 1;
        }
        Ok(TestResult::BaselineUpdated(_)) => {
            println!("✓ sidebar_duplicate_names: Baselines updated");
            updated += 1;
        }
        Err(e) => {
            eprintln!("✗ sidebar_duplicate_names: FAILED - {}", e);
            failed += 1;
        }
    }

    // Run Test 9: Tool Permissions Settings UI visual test
    println!("\n--- Test 9: tool_permissions_settings ---");
    match run_tool_permissions_visual_tests(app_state.clone(), &mut cx, update_baseline) {
        Ok(TestResult::Passed) => {
            println!("✓ tool_permissions_settings: PASSED");
            passed += 1;
        }
        Ok(TestResult::BaselineUpdated(_)) => {
            println!("✓ tool_permissions_settings: Baselines updated");
            updated += 1;
        }
        Err(e) => {
            eprintln!("✗ tool_permissions_settings: FAILED - {}", e);
            failed += 1;
        }
    }

    // Run Test 10: Settings UI sub-page auto-open visual tests
    println!("\n--- Test 10: settings_ui_subpage_auto_open (2 variants) ---");
    match run_settings_ui_subpage_visual_tests(app_state.clone(), &mut cx, update_baseline) {
        Ok(TestResult::Passed) => {
            println!("✓ settings_ui_subpage_auto_open: PASSED");
            passed += 1;
        }
        Ok(TestResult::BaselineUpdated(_)) => {
            println!("✓ settings_ui_subpage_auto_open: Baselines updated");
            updated += 1;
        }
        Err(e) => {
            eprintln!("✗ settings_ui_subpage_auto_open: FAILED - {}", e);
            failed += 1;
        }
    }

    // Clean up the main workspace's worktree to stop background scanning tasks
    // This prevents "root path could not be canonicalized" errors when main() drops temp_dir
    workspace_window
        .update(&mut cx, |workspace, _window, cx| {
            let project = workspace.project().clone();
            project.update(cx, |project, cx| {
                let worktree_ids: Vec<_> =
                    project.worktrees(cx).map(|wt| wt.read(cx).id()).collect();
                for id in worktree_ids {
                    project.remove_worktree(id, cx);
                }
            });
        })
        .log_err();

    cx.run_until_parked();

    // Close the main window
    cx.update_window(workspace_window.into(), |_, window, _cx| {
        window.remove_window();
    })
    .log_err();

    // Run until all cleanup tasks complete
    cx.run_until_parked();

    // Give background tasks time to finish, including scrollbar hide timers (1 second)
    for _ in 0..15 {
        cx.advance_clock(Duration::from_millis(100));
        cx.run_until_parked();
    }

    // Print summary
    println!("\n=== Test Summary ===");
    println!("Passed: {}", passed);
    println!("Failed: {}", failed);
    if updated > 0 {
        println!("Baselines Updated: {}", updated);
    }

    if failed > 0 {
        eprintln!("\n=== Visual Tests FAILED ===");
        Err(anyhow::anyhow!("{} tests failed", failed))
    } else {
        println!("\n=== All Visual Tests PASSED ===");
        Ok(())
    }
}

#[cfg(target_os = "macos")]
enum TestResult {
    Passed,
    BaselineUpdated(PathBuf),
}

#[cfg(target_os = "macos")]
fn run_visual_test(
    test_name: &str,
    window: gpui::AnyWindowHandle,
    cx: &mut VisualTestAppContext,
    update_baseline: bool,
) -> Result<TestResult> {
    // Ensure all pending work is done
    cx.run_until_parked();

    // Refresh the window to ensure it's fully rendered
    cx.update_window(window, |_, window, _cx| {
        window.refresh();
    })?;

    cx.run_until_parked();

    // Capture the screenshot using direct texture capture
    let screenshot = cx.capture_screenshot(window)?;

    // Get paths
    let baseline_path = get_baseline_path(test_name);
    let output_dir = std::env::var("VISUAL_TEST_OUTPUT_DIR")
        .unwrap_or_else(|_| "target/visual_tests".to_string());
    let output_path = PathBuf::from(&output_dir).join(format!("{}.png", test_name));

    // Ensure output directory exists
    std::fs::create_dir_all(&output_dir)?;

    // Always save the current screenshot
    screenshot.save(&output_path)?;
    println!("  Screenshot saved to: {}", output_path.display());

    if update_baseline {
        // Update the baseline
        if let Some(parent) = baseline_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        screenshot.save(&baseline_path)?;
        println!("  Baseline updated: {}", baseline_path.display());
        return Ok(TestResult::BaselineUpdated(baseline_path));
    }

    // Compare with baseline
    if !baseline_path.exists() {
        return Err(anyhow::anyhow!(
            "Baseline not found: {}. Run with UPDATE_BASELINE=1 to create it.",
            baseline_path.display()
        ));
    }

    let baseline = image::open(&baseline_path)?.to_rgba8();
    let comparison = compare_images(&screenshot, &baseline);

    println!(
        "  Match: {:.2}% ({} different pixels)",
        comparison.match_percentage * 100.0,
        comparison.diff_pixel_count
    );

    if comparison.match_percentage >= MATCH_THRESHOLD {
        Ok(TestResult::Passed)
    } else {
        // Save diff image
        let diff_path = PathBuf::from(&output_dir).join(format!("{}_diff.png", test_name));
        comparison.diff_image.save(&diff_path)?;
        println!("  Diff image saved to: {}", diff_path.display());

        Err(anyhow::anyhow!(
            "Image mismatch: {:.2}% match (threshold: {:.2}%)",
            comparison.match_percentage * 100.0,
            MATCH_THRESHOLD * 100.0
        ))
    }
}

#[cfg(target_os = "macos")]
fn get_baseline_path(test_name: &str) -> PathBuf {
    // Get the workspace root (where Cargo.toml is)
    let manifest_dir = std::env::var("CARGO_MANIFEST_DIR").unwrap_or_else(|_| ".".to_string());
    let workspace_root = PathBuf::from(manifest_dir)
        .parent()
        .and_then(|p| p.parent())
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| PathBuf::from("."));

    workspace_root
        .join(BASELINE_DIR)
        .join(format!("{}.png", test_name))
}

#[cfg(target_os = "macos")]
struct ImageComparison {
    match_percentage: f64,
    diff_image: RgbaImage,
    diff_pixel_count: u32,
    #[allow(dead_code)]
    total_pixels: u32,
}

#[cfg(target_os = "macos")]
fn compare_images(actual: &RgbaImage, expected: &RgbaImage) -> ImageComparison {
    let width = actual.width().max(expected.width());
    let height = actual.height().max(expected.height());
    let total_pixels = width * height;

    let mut diff_image = RgbaImage::new(width, height);
    let mut matching_pixels = 0u32;

    for y in 0..height {
        for x in 0..width {
            let actual_pixel = if x < actual.width() && y < actual.height() {
                *actual.get_pixel(x, y)
            } else {
                image::Rgba([0, 0, 0, 0])
            };

            let expected_pixel = if x < expected.width() && y < expected.height() {
                *expected.get_pixel(x, y)
            } else {
                image::Rgba([0, 0, 0, 0])
            };

            if pixels_are_similar(&actual_pixel, &expected_pixel) {
                matching_pixels += 1;
                // Semi-transparent green for matching pixels
                diff_image.put_pixel(x, y, image::Rgba([0, 255, 0, 64]));
            } else {
                // Bright red for differing pixels
                diff_image.put_pixel(x, y, image::Rgba([255, 0, 0, 255]));
            }
        }
    }

    let match_percentage = matching_pixels as f64 / total_pixels as f64;
    let diff_pixel_count = total_pixels - matching_pixels;

    ImageComparison {
        match_percentage,
        diff_image,
        diff_pixel_count,
        total_pixels,
    }
}

#[cfg(target_os = "macos")]
fn pixels_are_similar(a: &image::Rgba<u8>, b: &image::Rgba<u8>) -> bool {
    const TOLERANCE: i16 = 2;
    (a.0[0] as i16 - b.0[0] as i16).abs() <= TOLERANCE
        && (a.0[1] as i16 - b.0[1] as i16).abs() <= TOLERANCE
        && (a.0[2] as i16 - b.0[2] as i16).abs() <= TOLERANCE
        && (a.0[3] as i16 - b.0[3] as i16).abs() <= TOLERANCE
}

#[cfg(target_os = "macos")]
fn create_test_files(project_path: &Path) {
    // Create src directory
    let src_dir = project_path.join("src");
    std::fs::create_dir_all(&src_dir).expect("Failed to create src directory");

    // Create main.rs
    let main_rs = r#"fn main() {
    println!("Hello, world!");

    let x = 42;
    let y = x * 2;

    if y > 50 {
        println!("y is greater than 50");
    } else {
        println!("y is not greater than 50");
    }

    for i in 0..10 {
        println!("i = {}", i);
    }
}

fn helper_function(a: i32, b: i32) -> i32 {
    a + b
}

struct MyStruct {
    field1: String,
    field2: i32,
}

impl MyStruct {
    fn new(name: &str, value: i32) -> Self {
        Self {
            field1: name.to_string(),
            field2: value,
        }
    }

    fn get_value(&self) -> i32 {
        self.field2
    }
}
"#;
    std::fs::write(src_dir.join("main.rs"), main_rs).expect("Failed to write main.rs");

    // Create lib.rs
    let lib_rs = r#"//! A sample library for visual testing

pub mod utils;

/// A public function in the library
pub fn library_function() -> String {
    "Hello from lib".to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn it_works() {
        assert_eq!(library_function(), "Hello from lib");
    }
}
"#;
    std::fs::write(src_dir.join("lib.rs"), lib_rs).expect("Failed to write lib.rs");

    // Create utils.rs
    let utils_rs = r#"//! Utility functions

/// Format a number with commas
pub fn format_number(n: u64) -> String {
    let s = n.to_string();
    let mut result = String::new();
    for (i, c) in s.chars().rev().enumerate() {
        if i > 0 && i % 3 == 0 {
            result.push(',');
        }
        result.push(c);
    }
    result.chars().rev().collect()
}

/// Calculate fibonacci number
pub fn fibonacci(n: u32) -> u64 {
    match n {
        0 => 0,
        1 => 1,
        _ => fibonacci(n - 1) + fibonacci(n - 2),
    }
}
"#;
    std::fs::write(src_dir.join("utils.rs"), utils_rs).expect("Failed to write utils.rs");

    // Create Cargo.toml
    let cargo_toml = r#"[package]
name = "test_project"
version = "0.1.0"
edition = "2021"

[dependencies]
"#;
    std::fs::write(project_path.join("Cargo.toml"), cargo_toml)
        .expect("Failed to write Cargo.toml");

    // Create README.md
    let readme = r#"# Test Project

This is a test project for visual testing of Zed.

## Features

- Feature 1
- Feature 2
- Feature 3

## Usage

```bash
cargo run
```
"#;
    std::fs::write(project_path.join("README.md"), readme).expect("Failed to write README.md");
}

#[cfg(target_os = "macos")]
fn init_app_state(cx: &mut App) -> Arc<AppState> {
    use fs::Fs;
    use session::Session;
    use settings::SettingsStore;

    if !cx.has_global::<SettingsStore>() {
        let settings_store = SettingsStore::test(cx);
        cx.set_global(settings_store);
    }

    let in_memory = std::env::var_os("LUMA_TOOL_WINDOWS_VISUAL")
        .is_some_and(|output| in_memory_workbench(Path::new(&output)));
    let fs: Arc<dyn Fs> = if in_memory {
        fs::FakeFs::new(cx.background_executor().clone())
    } else {
        fs::RealFs::new(None, cx.background_executor().clone())
    };
    <dyn Fs>::set_global(fs.clone(), cx);

    let languages = Arc::new(language::LanguageRegistry::test(
        cx.background_executor().clone(),
    ));
    let clock = Arc::new(clock::FakeSystemClock::new());
    let http_client = http_client::FakeHttpClient::with_404_response();
    let client = client::Client::new(clock, http_client, cx);
    let session = cx.new(|cx| session::AppSession::new(Session::test(), cx));
    let user_store = cx.new(|cx| client::UserStore::new(client.clone(), cx));
    let workspace_store = cx.new(|cx| workspace::WorkspaceStore::new(client.clone(), cx));

    theme_settings::init(theme::LoadThemes::JustBase, cx);
    client::init(&client, cx);

    let app_state = Arc::new(AppState {
        client,
        managed_resources: AppState::create_managed_resources(fs.clone(), cx),
        fs,
        languages,
        user_store,
        workspace_store,
        build_window_options: |_, _| {
            if std::env::var_os("LUMA_TOOL_WINDOWS_VISUAL").is_some_and(|out| {
                let output = Path::new(&out);
                output.ends_with("transfer")
                    || split_dock::requested(output)
                    || in_memory_workbench(output)
            }) {
                window_transfer::options()
            } else {
                WindowOptions::default()
            }
        },
        session,
    });
    AppState::set_global(app_state.clone(), cx);
    app_state
}

/// Runs visual tests for breakpoint hover states in the editor gutter.
///
/// This test captures three states:
/// 1. Gutter with line numbers, no breakpoint hover (baseline)
/// 2. Gutter with breakpoint hover indicator (gray circle)
/// 3. Gutter with breakpoint hover AND tooltip
#[cfg(target_os = "macos")]
fn run_breakpoint_hover_visual_tests(
    app_state: Arc<AppState>,
    cx: &mut VisualTestAppContext,
    update_baseline: bool,
) -> Result<TestResult> {
    // Create a temporary directory with a simple test file
    let temp_dir = tempfile::tempdir()?;
    let temp_path = temp_dir.keep();
    let canonical_temp = temp_path.canonicalize()?;
    let project_path = canonical_temp.join("project");
    std::fs::create_dir_all(&project_path)?;

    // Create a simple file with a few lines
    let src_dir = project_path.join("src");
    std::fs::create_dir_all(&src_dir)?;

    let test_content = r#"fn main() {
    println!("Hello");
    let x = 42;
}
"#;
    std::fs::write(src_dir.join("test.rs"), test_content)?;

    // Create a small window - just big enough to show gutter and a few lines
    let window_size = size(px(300.0), px(200.0));
    let bounds = Bounds {
        origin: point(px(0.0), px(0.0)),
        size: window_size,
    };

    // Create project
    let project = cx.update(|cx| {
        project::Project::local(
            app_state.client.clone(),
            app_state.managed_resources.clone(),
            app_state.user_store.clone(),
            app_state.languages.clone(),
            app_state.fs.clone(),
            None,
            project::LocalProjectFlags {
                init_worktree_trust: false,
                ..Default::default()
            },
            cx,
        )
    });

    // Open workspace window
    let project_for_window = project;
    let app_state_for_window = app_state.clone();
    let workspace_window: WindowHandle<Workspace> = open_visual_window(
        cx,
        WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            focus: false,
            show: false,
            ..Default::default()
        },
        move |window, cx| {
            cx.new(|cx| Workspace::new(None, project_for_window, app_state_for_window, window, cx))
        },
    )
    .context("Failed to open breakpoint test window")?;

    cx.run_until_parked();

    // Add the project as a worktree
    let add_worktree_task = workspace_window
        .update(cx, |workspace, _window, cx| {
            let project = workspace.project().clone();
            project.update(cx, |project, cx| {
                project.find_or_create_worktree(&project_path, true, cx)
            })
        })
        .context("Failed to start adding worktree")?;

    cx.background_executor.allow_parking();
    let worktree_result = cx.foreground_executor.block_test(add_worktree_task);
    cx.background_executor.forbid_parking();
    worktree_result.context("Failed to add worktree")?;

    cx.run_until_parked();

    // Open the test file
    let open_file_task = workspace_window
        .update(cx, |workspace, window, cx| {
            let worktree = workspace.project().read(cx).worktrees(cx).next();
            if let Some(worktree) = worktree {
                let worktree_id = worktree.read(cx).id();
                let rel_path: std::sync::Arc<util::rel_path::RelPath> =
                    util::rel_path::rel_path("src/test.rs").into();
                let project_path: project::ProjectPath = (worktree_id, rel_path).into();
                Some(workspace.open_path(project_path, None, true, window, cx))
            } else {
                None
            }
        })
        .log_err()
        .flatten();

    if let Some(task) = open_file_task {
        cx.background_executor.allow_parking();
        cx.foreground_executor.block_test(task).log_err();
        cx.background_executor.forbid_parking();
    }

    cx.run_until_parked();

    // Wait for the editor to fully load
    for _ in 0..10 {
        cx.advance_clock(Duration::from_millis(100));
        cx.run_until_parked();
    }

    // Refresh window
    cx.update_window(workspace_window.into(), |_, window, _cx| {
        window.refresh();
    })?;

    cx.run_until_parked();

    // Test 1: Gutter visible with line numbers, no breakpoint hover
    let test1_result = run_visual_test(
        "breakpoint_hover_none",
        workspace_window.into(),
        cx,
        update_baseline,
    )?;

    // Test 2: Breakpoint hover indicator (circle) visible
    // The gutter is on the left side. We need to position the mouse over the gutter area
    // for line 1. The breakpoint indicator appears in the leftmost part of the gutter.
    //
    // The breakpoint hover requires multiple steps:
    // 1. Draw to register mouse listeners
    // 2. Mouse move to trigger gutter_hovered and create GutterHoverButton
    // 3. Wait 200ms for is_active to become true
    // 4. Draw again to render the indicator
    //
    // The gutter_position should be in the gutter area to trigger the gutter hover button.
    // The button_position should be directly over the breakpoint icon button for tooltip hover.
    // Based on debug output: button is at origin=(3.12, 66.5) with size=(14, 16)
    let gutter_position = point(px(30.0), px(85.0));
    let button_position = point(px(10.0), px(75.0)); // Center of the breakpoint button

    // Step 1: Initial draw to register mouse listeners
    cx.update_window(workspace_window.into(), |_, window, cx| {
        window.draw(cx).clear(cx);
    })?;
    cx.run_until_parked();

    // Step 2: Simulate mouse move into gutter area
    cx.simulate_mouse_move(
        workspace_window.into(),
        gutter_position,
        None,
        Modifiers::default(),
    );

    // Step 3: Advance clock past 200ms debounce
    cx.advance_clock(Duration::from_millis(300));
    cx.run_until_parked();

    // Step 4: Draw again to pick up the indicator state change
    cx.update_window(workspace_window.into(), |_, window, cx| {
        window.draw(cx).clear(cx);
    })?;
    cx.run_until_parked();

    // Step 5: Another mouse move to keep hover state active
    cx.simulate_mouse_move(
        workspace_window.into(),
        gutter_position,
        None,
        Modifiers::default(),
    );

    // Step 6: Final draw
    cx.update_window(workspace_window.into(), |_, window, cx| {
        window.draw(cx).clear(cx);
    })?;
    cx.run_until_parked();

    let test2_result = run_visual_test(
        "breakpoint_hover_circle",
        workspace_window.into(),
        cx,
        update_baseline,
    )?;

    // Test 3: Breakpoint hover with tooltip visible
    // The tooltip delay is 500ms (TOOLTIP_SHOW_DELAY constant)
    // We need to position the mouse directly over the breakpoint button for the tooltip to show.
    // The button hitbox is approximately at (3.12, 66.5) with size (14, 16).

    // Move mouse directly over the button to trigger tooltip hover
    cx.simulate_mouse_move(
        workspace_window.into(),
        button_position,
        None,
        Modifiers::default(),
    );

    // Draw to register the button's tooltip hover listener
    cx.update_window(workspace_window.into(), |_, window, cx| {
        window.draw(cx).clear(cx);
    })?;
    cx.run_until_parked();

    // Move mouse over button again to trigger tooltip scheduling
    cx.simulate_mouse_move(
        workspace_window.into(),
        button_position,
        None,
        Modifiers::default(),
    );

    // Advance clock past TOOLTIP_SHOW_DELAY (500ms)
    cx.advance_clock(TOOLTIP_SHOW_DELAY + Duration::from_millis(100));
    cx.run_until_parked();

    // Draw to render the tooltip
    cx.update_window(workspace_window.into(), |_, window, cx| {
        window.draw(cx).clear(cx);
    })?;
    cx.run_until_parked();

    // Refresh window
    cx.update_window(workspace_window.into(), |_, window, _cx| {
        window.refresh();
    })?;

    cx.run_until_parked();

    let test3_result = run_visual_test(
        "breakpoint_hover_tooltip",
        workspace_window.into(),
        cx,
        update_baseline,
    )?;

    // Clean up: remove worktrees to stop background scanning
    workspace_window
        .update(cx, |workspace, _window, cx| {
            let project = workspace.project().clone();
            project.update(cx, |project, cx| {
                let worktree_ids: Vec<_> =
                    project.worktrees(cx).map(|wt| wt.read(cx).id()).collect();
                for id in worktree_ids {
                    project.remove_worktree(id, cx);
                }
            });
        })
        .log_err();

    cx.run_until_parked();

    // Close the window
    cx.update_window(workspace_window.into(), |_, window, _cx| {
        window.remove_window();
    })
    .log_err();

    cx.run_until_parked();

    // Give background tasks time to finish
    for _ in 0..15 {
        cx.advance_clock(Duration::from_millis(100));
        cx.run_until_parked();
    }

    // Return combined result
    match (&test1_result, &test2_result, &test3_result) {
        (TestResult::Passed, TestResult::Passed, TestResult::Passed) => Ok(TestResult::Passed),
        (TestResult::BaselineUpdated(p), _, _)
        | (_, TestResult::BaselineUpdated(p), _)
        | (_, _, TestResult::BaselineUpdated(p)) => Ok(TestResult::BaselineUpdated(p.clone())),
    }
}

/// Runs visual tests for the settings UI sub-page auto-open feature.
///
/// This test verifies that when opening settings via OpenSettingsAt with a path
/// that maps to a single SubPageLink, the sub-page is automatically opened.
///
/// This test captures two states:
/// 1. Settings opened with a path that maps to multiple items (no auto-open)
/// 2. Settings opened with a path that maps to a single SubPageLink (auto-opens sub-page)
#[cfg(target_os = "macos")]
fn run_settings_ui_subpage_visual_tests(
    app_state: Arc<AppState>,
    cx: &mut VisualTestAppContext,
    update_baseline: bool,
) -> Result<TestResult> {
    // Create a workspace window for dispatching actions
    let window_size = size(px(1280.0), px(800.0));
    let bounds = Bounds {
        origin: point(px(0.0), px(0.0)),
        size: window_size,
    };

    let project = cx.update(|cx| {
        project::Project::local(
            app_state.client.clone(),
            app_state.managed_resources.clone(),
            app_state.user_store.clone(),
            app_state.languages.clone(),
            app_state.fs.clone(),
            None,
            project::LocalProjectFlags {
                init_worktree_trust: false,
                ..Default::default()
            },
            cx,
        )
    });

    let project_for_window = project;
    let app_state_for_window = app_state.clone();
    let workspace_window: WindowHandle<MultiWorkspace> = open_visual_window(
        cx,
        WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            focus: false,
            show: false,
            ..Default::default()
        },
        move |window, cx| {
            let workspace = cx.new(|cx| {
                Workspace::new(None, project_for_window, app_state_for_window, window, cx)
            });
            cx.new(|cx| MultiWorkspace::new(workspace, window, cx))
        },
    )
    .context("Failed to open workspace window")?;

    cx.run_until_parked();

    // Test 1: Open settings with a path that maps to multiple items (e.g., "agent")
    // This should NOT auto-open a sub-page since multiple items match
    workspace_window
        .update(cx, |_workspace, window, cx| {
            window.dispatch_action(
                Box::new(OpenSettingsAt {
                    path: "agent".to_string(),
                    target: None,
                }),
                cx,
            );
        })
        .context("Failed to dispatch OpenSettingsAt for multiple items")?;

    cx.run_until_parked();

    // Find the settings window
    let settings_window_1 = cx
        .update(|cx| {
            cx.windows()
                .into_iter()
                .find_map(|window| window.downcast::<SettingsWindow>())
        })
        .context("Settings window not found")?;

    // Refresh and capture screenshot
    cx.update_window(settings_window_1.into(), |_, window, _cx| {
        window.refresh();
    })?;
    cx.run_until_parked();

    let test1_result = run_visual_test(
        "settings_ui_no_auto_open",
        settings_window_1.into(),
        cx,
        update_baseline,
    )?;

    // Close the settings window
    cx.update_window(settings_window_1.into(), |_, window, _cx| {
        window.remove_window();
    })
    .log_err();
    cx.run_until_parked();

    // Test 2: Open settings with a path that maps to a single SubPageLink
    // "edit_predictions.providers" maps to the "Configure Providers" SubPageLink
    // This should auto-open the sub-page
    workspace_window
        .update(cx, |_workspace, window, cx| {
            window.dispatch_action(
                Box::new(OpenSettingsAt {
                    path: "edit_predictions.providers".to_string(),
                    target: None,
                }),
                cx,
            );
        })
        .context("Failed to dispatch OpenSettingsAt for single SubPageLink")?;

    cx.run_until_parked();

    // Find the new settings window
    let settings_window_2 = cx
        .update(|cx| {
            cx.windows()
                .into_iter()
                .find_map(|window| window.downcast::<SettingsWindow>())
        })
        .context("Settings window not found for sub-page test")?;

    // Refresh and capture screenshot
    cx.update_window(settings_window_2.into(), |_, window, _cx| {
        window.refresh();
    })?;
    cx.run_until_parked();

    let test2_result = run_visual_test(
        "settings_ui_subpage_auto_open",
        settings_window_2.into(),
        cx,
        update_baseline,
    )?;

    // Clean up: close the settings window
    cx.update_window(settings_window_2.into(), |_, window, _cx| {
        window.remove_window();
    })
    .log_err();
    cx.run_until_parked();

    // Clean up: close the workspace window
    cx.update_window(workspace_window.into(), |_, window, _cx| {
        window.remove_window();
    })
    .log_err();
    cx.run_until_parked();

    // Give background tasks time to finish
    for _ in 0..5 {
        cx.advance_clock(Duration::from_millis(100));
        cx.run_until_parked();
    }

    // Return combined result
    match (&test1_result, &test2_result) {
        (TestResult::Passed, TestResult::Passed) => Ok(TestResult::Passed),
        (TestResult::BaselineUpdated(p), _) | (_, TestResult::BaselineUpdated(p)) => {
            Ok(TestResult::BaselineUpdated(p.clone()))
        }
    }
}

/// Runs visual tests for the diff review button in git diff views.
///
/// This test captures three states:
/// 1. Diff view with feature flag enabled (button visible)
/// 2. Diff view with feature flag disabled (no button)
/// 3. Regular editor with feature flag enabled (no button - only shows in diff views)
#[cfg(target_os = "macos")]
fn run_diff_review_visual_tests(
    app_state: Arc<AppState>,
    cx: &mut VisualTestAppContext,
    update_baseline: bool,
) -> Result<TestResult> {
    // Create a temporary directory with test files and a real git repo
    let temp_dir = tempfile::tempdir()?;
    let temp_path = temp_dir.keep();
    let canonical_temp = temp_path.canonicalize()?;
    let project_path = canonical_temp.join("project");
    std::fs::create_dir_all(&project_path)?;

    // Initialize a real git repository
    std::process::Command::new("git")
        .args(["init"])
        .current_dir(&project_path)
        .output()?;

    // Configure git user for commits
    std::process::Command::new("git")
        .args(["config", "user.email", "test@test.com"])
        .current_dir(&project_path)
        .output()?;
    std::process::Command::new("git")
        .args(["config", "user.name", "Test User"])
        .current_dir(&project_path)
        .output()?;

    // Create a test file with original content
    let original_content = "// Original content\n";
    std::fs::write(project_path.join("thread-view.tsx"), original_content)?;

    // Commit the original file
    std::process::Command::new("git")
        .args(["add", "thread-view.tsx"])
        .current_dir(&project_path)
        .output()?;
    std::process::Command::new("git")
        .args(["commit", "-m", "Initial commit"])
        .current_dir(&project_path)
        .output()?;

    // Modify the file to create a diff
    let modified_content = r#"import { ScrollArea } from 'components';
import { ButtonAlt, Tooltip } from 'ui';
import { Message, FileEdit } from 'types';
import { AiPaneTabContext } from 'context';
"#;
    std::fs::write(project_path.join("thread-view.tsx"), modified_content)?;

    // Create window for the diff view - sized to show just the editor
    let window_size = size(px(600.0), px(400.0));
    let bounds = Bounds {
        origin: point(px(0.0), px(0.0)),
        size: window_size,
    };

    // Create project
    let project = cx.update(|cx| {
        project::Project::local(
            app_state.client.clone(),
            app_state.managed_resources.clone(),
            app_state.user_store.clone(),
            app_state.languages.clone(),
            app_state.fs.clone(),
            None,
            project::LocalProjectFlags {
                init_worktree_trust: false,
                ..Default::default()
            },
            cx,
        )
    });

    // Add the test directory as a worktree
    let add_worktree_task = project.update(cx, |project, cx| {
        project.find_or_create_worktree(&project_path, true, cx)
    });

    cx.background_executor.allow_parking();
    cx.foreground_executor
        .block_test(add_worktree_task)
        .log_err();
    cx.background_executor.forbid_parking();

    cx.run_until_parked();

    // Wait for worktree to be fully scanned and git status to be detected
    for _ in 0..5 {
        cx.advance_clock(Duration::from_millis(100));
        cx.run_until_parked();
    }

    // Test 1: Diff view with feature flag enabled
    // Enable the feature flag
    cx.update(|cx| {
        cx.update_flags(true, vec!["diff-review".to_string()]);
    });

    let project_for_window = project.clone();
    let app_state_for_window = app_state.clone();
    let workspace_window: WindowHandle<Workspace> = open_visual_window(
        cx,
        WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            focus: false,
            show: false,
            ..Default::default()
        },
        move |window, cx| {
            cx.new(|cx| Workspace::new(None, project_for_window, app_state_for_window, window, cx))
        },
    )
    .context("Failed to open diff review test window")?;

    cx.run_until_parked();

    // Create and add the ProjectDiff using the public deploy_at method
    workspace_window
        .update(cx, |workspace, window, cx| {
            ProjectDiff::deploy_at(workspace, None, window, cx);
        })
        .log_err();

    // Wait for diff to render
    for _ in 0..5 {
        cx.advance_clock(Duration::from_millis(100));
        cx.run_until_parked();
    }

    // Refresh window
    cx.update_window(workspace_window.into(), |_, window, _cx| {
        window.refresh();
    })?;

    cx.run_until_parked();

    // Capture Test 1: Diff with flag enabled
    let test1_result = run_visual_test(
        "diff_review_button_enabled",
        workspace_window.into(),
        cx,
        update_baseline,
    )?;

    // Test 2: Diff view with feature flag disabled
    // Disable the feature flag
    cx.update(|cx| {
        cx.update_flags(false, vec![]);
    });

    // Refresh window
    cx.update_window(workspace_window.into(), |_, window, _cx| {
        window.refresh();
    })?;

    for _ in 0..3 {
        cx.advance_clock(Duration::from_millis(100));
        cx.run_until_parked();
    }

    // Capture Test 2: Diff with flag disabled
    let test2_result = run_visual_test(
        "diff_review_button_disabled",
        workspace_window.into(),
        cx,
        update_baseline,
    )?;

    // Test 3: Regular editor with flag enabled (should NOT show button)
    // Re-enable the feature flag
    cx.update(|cx| {
        cx.update_flags(true, vec!["diff-review".to_string()]);
    });

    // Create a new window with just a regular editor
    let project_for_window = project.clone();
    let app_state_for_window = app_state.clone();
    let regular_window: WindowHandle<Workspace> = open_visual_window(
        cx,
        WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            focus: false,
            show: false,
            ..Default::default()
        },
        move |window, cx| {
            cx.new(|cx| Workspace::new(None, project_for_window, app_state_for_window, window, cx))
        },
    )
    .context("Failed to open regular editor window")?;

    cx.run_until_parked();

    // Open a regular file (not a diff view)
    let open_file_task = regular_window
        .update(cx, |workspace, window, cx| {
            let worktree = workspace.project().read(cx).worktrees(cx).next();
            if let Some(worktree) = worktree {
                let worktree_id = worktree.read(cx).id();
                let rel_path: std::sync::Arc<util::rel_path::RelPath> =
                    util::rel_path::rel_path("thread-view.tsx").into();
                let project_path: project::ProjectPath = (worktree_id, rel_path).into();
                Some(workspace.open_path(project_path, None, true, window, cx))
            } else {
                None
            }
        })
        .log_err()
        .flatten();

    if let Some(task) = open_file_task {
        cx.background_executor.allow_parking();
        cx.foreground_executor.block_test(task).log_err();
        cx.background_executor.forbid_parking();
    }

    // Wait for file to open
    for _ in 0..3 {
        cx.advance_clock(Duration::from_millis(100));
        cx.run_until_parked();
    }

    // Refresh window
    cx.update_window(regular_window.into(), |_, window, _cx| {
        window.refresh();
    })?;

    cx.run_until_parked();

    // Capture Test 3: Regular editor with flag enabled (no button)
    let test3_result = run_visual_test(
        "diff_review_button_regular_editor",
        regular_window.into(),
        cx,
        update_baseline,
    )?;

    // Test 4: Show the diff review overlay on the regular editor
    regular_window
        .update(cx, |workspace, window, cx| {
            // Get the first editor from the workspace
            let editors: Vec<_> = workspace.items_of_type::<editor::Editor>(cx).collect();
            if let Some(editor) = editors.into_iter().next() {
                editor.update(cx, |editor, cx| {
                    editor.show_diff_review_overlay(DisplayRow(1)..DisplayRow(1), window, cx);
                });
            }
        })
        .log_err();

    // Wait for overlay to render
    for _ in 0..3 {
        cx.advance_clock(Duration::from_millis(100));
        cx.run_until_parked();
    }

    // Refresh window
    cx.update_window(regular_window.into(), |_, window, _cx| {
        window.refresh();
    })?;

    cx.run_until_parked();

    // Capture Test 4: Regular editor with overlay shown
    let test4_result = run_visual_test(
        "diff_review_overlay_shown",
        regular_window.into(),
        cx,
        update_baseline,
    )?;

    // Test 5: Type text into the diff review prompt and submit it
    // First, get the prompt editor from the overlay and type some text
    regular_window
        .update(cx, |workspace, window, cx| {
            let editors: Vec<_> = workspace.items_of_type::<editor::Editor>(cx).collect();
            if let Some(editor) = editors.into_iter().next() {
                editor.update(cx, |editor, cx| {
                    // Get the prompt editor from the overlay and insert text
                    if let Some(prompt_editor) = editor.diff_review_prompt_editor().cloned() {
                        prompt_editor.update(cx, |prompt_editor: &mut editor::Editor, cx| {
                            prompt_editor.insert(
                                "This change needs better error handling",
                                window,
                                cx,
                            );
                        });
                    }
                });
            }
        })
        .log_err();

    // Wait for text to be inserted
    for _ in 0..3 {
        cx.advance_clock(Duration::from_millis(100));
        cx.run_until_parked();
    }

    // Refresh window
    cx.update_window(regular_window.into(), |_, window, _cx| {
        window.refresh();
    })?;

    cx.run_until_parked();

    // Capture Test 5: Diff review overlay with typed text
    let test5_result = run_visual_test(
        "diff_review_overlay_with_text",
        regular_window.into(),
        cx,
        update_baseline,
    )?;

    // Test 6: Submit a comment to store it locally
    regular_window
        .update(cx, |workspace, window, cx| {
            let editors: Vec<_> = workspace.items_of_type::<editor::Editor>(cx).collect();
            if let Some(editor) = editors.into_iter().next() {
                editor.update(cx, |editor, cx| {
                    // Submit the comment that was typed in test 5
                    editor.submit_diff_review_comment(window, cx);
                });
            }
        })
        .log_err();

    // Wait for comment to be stored
    for _ in 0..3 {
        cx.advance_clock(Duration::from_millis(100));
        cx.run_until_parked();
    }

    // Refresh window
    cx.update_window(regular_window.into(), |_, window, _cx| {
        window.refresh();
    })?;

    cx.run_until_parked();

    // Capture Test 6: Overlay with one stored comment
    let test6_result = run_visual_test(
        "diff_review_one_comment",
        regular_window.into(),
        cx,
        update_baseline,
    )?;

    // Test 7: Add more comments to show multiple comments expanded
    regular_window
        .update(cx, |workspace, window, cx| {
            let editors: Vec<_> = workspace.items_of_type::<editor::Editor>(cx).collect();
            if let Some(editor) = editors.into_iter().next() {
                editor.update(cx, |editor, cx| {
                    // Add second comment
                    if let Some(prompt_editor) = editor.diff_review_prompt_editor().cloned() {
                        prompt_editor.update(cx, |pe, cx| {
                            pe.insert("Second comment about imports", window, cx);
                        });
                    }
                    editor.submit_diff_review_comment(window, cx);

                    // Add third comment
                    if let Some(prompt_editor) = editor.diff_review_prompt_editor().cloned() {
                        prompt_editor.update(cx, |pe, cx| {
                            pe.insert("Third comment about naming conventions", window, cx);
                        });
                    }
                    editor.submit_diff_review_comment(window, cx);
                });
            }
        })
        .log_err();

    // Wait for comments to be stored
    for _ in 0..3 {
        cx.advance_clock(Duration::from_millis(100));
        cx.run_until_parked();
    }

    // Refresh window
    cx.update_window(regular_window.into(), |_, window, _cx| {
        window.refresh();
    })?;

    cx.run_until_parked();

    // Capture Test 7: Overlay with multiple comments expanded
    let test7_result = run_visual_test(
        "diff_review_multiple_comments_expanded",
        regular_window.into(),
        cx,
        update_baseline,
    )?;

    // Test 8: Collapse the comments section
    regular_window
        .update(cx, |workspace, _window, cx| {
            let editors: Vec<_> = workspace.items_of_type::<editor::Editor>(cx).collect();
            if let Some(editor) = editors.into_iter().next() {
                editor.update(cx, |editor, cx| {
                    // Toggle collapse using the public method
                    editor.set_diff_review_comments_expanded(false, cx);
                });
            }
        })
        .log_err();

    // Wait for UI to update
    for _ in 0..3 {
        cx.advance_clock(Duration::from_millis(100));
        cx.run_until_parked();
    }

    // Refresh window
    cx.update_window(regular_window.into(), |_, window, _cx| {
        window.refresh();
    })?;

    cx.run_until_parked();

    // Capture Test 8: Comments collapsed
    let test8_result = run_visual_test(
        "diff_review_comments_collapsed",
        regular_window.into(),
        cx,
        update_baseline,
    )?;

    // Clean up: remove worktrees to stop background scanning
    workspace_window
        .update(cx, |workspace, _window, cx| {
            let project = workspace.project().clone();
            project.update(cx, |project, cx| {
                let worktree_ids: Vec<_> =
                    project.worktrees(cx).map(|wt| wt.read(cx).id()).collect();
                for id in worktree_ids {
                    project.remove_worktree(id, cx);
                }
            });
        })
        .log_err();

    cx.run_until_parked();

    // Close windows
    cx.update_window(workspace_window.into(), |_, window, _cx| {
        window.remove_window();
    })
    .log_err();
    cx.update_window(regular_window.into(), |_, window, _cx| {
        window.remove_window();
    })
    .log_err();

    cx.run_until_parked();

    // Give background tasks time to finish
    for _ in 0..15 {
        cx.advance_clock(Duration::from_millis(100));
        cx.run_until_parked();
    }

    // Return combined result
    let all_results = [
        &test1_result,
        &test2_result,
        &test3_result,
        &test4_result,
        &test5_result,
        &test6_result,
        &test7_result,
        &test8_result,
    ];

    // Combine results: if any test updated a baseline, return BaselineUpdated;
    // otherwise return Passed. The exhaustive match ensures the compiler
    // verifies we handle all TestResult variants.
    let result = all_results
        .iter()
        .fold(TestResult::Passed, |acc, r| match r {
            TestResult::Passed => acc,
            TestResult::BaselineUpdated(p) => TestResult::BaselineUpdated(p.clone()),
        });
    Ok(result)
}

#[cfg(target_os = "macos")]
fn visual_attachment() -> Result<String> {
    scaled_attachment(164)
}

#[cfg(target_os = "macos")]
fn scaled_attachment(side: u32) -> Result<String> {
    use base64::Engine as _;
    let mut bytes = std::io::Cursor::new(Vec::new());
    image::load_from_memory(EMBEDDED_TEST_IMAGE)?
        .thumbnail(side, side)
        .write_to(&mut bytes, image::ImageFormat::Png)?;
    Ok(base64::engine::general_purpose::STANDARD.encode(bytes.into_inner()))
}

#[cfg(target_os = "macos")]
fn native_runtime_fixture() -> Result<()> {
    use serde_json::{Value, json};
    use std::io::BufRead as _;
    let cwd = std::env::current_dir()?;
    let replay = cwd.ends_with("orders") || cwd.ends_with("orders-native");
    let logged_out = cwd.ends_with("signed-out");
    let details = cwd.ends_with("inspector");
    let gallery = cwd.ends_with("gallery");
    let mut turns = 0;
    let mut quota_reads = 0;
    let mut resumed = false;
    let mut pending_steer = None;
    for line in std::io::stdin().lock().lines() {
        let request: Value = serde_json::from_str(&line?)?;
        let id = &request["id"];
        let method = request["method"].as_str().unwrap_or_default();
        if replay && agent_replay::respond(&request, &mut turns)? {
            continue;
        }
        if id == "approval" {
            anyhow::ensure!(request["result"]["decision"] == "decline");
            println!(
                "{}",
                json!({"method":"turn/completed","params":{"threadId":"sample","turn":{"id":"turn","status":"completed"}}})
            );
            continue;
        }
        if id == "question" {
            anyhow::ensure!(
                request["result"] == json!({"answers":{"coverage":{"answers":["compatibility"]}}}),
                "The custom answer did not reach the requested field"
            );
            let steering_id = pending_steer
                .take()
                .context("Duplicate question response")?;
            println!("{}", json!({"id":steering_id,"result":{"turnId":"turn"}}));
            println!(
                "{}",
                json!({"method":"item/agentMessage/delta","params":{"threadId":"sample","turnId":"turn","itemId":"updated","delta":"我会保留现有接口，补充兼容性和边界条件的回归用例。"}})
            );
            println!(
                "{}",
                json!({"id":"approval","method":"item/commandExecution/requestApproval","params":{"threadId":"sample","turnId":"turn","command":"printf '%s' '**[inspect](file.txt)**'","cwd":cwd,"reason":"打印包含 Markdown 符号的测试文本。"}})
            );
            continue;
        }
        let result = match method {
            "initialize" if replay => json!({"userAgent":"fixture/0.179.0"}),
            "initialize" => json!({"userAgent":"fixture/0.177.3"}),
            "account/rateLimits/read" if replay => {
                quota_reads += 1;
                json!({"rateLimitsByLimitId":{
                "codex":{"limitId":"codex","limitName":"Codex","primary":{"usedPercent":if quota_reads==1{31}else{33},"windowDurationMins":300},"secondary":{"usedPercent":42,"windowDurationMins":10080}},
                "more":{"limitId":"more","limitName":"Build","primary":{"usedPercent":85,"windowDurationMins":60}}
            },"ordinaryUsageAllowed":true})
            }
            "account/rateLimits/read" => json!({}),
            "thread/list" if replay || gallery => {
                anyhow::ensure!(request["params"]["currentAccountOnly"] == true);
                json!({"data":[{"id":"sample","cwd":cwd,"modelProvider":"openai","name":"OrderServiceTest","status":{"type":"idle"}}],"nextCursor":null})
            }
            "thread/turns/list" if replay => {
                json!({"data":agent_replay::history()?,"nextCursor":null})
            }
            "model/list" if replay => {
                json!({"data":[{"id":"test-model","model":"test-model","displayName":"Codex Test","inputModalities":["text","image"],
                "serviceTiers":[{"id":"priority","name":"Fast","description":"Low latency"},{"id":"ultrafast","name":"Ultrafast","description":"Synthetic tier"}],
                "defaultServiceTier":"priority","defaultReasoningEffort":"medium","supportedReasoningEfforts":[{"reasoningEffort":"medium"},{"reasoningEffort":"high"}]},
                {"id":"alternate","model":"alternate","displayName":"Codex Mini","inputModalities":["text"],"defaultReasoningEffort":"medium","supportedReasoningEfforts":[{"reasoningEffort":"medium"}]}]})
            }
            "configRequirements/read" => json!({"requirements":null}),
            "permissionProfile/list" => {
                json!({"data":[{"id":":read-only","allowed":true},{"id":":workspace","allowed":true},{"id":":danger-full-access","allowed":true}],"nextCursor":null})
            }
            "experimentalFeature/list" => {
                json!({"data":[{"name":"guardian_approval","enabled":true,"stage":"stable"}],"nextCursor":null})
            }
            "initialized" => continue,
            "account/read" if logged_out => json!({"account":null}),
            "account/read" => {
                json!({"account":{"type":"chatgpt","planType":"plus"},"userId":"sample"})
            }
            "model/list" if details => {
                let models = (1..=7).map(|index| json!({
                    "model": if index == 1 {"test-model".to_string()} else {format!("model-{index}")},
                    "displayName":format!("Codex Test {index}"),"inputModalities":["text","image"],
                    "defaultReasoningEffort":"medium","supportedReasoningEfforts":
                        (["minimal","low","medium","high","xhigh"].map(|level|json!({"reasoningEffort":level})))
                })).collect::<Vec<_>>();
                json!({"data":models})
            }
            "model/list" => {
                json!({"data":[{"model":"test-model","displayName":"Codex Test","inputModalities":["text","image"],"additionalSpeedTiers":["fast"],"defaultReasoningEffort":"medium","supportedReasoningEfforts":[{"reasoningEffort":"medium"},{"reasoningEffort":"high"}]}]})
            }
            "skills/list" => json!({"data":[{"cwd":cwd,"skills":[]}]}),
            "thread/read" if gallery || replay => {
                json!({"thread":{"id":"sample","cwd":cwd,"modelProvider":"openai","model":"test-model","reasoningEffort":"high","status":{"type":"idle"}}})
            }
            "thread/start" | "thread/resume" => {
                let mut thread = json!({"id":"sample","cwd":cwd,"modelProvider":"openai"});
                if replay && method == "thread/start" {
                    anyhow::ensure!(
                        request["params"]["dynamicTools"][0]["name"] == "luma_project_overview_v1"
                    );
                } else if method == "thread/resume" && replay {
                    anyhow::ensure!(request["params"]["excludeTurns"] == true);
                    thread["turns"] = json!([]);
                } else if method == "thread/resume" {
                    anyhow::ensure!(gallery && request["params"]["threadId"] == "sample");
                    anyhow::ensure!(request["params"]["model"] == "test-model");
                    anyhow::ensure!(
                        request["params"]["config"]["model_reasoning_effort"] == "high"
                    );
                    resumed = true;
                    let data = visual_attachment()?;
                    thread["turns"] = json!([
                        {"id":"turn-1","status":"completed","itemsView":"full","items":[
                            {"type":"userMessage","id":"initial","content":[
                                {"type":"image","url":format!("data:image/png;base64,{data}")},
                                {"type":"text","text":"这是什么图标？"}]},
                            {"type":"agentMessage","id":"answer-1","text":"这是 Luma 的图标。"}
                        ]},
                        {"id":"turn-2","status":"completed","itemsView":"full","items":[
                            {"type":"userMessage","id":"request","content":[{"type":"text","text":"请展示这张图片。"}]},
                            {"type":"agentMessage","id":"answer-2","text":"这是你要查看的图片。"},
                            {"type":"imageGeneration","id":"picture","status":"completed","result":data}
                        ]}
                    ]);
                }
                json!({
                    "thread":thread,
                    "model":"test-model",
                    "modelProvider":"openai",
                    "cwd":cwd,
                    "reasoningEffort":if gallery { "high" } else { "medium" },
                    "approvalsReviewer":"user",
                    "approvalPolicy":"on-request",
                    "sandbox":{"type":"readOnly","networkAccess":false}
                })
            }
            "thread/sample" if gallery => {
                let source = format!("turn-{}", if resumed { turns + 2 } else { turns });
                anyhow::ensure!(
                    request["params"]["expectedTurnId"] == source
                        && request["params"]["threadId"] == "sample"
                        && request["params"]["effort"] == "low"
                        && request["params"]["disableMcp"] == true
                );
                json!({"sourceTurnId":source,"responseId":"sample-1",
                    "text":(!resumed).then_some("再看看这个图标在深色背景下的效果。"),
                    "inputTokens":310,"cachedInputTokens":220,"outputTokens":18})
            }
            "turn/start" if gallery => {
                turns += 1;
                anyhow::ensure!(request["params"]["approvalsReviewer"] == "user");
                anyhow::ensure!(request["params"]["sandboxPolicy"]["type"] == "readOnly");
                anyhow::ensure!(request["params"]["effort"] == "high");
                anyhow::ensure!(request["params"]["model"] == "test-model");
                if resumed && turns == 1 {
                    println!(
                        "{}",
                        json!({"id":id,"error":{"code":-32600,"message":"fixture rejection"}})
                    );
                    continue;
                }
                let turn_id = format!("turn-{}", if resumed { turns + 2 } else { turns });
                println!(
                    "{}",
                    json!({"id":id,"result":{"turn":{"id":turn_id,"status":"inProgress"}}})
                );
                let mut items = vec![
                    json!({"type":"agentMessage","id":format!("answer-{turns}"),"phase":"final_answer",
                    "text":if turns==1 {"这是 Luma 的图标。"} else {"这是图标在浅色背景下的预览，深色背景还没有对比。"}}),
                ];
                if resumed {
                    items = vec![
                        json!({"type":"imageView","id":"inspection-1","path":"/tmp/image-one.png"}),
                        json!({"type":"imageView","id":"inspection-2","path":"/tmp/image-two.jpg"}),
                        json!({"type":"agentMessage","id":"remote","phase":"final_answer",
                        "text":"![示例图片](https://192.0.2.1/icon.png)\n\n![示例一](https://192.0.2.1/text.jpg)\n\n![示例二](https://192.0.2.1/gone.jpg)"}),
                    ];
                } else if turns == 2 {
                    items.push(json!({"type":"imageGeneration","id":"picture","status":"completed","result":visual_attachment()?}));
                }
                for item in items {
                    println!(
                        "{}",
                        json!({"method":"item/completed","params":{"threadId":"sample","turnId":turn_id,"item":item}})
                    );
                }
                for phase in ["started", "completed"] {
                    println!(
                        "{}",
                        json!({"method":format!("hook/{phase}"),"params":{"threadId":"sample","turnId":turn_id,
                        "run":{"eventName":"stop","executionMode":"sync","id":turn_id,"status":phase}}})
                    );
                }
                println!(
                    "{}",
                    json!({"method":"turn/completed","params":{"threadId":"sample","turn":{"id":turn_id,"status":"completed"}}})
                );
                continue;
            }
            "turn/start" => json!({"turn":{"id":"turn"}}),
            "thread/read" if details => json!({"thread":{"id":"sample","status":{"type":"idle"}}}),
            "thread/turns/list" if details => {
                json!({"data":[{"id":"turn","status":"completed","completedAt":1}]})
            }
            "turn/steer" => {
                anyhow::ensure!(request["params"]["expectedTurnId"] == "turn");
                anyhow::ensure!(pending_steer.replace(id.clone()).is_none());
                // The caller must process a server request while awaiting its steering receipt.
                println!(
                    "{}",
                    json!({
                        "id":"question", "method":"item/tool/requestUserInput",
                        "params":{
                            "threadId":"sample", "turnId":"turn", "itemId":"choose-tests",
                            "questions":[{
                                "id":"coverage", "header":"测试范围", "question":"还需要覆盖哪类测试？",
                                "isOther":true, "isSecret":false,
                                "options":[
                                    {"label":"单元测试","description":"检查每个函数的输入和输出。"},
                                    {"label":"集成测试","description":"验证多个模块协作时的行为。"}
                                ]
                            }]
                        }
                    })
                );
                continue;
            }
            _ => anyhow::bail!("unexpected fixture method"),
        };
        println!("{}", json!({"id":id,"result":result}));
        if details && method == "turn/start" {
            anyhow::ensure!(request["params"]["input"][0]["type"] == "image");
            println!(
                "{}",
                json!({"method":"account/rateLimits/updated","params":{"rateLimits":{
                    "limitId":"codex","primary":{"usedPercent":22,"windowDurationMins":300},
                    "secondary":{"usedPercent":46,"windowDurationMins":10080}
                }}})
            );
            for (method, data) in [
                (
                    "item/completed",
                    json!({"item":{"type":"agentMessage","id":"final","phase":"final_answer","text":"图片为 PNG 格式，尺寸是 1 × 1 像素。"}}),
                ),
                (
                    "thread/tokenUsage/updated",
                    json!({"tokenUsage":{"last":{"totalTokens":23040,"inputTokens":20480,"outputTokens":2560},"modelContextWindow":64000}}),
                ),
                (
                    "hook/started",
                    json!({"run":{"id":"finish","executionMode":"sync","eventName":"stop","status":"running"}}),
                ),
            ] {
                let mut params = data;
                params["threadId"] = json!("sample");
                params["turnId"] = json!("turn");
                println!("{}", json!({"method":method,"params":params}));
            }
        } else if method == "turn/start" {
            println!(
                "{}",
                json!({"method":"item/completed","params":{"threadId":"sample","turnId":"turn","item":{"type":"commandExecution","id":"check","status":"completed","command":"cargo check","aggregatedOutput":"Finished"}}})
            );
            println!(
                "{}",
                json!({"method":"item/agentMessage/delta","params":{"threadId":"sample","turnId":"turn","itemId":"answer","delta":"项目已通过编译检查。我会继续核对边界条件。"}})
            );
            println!(
                "{}",
                json!({"method":"thread/tokenUsage/updated","params":{"threadId":"sample","turnId":"turn","tokenUsage":{"last":{"totalTokens":3200,"inputTokens":2500,"outputTokens":700},"modelContextWindow":64000}}})
            );
        }
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn run_isolated_jdk_visual(output: &Path) -> Result<()> {
    use project::java_runtime::{inspect_jdk, scan_jdks};
    use std::{fs, os::unix::fs::PermissionsExt as _};

    anyhow::ensure!(
        output.is_absolute()
            && !output
                .components()
                .any(|part| part == std::path::Component::ParentDir),
        "LUMA_JDK_VISUAL must be an absolute directory without '..'"
    );
    let parent = output
        .ancestors()
        .find(|path| path.exists())
        .context("Missing JDK screenshot parent")?
        .canonicalize()?;
    anyhow::ensure!(
        !parent.ancestors().any(|dir| dir.ends_with("Contents/Home")
            || dir.join("Contents/Home/release").is_file()
            || dir.join("release").is_file() && dir.join("bin/java").is_file()),
        "Screenshots must stay outside JDK installations"
    );

    let structure = std::env::var_os("LUMA_JAVA_STRUCTURE_VISUAL").is_some();
    let isolated = tempfile::Builder::new()
        .prefix("luma-jdk-")
        .tempdir_in(if structure {
            std::env::temp_dir()
        } else {
            PathBuf::from("/private/tmp")
        })?;
    let base = isolated.path();
    let home = base.join("home");
    let root = base.join("store");
    let tmp = base.join("tmp");
    fs::create_dir_all(home.join("bin"))?;
    for module in ["api", "common", "persistence", "runtime", "test-support"] {
        for directory in [
            "src/main/java",
            "src/main/resources",
            "src/test/java",
            "src/test/resources",
        ] {
            fs::create_dir_all(root.join(module).join(directory))?;
        }
        fs::write(
            root.join(module).join("pom.xml"),
            format!("<project><artifactId>{module}</artifactId></project>"),
        )?;
    }
    fs::write(
        root.join("api/src/main/java/Example.java"),
        "class Example {}",
    )?;
    fs::create_dir(&tmp)?;
    let keys = std::env::vars_os().map(|(key, _)| key).collect::<Vec<_>>();
    // SAFETY: main has not started GPUI or its executors. Keep shell settings, account
    // credentials and inherited Java/Maven overrides out of the fixture.
    unsafe {
        for key in keys {
            if !matches!(
                key.to_str(),
                Some(
                    "LANG"
                        | "LC_ALL"
                        | "ZED_STATELESS"
                        | "XPC_SERVICE_NAME"
                        | "XPC_FLAGS"
                        | "__CF_USER_TEXT_ENCODING"
                        | "LUMA_JDK_VISUAL"
                        | "LUMA_JAVA_STRUCTURE_VISUAL"
                        | "LUMA_JDK_17"
                        | "LUMA_JDK_21"
                        | "LUMA_JDK_25"
                )
            ) {
                std::env::remove_var(key);
            }
        }
        std::env::set_var("HOME", &home);
        std::env::set_var("CFFIXED_USER_HOME", &home);
        std::env::set_var("GIT_CONFIG_GLOBAL", "/dev/null");
        std::env::set_var("GIT_CONFIG_NOSYSTEM", "1");
        std::env::set_var("TMPDIR", &tmp);
        std::env::set_var("PATH", home.join("bin"));
    }
    anyhow::ensure!(
        paths::home_dir() == &home
            && paths::settings_file().starts_with(&home)
            && paths::data_dir().starts_with(&home),
        "Expected isolated JDK settings and installation directories"
    );
    // Keep system JDKs out of screenshots and the SDK menu's selection order.
    let hidden = scan_jdks(&Default::default(), &[])
        .installations
        .into_iter()
        .map(|jdk| jdk.home)
        .collect::<Vec<_>>();
    let jdk17 = base.join("jdk-17");
    let jdk21 = home.join(".jdks/jdk-21");
    let jdk25 = paths::data_dir().join("jdks/jdk-25");
    for (major, directory) in [(17, &jdk17), (21, &jdk21), (25, &jdk25)] {
        let name = format!("LUMA_JDK_{major}");
        let (version, vendor, architecture) = if let Some(path) = std::env::var_os(&name) {
            let jdk = inspect_jdk(Path::new(&path), &[]).with_context(|| name.clone())?;
            anyhow::ensure!(jdk.major == major, "Unexpected version for {name}");
            (jdk.version, jdk.vendor, jdk.architecture)
        } else {
            (
                format!("{major}.0.1"),
                "Eclipse Adoptium".to_owned(),
                std::env::consts::ARCH.to_owned(),
            )
        };
        fs::create_dir_all(directory.join("bin"))?;
        fs::create_dir(directory.join("lib"))?;
        fs::write(
            directory.join("release"),
            format!(
                "JAVA_VERSION=\"{version}\"\nIMPLEMENTOR=\"{vendor}\"\nOS_ARCH=\"{architecture}\"\n"
            ),
        )?;
        // The scanner checks executable permissions and nonempty files. Never copy
        // an executable or link a real JDK into the temporary installation tree.
        for file in ["lib/modules", "bin/java", "bin/javac"] {
            let path = directory.join(file);
            fs::write(&path, [0])?;
            if file.starts_with("bin/") {
                fs::set_permissions(path, fs::Permissions::from_mode(0o500))?;
            }
        }
    }
    let settings = serde_json::json!({
        "jdk": {
            "hidden": hidden, "homes": [&jdk17], "default": jdk21,
            "projects": {
                (root.display().to_string()): {
                    "sdk": jdk21, "compiler": jdk25, "language_level": 21,
                    "maven_importer": jdk25, "maven_runner": jdk17,
                    "maven_toolchain": jdk21, "jdtls": jdk25, "spring": jdk21,
                    "modules": {"api": {"sdk": jdk17, "language_level": 17, "compiler": jdk21}},
                    "runs": {"Launch": jdk21}
                }
            }
        }
    });
    fs::create_dir_all(paths::config_dir())?;
    fs::write(
        paths::settings_file(),
        serde_json::to_vec_pretty(&settings)?,
    )?;
    fs::create_dir_all(output)?;
    ui::i18n::init(
        if structure && output.parent().is_some_and(|path| path.ends_with("en")) {
            ui::i18n::Locale::English
        } else {
            ui::i18n::Locale::SimplifiedChinese
        },
    );
    run_visual_tests(root, false)
}

#[cfg(target_os = "macos")]
fn run_jdk_preview(
    root: &Path,
    output: &Path,
    app_state: Arc<AppState>,
    cx: &mut VisualTestAppContext,
) -> Result<()> {
    use futures::{StreamExt as _, TryStreamExt as _};
    use project::java_runtime::{JdkRole, jdk_settings, resolve_jdk, scan_jdks};
    use std::sync::atomic::{AtomicUsize, Ordering};

    let settings = std::fs::read_to_string(paths::settings_file())?;
    cx.update_global::<settings::SettingsStore, _>(|store, cx| {
        store.set_user_settings(&settings, cx).result()
    })?;
    let initial = cx.read(jdk_settings);
    let inventory = scan_jdks(&initial, &[]);
    anyhow::ensure!(
        inventory.problems.is_empty()
            && inventory
                .installations
                .iter()
                .map(|jdk| jdk.major)
                .eq([25, 21, 17]),
        "Expected three isolated JDKs"
    );
    let checks = Arc::new(AtomicUsize::new(0));
    let downloads = Arc::new(AtomicUsize::new(0));
    let next_patch = inventory
        .installations
        .first()
        .and_then(|jdk| jdk.version.split('.').nth(2))
        .and_then(|patch| patch.parse::<u32>().ok())
        .unwrap_or_default()
        .saturating_add(1);
    let client = http_client::FakeHttpClient::create({
        let checks = checks.clone();
        let downloads = downloads.clone();
        move |request| {
            let checks = checks.clone();
            let downloads = downloads.clone();
            async move {
                let response = http_client::Response::builder();
                let architecture = if cfg!(target_arch = "x86_64") {
                    "x64"
                } else {
                    "aarch64"
                };
                let name =
                    format!("OpenJDK25U-jdk_{architecture}_mac_hotspot_25.0.{next_patch}_8.tar.gz");
                let archive = format!(
                    "/adoptium/temurin25-binaries/releases/download/jdk-25.0.{next_patch}%2B8/{name}"
                );
                let size = 2 * 1024 * 1024;
                match (request.uri().host(), request.uri().path()) {
                    (Some("api.adoptium.net"), "/v3/assets/latest/25/hotspot") => {
                        checks.fetch_add(1, Ordering::SeqCst);
                        let metadata = serde_json::json!([{
                            "vendor": "eclipse", "release_name": format!("jdk-25.0.{next_patch}+8"),
                            "version": {"major": 25, "openjdk_version": format!("25.0.{next_patch}+8")},
                            "binary": {
                                "architecture": architecture, "os": "mac", "image_type": "jdk",
                                "jvm_impl": "hotspot", "package": {
                                    "name": name, "link": format!("https://github.com{archive}"),
                                    "size": size, "checksum": "0".repeat(64)
                                }
                            }
                        }]);
                        Ok(response.body(metadata.to_string().into())?)
                    }
                    (Some("github.com"), path) if path == archive => {
                        // Only the second request completes, with a corrupt archive.
                        // The other transfers pause halfway to exercise partial-file cleanup.
                        if downloads.fetch_add(1, Ordering::SeqCst) == 1 {
                            return Ok(response.body(vec![0; size].into())?);
                        }
                        let partial =
                            futures::stream::iter([Ok::<_, std::io::Error>(vec![0u8; size / 2])])
                                .chain(futures::stream::pending())
                                .into_async_read();
                        Ok(response.body(http_client::AsyncBody::from_reader(partial))?)
                    }
                    _ => Ok(response.status(404).body(Default::default())?),
                }
            }
        }
    });
    cx.update(|cx| cx.set_http_client(client));
    let project = create_project_with_worktree(root, &app_state, cx)?;
    let handle = open_visual_window(
        cx,
        WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(Bounds {
                origin: point(px(0.), px(0.)),
                size: size(px(1280.), px(800.)),
            })),
            focus: false,
            show: false,
            ..Default::default()
        },
        move |window, cx| {
            let workspace = cx.new(|cx| Workspace::new(None, project, app_state, window, cx));
            cx.new(|cx| MultiWorkspace::new(workspace, window, cx))
        },
    )?;
    let capture = |name: &str, cx: &mut VisualTestAppContext| -> Result<()> {
        cx.run_until_parked();
        cx.update_window(handle.into(), |_, window, _| window.refresh())?;
        cx.run_until_parked();
        let mut screenshot = tempfile::NamedTempFile::new_in(output)?;
        cx.capture_screenshot(handle.into())?
            .write_to(&mut screenshot, image::ImageFormat::Png)?;
        screenshot.persist(output.join(format!("{name}.png")))?;
        println!("Captured {name}");
        Ok(())
    };
    handle.update(cx, |multi, window, cx| {
        window.focus(&multi.workspace().focus_handle(cx), cx);
    })?;
    cx.capture_screenshot(handle.into())?;
    let before = cx.read(|cx| cx.windows());
    let open_gear = |cx: &mut VisualTestAppContext| -> Result<()> {
        cx.simulate_click(
            handle.into(),
            point(px(1264.), px(17.)),
            gpui::Modifiers::none(),
        );
        for _ in 0..2 {
            cx.update_window(handle.into(), |_, window, cx| {
                window.simulate_next_frame(cx)
            })?;
            cx.run_until_parked();
        }
        Ok(())
    };
    open_gear(cx)?;
    capture("structure-menu", cx)?;
    cx.dispatch_action(handle.into(), menu::SelectFirst);
    cx.dispatch_action(handle.into(), menu::Confirm);
    cx.run_until_parked();
    let structure = cx
        .read(|cx| {
            cx.windows()
                .into_iter()
                .find(|window| !before.contains(window))
        })
        .context("Project Structure did not open a separate window")?;
    let capture_window =
        |window: gpui::AnyWindowHandle, name: &str, cx: &mut VisualTestAppContext| -> Result<()> {
            cx.update_window(window, |_, window, _| window.refresh())?;
            cx.run_until_parked();
            let mut screenshot = tempfile::NamedTempFile::new_in(output)?;
            cx.capture_screenshot(window)?
                .write_to(&mut screenshot, image::ImageFormat::Png)?;
            screenshot.persist(output.join(format!("{name}.png")))?;
            Ok(())
        };
    capture_window(structure, "structure-project", cx)?;
    let target = handle
        .update(cx, |multi, _, cx| {
            multi
                .workspace()
                .read(cx)
                .project()
                .read(cx)
                .find_project_path(root.join("api/src/main/java"), cx)
        })?
        .context("Missing Java project directory")?;
    cx.dispatch_action(
        handle.into(),
        workspace::OpenProjectStructure {
            target: Some(target),
            ..Default::default()
        },
    );
    cx.run_until_parked();
    capture_window(structure, "structure-module", cx)?;
    anyhow::ensure!(cx.read(|cx| cx.windows().len()) == before.len() + 1);
    anyhow::ensure!(cx.read(jdk_settings) == initial);
    cx.update_window(structure, |_, window, _| window.remove_window())?;
    cx.run_until_parked();
    let mut settings_handle = None;
    for (name, offset) in [
        ("project-settings", 1),
        ("user-settings", 2),
        ("project-settings-reopened", 1),
    ] {
        handle.update(cx, |multi, window, cx| {
            window.activate_window();
            window.focus(&multi.workspace().focus_handle(cx), cx)
        })?;
        cx.run_until_parked();
        open_gear(cx)?;
        cx.dispatch_action(handle.into(), menu::SelectFirst);
        for _ in 0..offset {
            cx.dispatch_action(handle.into(), menu::SelectNext);
        }
        cx.dispatch_action(handle.into(), menu::Confirm);
        cx.run_until_parked();
        let settings = cx
            .read(|cx| {
                cx.windows()
                    .into_iter()
                    .find_map(|window| window.downcast::<SettingsWindow>())
            })
            .context("Settings did not open from the gear menu")?;
        anyhow::ensure!(
            settings_handle.get_or_insert(settings).window_id() == settings.window_id()
        );
        capture_window(settings.into(), name, cx)?;
    }
    if let Some(settings) = settings_handle {
        settings.update(cx, |_, window, _| window.remove_window())?;
        cx.run_until_parked();
    }
    handle.update(cx, |multi, window, cx| {
        window.focus(&multi.workspace().focus_handle(cx), cx)
    })?;
    let action = cx.read(|cx| cx.build_action("jdk::OpenManager", None))?;
    cx.update_window(handle.into(), |_, window, cx| {
        window.dispatch_action(action, cx)
    })?;
    capture("01-installed", cx)?;
    let manager = cx
        .update_window(handle.into(), |_, window, cx| {
            window
                .context_stack()
                .iter()
                .any(|context| context.contains("JdkManager"))
                .then(|| window.focused(cx))
                .flatten()
        })?
        .context("jdk::OpenManager did not focus the manager")?;

    // Start each traversal at the modal, so keyboard navigation is independent
    // of display scale, translations and the previous popover's focus.
    let activate = |stop: usize, cx: &mut VisualTestAppContext| -> Result<()> {
        cx.update_window(handle.into(), |_, window, cx| {
            window.focus(&manager, cx);
            for _ in 0..stop {
                window.focus_next(cx);
            }
        })?;
        cx.simulate_keystrokes(handle.into(), "enter");
        cx.simulate_event(
            handle.into(),
            gpui::KeyUpEvent {
                keystroke: gpui::Keystroke::parse("enter")?,
            },
        );
        // PopoverMenu defers focus for two frames. Hidden windows have no display link.
        for _ in 0..2 {
            cx.update_window(handle.into(), |_, window, cx| {
                window.simulate_next_frame(cx)
            })?;
            cx.run_until_parked();
        }
        Ok(())
    };
    let scroll_to_end = |cx: &mut VisualTestAppContext| {
        cx.simulate_event(
            handle.into(),
            gpui::ScrollEvent {
                position: point(px(640.), px(420.)),
                delta: gpui::ScrollDelta::Pixels(point(px(0.), px(-1000.))),
                touch_phase: gpui::TouchPhase::Moved,
                ..Default::default()
            },
        );
    };
    let open_menu = |stop, cx: &mut VisualTestAppContext| -> Result<()> {
        activate(stop, cx)?;
        anyhow::ensure!(
            cx.update_window(handle.into(), |_, window, _| window
                .context_stack()
                .iter()
                .any(|context| context.contains("menu")))?,
            "Expected a dropdown menu at JDK tab stop {stop}"
        );
        Ok(())
    };
    let confirm_sdk = |expected: &str, cx: &mut VisualTestAppContext| -> Result<_> {
        cx.dispatch_action(handle.into(), menu::Confirm);
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            cx.run_until_parked();
            let configured = cx.read(jdk_settings);
            let sdk = resolve_jdk(&configured, root, None, JdkRole::Project, None);
            if sdk
                .home
                .as_ref()
                .is_some_and(|home| home.ends_with(expected))
            {
                return Ok(configured);
            }
            anyhow::ensure!(
                std::time::Instant::now() < deadline,
                "Project SDK selection {expected} was not saved"
            );
            // The settings writer uses real filesystem workers outside GPUI's clock.
            cx.advance_clock(Duration::from_millis(10));
            std::thread::sleep(Duration::from_millis(10));
        }
    };
    activate(2, cx)?;
    capture("02-project", cx)?;
    open_menu(4, cx)?;
    cx.dispatch_action(handle.into(), menu::Confirm);
    open_menu(5, cx)?;
    cx.dispatch_action(handle.into(), menu::SelectLast);
    capture("03-project-sdk", cx)?;
    let mut configured = confirm_sdk("jdk-17", cx)?;
    let missing = paths::home_dir().join("missing-jdk");
    configured.assign(
        root,
        None,
        JdkRole::MavenImporter.key(),
        None,
        Some(&missing),
    )?;
    let settings = serde_json::json!({"jdk": configured}).to_string();
    cx.update_global::<settings::SettingsStore, _>(|store, cx| {
        store.set_user_settings(&settings, cx).result()
    })?;
    capture("04-missing-and-conflict", cx)?;
    scroll_to_end(cx);
    open_menu(13, cx)?;
    capture("04a-gradle-jvm", cx)?;
    cx.dispatch_action(handle.into(), menu::Cancel);
    cx.run_until_parked();
    anyhow::ensure!(
        cx.read(jdk_settings) == configured,
        "Cancelling the Gradle JVM selection changed a JDK binding"
    );
    scroll_to_end(cx);
    open_menu(15, cx)?;
    cx.dispatch_action(handle.into(), menu::Confirm);
    scroll_to_end(cx);
    open_menu(20, cx)?;
    cx.dispatch_action(handle.into(), menu::Confirm);
    scroll_to_end(cx);
    capture("05-module-and-task", cx)?;
    // Remove the simulated external settings change and restore the original SDK
    // through the dropdown before checking that downloads preserve every role.
    let saved = std::fs::read_to_string(paths::settings_file())?;
    cx.update_global::<settings::SettingsStore, _>(|store, cx| {
        store.set_user_settings(&saved, cx).result()
    })?;
    activate(2, cx)?;
    open_menu(5, cx)?;
    cx.dispatch_action(handle.into(), menu::SelectPrevious);
    anyhow::ensure!(
        confirm_sdk("jdk-21", cx)? == initial,
        "Restoring the project SDK changed other roles"
    );
    let saved = std::fs::read_to_string(paths::settings_file())?;
    let check_preserved = |stage: &str, cx: &VisualTestAppContext| -> Result<()> {
        let mut managed = std::fs::read_dir(paths::data_dir().join("jdks"))?;
        let current = scan_jdks(&initial, &[]);
        anyhow::ensure!(
            cx.read(jdk_settings) == initial
                && std::fs::read_to_string(paths::settings_file())? == saved
                && current.problems.is_empty()
                && current.installations == inventory.installations
                && managed
                    .next()
                    .transpose()?
                    .is_some_and(|entry| entry.file_name() == "jdk-25")
                && managed.next().transpose()?.is_none(),
            "{stage} changed the original JDK settings, installations or staging directory"
        );
        Ok(())
    };
    activate(3, cx)?;
    capture("06-download", cx)?;
    anyhow::ensure!(
        checks.load(Ordering::SeqCst) == 0 && downloads.load(Ordering::SeqCst) == 0,
        "Unexpected background update check"
    );
    activate(5, cx)?;
    capture("07-confirm", cx)?;
    anyhow::ensure!(
        checks.load(Ordering::SeqCst) == 1 && downloads.load(Ordering::SeqCst) == 0,
        "Expected only the release metadata"
    );
    activate(6, cx)?;
    cx.advance_clock(Duration::from_millis(160));
    capture("08-downloading", cx)?;
    anyhow::ensure!(
        downloads.load(Ordering::SeqCst) == 1,
        "Expected the first JDK download"
    );
    activate(4, cx)?;
    capture("09-cancelled", cx)?;
    check_preserved("Cancellation", cx)?;
    activate(6, cx)?;
    capture("10-checksum-failed", cx)?;
    anyhow::ensure!(
        downloads.load(Ordering::SeqCst) == 2,
        "Expected a JDK download retry"
    );
    check_preserved("Checksum failure", cx)?;
    activate(6, cx)?;
    cx.advance_clock(Duration::from_millis(160));
    capture("11-retry", cx)?;
    anyhow::ensure!(
        checks.load(Ordering::SeqCst) == 1 && downloads.load(Ordering::SeqCst) == 3,
        "Retry did not request the same archive after checksum failure"
    );
    activate(4, cx)?;
    check_preserved("Retry cancellation", cx)?;
    cx.dispatch_action(handle.into(), menu::Cancel);
    anyhow::ensure!(
        !handle.update(cx, |multi, window, cx| {
            multi
                .workspace()
                .update(cx, |workspace, cx| workspace.has_active_modal(window, cx))
        })?,
        "JDK manager did not close"
    );
    cx.update_window(handle.into(), |_, window, _| window.remove_window())?;
    cx.run_until_parked();
    Ok(())
}

#[cfg(target_os = "macos")]
fn run_isolated_maven_visual(output: &Path) -> Result<()> {
    fn fixture_path(name: &str) -> Result<PathBuf> {
        let path =
            PathBuf::from(std::env::var_os(name).with_context(|| format!("Missing {name}"))?);
        anyhow::ensure!(
            path.is_absolute() && path.is_dir(),
            "Expected absolute directory for {name}"
        );
        Ok(path.canonicalize()?)
    }
    fn copy_fixture(source: &Path, destination: &Path) -> Result<()> {
        let metadata = source.symlink_metadata()?;
        if metadata.is_dir() {
            std::fs::create_dir_all(destination)?;
            for entry in std::fs::read_dir(source)? {
                let entry = entry?;
                if entry.file_name() != "target" {
                    copy_fixture(&entry.path(), &destination.join(entry.file_name()))?;
                }
            }
        } else {
            anyhow::ensure!(
                metadata.is_file(),
                "Unexpected Maven fixture link or device"
            );
            std::fs::copy(source, destination)?;
        }
        Ok(())
    }

    let fixture = fixture_path("LUMA_MAVEN_FIXTURE")?;
    let navigator_home = std::env::var_os("LUMA_MAVEN_NAVIGATOR_HOME")
        .map(|_| fixture_path("LUMA_MAVEN_NAVIGATOR_HOME"))
        .transpose()?;
    let importer = fixture_path("LUMA_MAVEN_IMPORTER")?;
    let runner = fixture_path("LUMA_MAVEN_RUNNER")?;
    let bundles = if std::env::var_os("LUMA_JAVA_DEBUG_VISUAL").is_some() {
        anyhow::ensure!(
            output.is_absolute(),
            "LUMA_JAVA_DEBUG_VISUAL must be an absolute directory"
        );
        Some((
            fixture_path("LUMA_JAVA_BUNDLES")?,
            std::env::var_os("LUMA_JAVA_TEST_RECORDING").context("Missing Java test recording")?,
        ))
    } else {
        None
    };
    anyhow::ensure!(
        !output.as_os_str().is_empty(),
        "Missing Maven output directory"
    );
    let output = std::path::absolute(output)?;
    let parent = output
        .ancestors()
        .find(|path| path.exists())
        .context("Missing output parent")?
        .canonicalize()?;
    anyhow::ensure!(
        !parent.starts_with(&fixture)
            && !bundles
                .as_ref()
                .is_some_and(|(path, _)| parent.starts_with(path))
            && !output
                .components()
                .any(|part| part == std::path::Component::ParentDir),
        "Maven screenshots must stay outside the fixture"
    );
    let isolated = tempfile::Builder::new()
        .prefix("luma-maven-")
        .tempdir_in("/private/tmp")?;
    let base = isolated.path();
    for entry in [
        "reactor",
        "repository",
        "settings.xml",
        "global.xml",
        "toolchains.xml",
        "home/.m2/wrapper",
    ] {
        copy_fixture(&fixture.join(entry), &base.join(entry))?;
    }
    let home = base.join("home");
    let tmp = base.join("tmp");
    std::fs::create_dir_all(&tmp)?;
    // Maven plugins inherit the process environment. Keep this scenario isolated from
    // shell startup files, Maven credentials and user-supplied JVM options.
    let keys = std::env::vars_os().map(|(key, _)| key).collect::<Vec<_>>();
    // SAFETY: This branch runs in main before initializing GPUI or its executors.
    unsafe {
        for key in keys {
            if !matches!(
                key.to_str(),
                Some(
                    "LANG"
                        | "LC_ALL"
                        | "ZED_STATELESS"
                        | "XPC_SERVICE_NAME"
                        | "XPC_FLAGS"
                        | "__CF_USER_TEXT_ENCODING"
                )
            ) {
                std::env::remove_var(key);
            }
        }
        std::env::set_var("HOME", &home);
        std::env::set_var("MAVEN_USER_HOME", home.join(".m2"));
        std::env::set_var("MAVEN_SKIP_RC", "true");
        std::env::set_var(
            "JAVA_TOOL_OPTIONS",
            format!(
                "-Duser.home={} -Djava.io.tmpdir={}",
                home.display(),
                tmp.display()
            ),
        );
        std::env::set_var("TMPDIR", &tmp);
        std::env::set_var("SHELL", "/bin/sh");
        std::env::set_var("PATH", "/usr/bin:/bin:/usr/sbin:/sbin");
        std::env::set_var("LUMA_MAVEN_VISUAL", &output);
        if let Some((_, recording)) = &bundles {
            std::env::set_var("LUMA_JAVA_TEST_RECORDING", recording);
            std::env::set_var("LUMA_JAVA_DEBUG_VISUAL", &output);
        }
        if let Some(maven) = navigator_home {
            std::env::set_var("MAVEN_HOME", &maven);
            std::env::set_var("JAVA_HOME", &importer);
            std::env::set_var("LUMA_MAVEN_NAVIGATOR_HOME", maven);
            ui::i18n::init(ui::i18n::Locale::SimplifiedChinese);
        }
        std::env::set_var("LUMA_MAVEN_IMPORTER", importer);
        std::env::set_var("LUMA_MAVEN_RUNNER", runner);
    }
    if let Some((bundles, _)) = bundles {
        anyhow::ensure!(
            paths::home_dir() == &home && paths::debug_adapters_dir().starts_with(&home),
            "Expected an isolated Java tools directory"
        );
        let directory = paths::debug_adapters_dir().join("java-jdt/debug-0.60.1-test-0.47.0");
        std::fs::create_dir_all(&directory)?;
        for entry in std::fs::read_dir(bundles)? {
            let entry = entry?;
            anyhow::ensure!(
                entry.file_type()?.is_file()
                    && entry.path().extension().is_some_and(|ext| ext == "jar"),
                "Expected regular JARs in LUMA_JAVA_BUNDLES"
            );
            std::fs::copy(entry.path(), directory.join(entry.file_name()))?;
        }
        anyhow::ensure!(
            project::debugger::java::tools::bundles(&[base.join("reactor")])?.len() == 31,
            "Incomplete Java tool installation"
        );
    }
    ui::i18n::init(ui::i18n::Locale::SimplifiedChinese);
    run_visual_tests(base.join("reactor"), false)
}

#[cfg(target_os = "macos")]
fn run_tool_window_preview(
    root: &Path,
    output: &Path,
    app_state: Arc<AppState>,
    cx: &mut VisualTestAppContext,
) -> Result<()> {
    use project::trusted_worktrees::{self, PathTrust, TrustedWorktrees};
    use terminal_view::terminal_panel::TerminalPanel;
    use theme::ActiveTheme as _;

    let dense = output.ends_with("dense");
    let scaled = output.ends_with("scaled");
    let compact = output.ends_with("compact") || dense || scaled;
    let (width, height) = if scaled {
        (932., 720.)
    } else if dense {
        (692., 530.)
    } else if compact {
        (760., 476.)
    } else {
        (1480., 866.)
    };
    let theme_name = if output.ends_with("dark") || scaled {
        "Luma Dark"
    } else {
        "Luma Light"
    };
    std::fs::create_dir_all(output)?;
    let mut settings = serde_json::json!({
        "theme": theme_name, "ui_language":"zh-CN",
        "maven": {"auto_import":false, "offline":true},
        "code_quality": {"automatic":false},
        "title_bar": {"show_sign_in":false}
    });
    let activity = output
        .parent()
        .is_some_and(|parent| parent.ends_with("activity"));
    let queries = [
        "库存不足时禁止发货并通知当前订单负责人",
        "跨仓调拨前检查每个批次的剩余可用库存",
        "取消订单后释放预留库存并重新计算配送时间",
    ];
    if dense || scaled {
        settings["unstable.ui_density"] =
            serde_json::json!(if dense { "compact" } else { "comfortable" });
        settings["ui_font_size"] = serde_json::json!(if dense { 14 } else { 18 });
        settings["project_panel"]["default_width"] =
            serde_json::json!(if dense { 130 } else { 174 });
        std::fs::write(root.join("warehouse.txt"), queries.join("\n"))?;
    }
    if activity {
        settings["code_quality"]["rules"] = serde_json::json!({"python:S139":{"enabled":true}});
        std::fs::write(root.join("clean.py"), "print('in stock')\n")?;
        std::fs::write(
            root.join("stock.py"),
            "print('in stock')  # inventory available\n",
        )?;
        std::fs::write(root.join("broken.py"), "def invalid(:\n")?;
    }
    cx.update_global::<settings::SettingsStore, _>(|store, cx| {
        store.set_user_settings(&settings.to_string(), cx).result()
    })?;
    cx.update(|cx| -> Result<()> {
        let registry = theme::ThemeRegistry::global(cx);
        theme_settings::load_user_theme(
            &registry,
            include_bytes!("../../../assets/themes/luma/luma.json"),
        )?;
        theme::GlobalTheme::update_theme(cx, registry.get(theme_name)?);
        tasks_ui::init(cx);
        diagnostics::init(cx);
        trusted_worktrees::init(Default::default(), cx);
        Ok(())
    })?;
    let project = create_project_with_worktree(root, &app_state, cx)?;
    let rust = output.ends_with("rust");
    let manifest = if rust { "Cargo.toml" } else { "pom.xml" };
    let (path, store) = spring::wait_for(cx, 10, manifest, |cx| {
        let project = project.read(cx);
        Ok(project
            .find_project_path(root.join(manifest), cx)
            .filter(|path| project.entry_for_path(path, cx).is_some())
            .map(|path| (path, project.worktree_store())))
    })?;
    let maven = cx.update(|cx| -> Result<_> {
        trusted_worktrees::track_worktree_trust(store.clone(), None, None, None, cx);
        let trust = TrustedWorktrees::try_get_global(cx).context("Missing test trust store")?;
        trust.update(cx, |trust, cx| {
            trust.trust(
                &store,
                [PathTrust::Worktree(path.worktree_id)]
                    .into_iter()
                    .collect(),
                cx,
            )
        });
        Ok(project.update(cx, |project, cx| project.maven(cx)))
    })?;
    let handle = open_visual_window(
        cx,
        WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(Bounds {
                origin: point(px(0.), px(0.)),
                size: size(px(width), px(height)),
            })),
            focus: false,
            show: false,
            ..Default::default()
        },
        move |window, cx| {
            let workspace = cx.new(|cx| Workspace::new(None, project, app_state, window, cx));
            cx.new(|cx| MultiWorkspace::new(workspace, window, cx))
        },
    )?;
    let (workspace, context) = handle.update(cx, |multi, window, cx| {
        (multi.workspace().clone(), window.to_async(cx))
    })?;
    cx.background_executor.allow_parking();
    let panel = cx
        .foreground_executor
        .block_test(ProjectPanel::load(workspace.downgrade(), context.clone()))?;
    let outline = cx
        .foreground_executor
        .block_test(outline_panel::OutlinePanel::load(
            workspace.downgrade(),
            context.clone(),
        ))?;
    let git = cx
        .foreground_executor
        .block_test(git_ui::git_panel::GitPanel::load(
            workspace.downgrade(),
            context,
        ))?;
    let task = cx.update_window(handle.into(), |_, window, cx| {
        workspace.update(cx, |workspace, cx| {
            let search = cx.new(|_| search::search_status_button::SearchButton::new());
            let file = cx.new(|_| workspace::active_file_name::ActiveFileName::new(workspace));
            let diagnostics =
                cx.new(|cx| diagnostics::items::DiagnosticIndicator::new(workspace, cx));
            let lsp = cx.new(|cx| {
                language_tools::lsp_button::LspButton::new(
                    workspace,
                    Default::default(),
                    window,
                    cx,
                )
            });
            let cursor = cx.new(|_| go_to_line::cursor_position::CursorPosition::new(workspace));
            let language = cx.new(|_| language_selector::ActiveBufferLanguage::new(workspace));
            workspace.status_bar().update(cx, |bar, cx| {
                bar.add_navigation_item(search, window, cx);
                bar.add_left_item(file, window, cx);
                bar.add_right_item(language, window, cx);
                bar.add_right_item(cursor, window, cx);
                bar.add_right_item(diagnostics, window, cx);
                bar.add_right_item(lsp, window, cx);
            });
            workspace.add_panel(panel, window, cx);
            workspace.add_panel(outline, window, cx);
            workspace.add_panel(git, window, cx);
            let terminal = cx.new(|cx| TerminalPanel::new(workspace, window, cx));
            workspace.add_panel(terminal, window, cx);
            database_ui::add_to_workspace(workspace, window, cx);
            git_ui::add_git_log_panel(workspace, window, cx);
            workspace.open_panel::<ProjectPanel>(window, cx);
            workspace.open_path(path, None, true, window, cx)
        })
    })?;
    cx.foreground_executor.block_test(task)?;
    cx.background_executor.forbid_parking();
    spring::wait_for(cx, 10, "Maven discovery", |cx| {
        Ok(maven.read(cx).roots().next().map(|_| ()))
    })?;
    let capture = |name: &str, cx: &mut VisualTestAppContext| -> Result<()> {
        cx.run_until_parked();
        cx.update_window(handle.into(), |_, window, _| window.refresh())?;
        cx.run_until_parked();
        anyhow::ensure!(
            cx.read(|cx| cx.theme().name.as_ref() == theme_name),
            "Unexpected theme"
        );
        let mut file = tempfile::NamedTempFile::new_in(output)?;
        cx.capture_screenshot(handle.into())?
            .write_to(&mut file, image::ImageFormat::Png)?;
        file.persist(output.join(format!("{name}.png")))?;
        Ok(())
    };
    capture("01-project", cx)?;
    let open_header_menu = |position, cx: &mut VisualTestAppContext| -> Result<()> {
        cx.simulate_click(handle.into(), position, Modifiers::none());
        for _ in 0..2 {
            cx.update_window(handle.into(), |_, window, cx| {
                window.simulate_next_frame(cx)
            })?;
            cx.run_until_parked();
        }
        Ok(())
    };
    if dense || scaled {
        let trigger = if scaled {
            point(px(160.), px(57.))
        } else {
            point(px(124.), px(49.))
        };
        open_header_menu(trigger, cx)?;
        capture("01a-project-actions", cx)?;
        cx.dispatch_action(handle.into(), menu::Cancel);
        cx.run_until_parked();
        cx.update(|cx| -> Result<()> {
            let bindings = settings::KeymapFile::load_asset_allow_partial_failure(
                "keymaps/default-macos.json",
                cx,
            )?;
            cx.bind_keys(bindings);
            Ok(())
        })?;
        let advance = |cx: &mut VisualTestAppContext| -> Result<()> {
            for _ in 0..3 {
                cx.update_window(handle.into(), |_, window, cx| {
                    window.simulate_next_frame(cx)
                })?;
                cx.run_until_parked();
            }
            Ok(())
        };
        let path = spring::wait_for(cx, 10, "search file", |cx| {
            let project = workspace.read(cx).project().read(cx);
            Ok(project
                .find_project_path(root.join("warehouse.txt"), cx)
                .filter(|path| project.entry_for_path(path, cx).is_some()))
        })?;
        let task = cx.update(|cx| {
            workspace
                .read(cx)
                .project()
                .clone()
                .update(cx, |project, cx| project.open_buffer(path, cx))
        });
        cx.background_executor.allow_parking();
        let buffer = cx.foreground_executor.block_test(task)?;
        cx.background_executor.forbid_parking();
        for query in queries {
            handle.update(cx, |_, window, cx| {
                workspace.update(cx, |workspace, cx| {
                    let start = buffer
                        .read(cx)
                        .text()
                        .find(query)
                        .context("missing search match")?;
                    let anchors = buffer
                        .read(cx)
                        .anchor_range_inside(start..start + query.len());
                    search::find_panel::show_results(
                        workspace,
                        zed_actions::search::OpenFindInFiles {
                            query: query.to_owned(),
                            ..Default::default()
                        },
                        vec![(buffer.clone(), vec![anchors])],
                        window,
                        cx,
                    );
                    anyhow::Ok(())
                })
            })??;
            advance(cx)?;
        }
        capture("02-results", cx)?;
        cx.simulate_keystrokes(handle.into(), "tab");
        capture("03-tab-focus", cx)?;
        cx.simulate_keystrokes(handle.into(), "tab enter");
        let keystroke =
            cx.read(|cx| gpui::Keystroke::parse_with_os("enter", cx.platform_info().os))?;
        cx.simulate_event(handle.into(), gpui::KeyUpEvent { keystroke });
        advance(cx)?;
        capture("04-results-menu", cx)?;
        cx.dispatch_action(handle.into(), menu::SelectFirst);
        cx.dispatch_action(handle.into(), menu::Confirm);
        advance(cx)?;
        capture("05-first-result", cx)?;
        cx.dispatch_action(handle.into(), menu::Confirm);
        spring::wait_for(cx, 10, "first search result in the editor", |cx| {
            let Some(editor) = workspace.read(cx).active_item_as::<editor::Editor>(cx) else {
                return Ok(None);
            };
            let editor = editor.read(cx);
            let selection = editor.selections.newest_anchor();
            let snapshot = editor.buffer().read(cx).snapshot(cx);
            let text: String = snapshot
                .text_for_range(selection.start..selection.end)
                .collect();
            Ok((editor.active_buffer(cx).as_ref() == Some(&buffer)
                && Some(text.as_str()) == queries.first().copied())
            .then_some(()))
        })?;
        capture("06-opened", cx)?;
        let action = cx.read(|cx| cx.build_action("code_quality::ToggleFocus", None))?;
        cx.update_window(handle.into(), |_, window, cx| {
            window.dispatch_action(action, cx)
        })?;
        capture("07-inspection", cx)?;
        cx.update_window(handle.into(), |_, window, _| window.remove_window())?;
        cx.run_until_parked();
        return Ok(());
    }
    if !rust {
        use project_panel::project_panel_settings::ProjectPanelSettings;

        // The menu writes through the normal settings store. Seed its isolated file
        // with the same theme and offline settings used for the initial window.
        let settings_file = paths::settings_file();
        let home = root.parent().context("Missing fixture root")?.join("home");
        anyhow::ensure!(
            settings_file.starts_with(home),
            "Expected isolated settings"
        );
        std::fs::create_dir_all(paths::config_dir())?;
        serde_json::to_writer(std::fs::File::create_new(settings_file)?, &settings)?;
        for (compact_dirs, menu_shot, tree_shot) in [
            (false, "01a-compact-menu", "01b-directory-levels"),
            (true, "01c-levels-menu", "01d-compact-directories"),
        ] {
            open_header_menu(point(px(268.), px(52.)), cx)?;
            capture(menu_shot, cx)?;
            let row = if compact_dirs { 115. } else { 83. };
            cx.simulate_click(handle.into(), point(px(172.), px(row)), Modifiers::none());
            spring::wait_for(cx, 5, "directory layout change", |cx| {
                Ok(
                    (ProjectPanelSettings::get_global(cx).auto_fold_dirs == compact_dirs)
                        .then_some(()),
                )
            })?;
            let saved: serde_json::Value = serde_json::from_slice(&std::fs::read(settings_file)?)?;
            anyhow::ensure!(
                saved["project_panel"]["auto_fold_dirs"] == compact_dirs
                    && saved["theme"] == theme_name,
                "Directory layout was not saved alongside the existing settings"
            );
            capture(tree_shot, cx)?;
        }
    }
    handle.update(cx, |multi, window, cx| {
        window.focus(&multi.workspace().focus_handle(cx), cx);
    })?;
    open_header_menu(point(px(width - 16.), px(17.)), cx)?;
    capture("01-gear", cx)?;
    if rust {
        cx.dispatch_action(handle.into(), menu::SelectFirst);
        cx.dispatch_action(handle.into(), menu::Confirm);
        cx.run_until_parked();
        let settings = cx
            .read(|cx| {
                cx.windows()
                    .into_iter()
                    .find_map(|window| window.downcast::<SettingsWindow>())
            })
            .context("Expected the first gear action to open project settings")?;
        settings.update(cx, |_, window, _| window.remove_window())?;
        cx.update_window(handle.into(), |_, window, _| window.remove_window())?;
        cx.run_until_parked();
        return Ok(());
    }
    cx.dispatch_action(handle.into(), menu::Cancel);
    cx.run_until_parked();
    let button = point(px(width - 17.), px(53.));
    cx.simulate_mouse_move(handle.into(), button, None, Modifiers::none());
    capture("01-hover", cx)?;
    cx.simulate_mouse_move(
        handle.into(),
        point(px(0.), px(0.)),
        None,
        Modifiers::none(),
    );
    let dispatch = |name, cx: &mut VisualTestAppContext| -> Result<()> {
        let action = cx.read(|cx| cx.build_action(name, None))?;
        cx.update_window(handle.into(), |_, window, cx| {
            window.dispatch_action(action, cx)
        })?;
        cx.run_until_parked();
        Ok(())
    };
    dispatch("Maven::ToggleFocus", cx)?;
    capture("02-maven", cx)?;
    cx.read(|cx| -> Result<()> {
        let workspace = workspace.read(cx);
        anyhow::ensure!(
            workspace
                .right_dock()
                .read(cx)
                .visible_panel()
                .is_some_and(|panel| panel.persistent_name() == "MavenPanel"),
            "Missing Maven"
        );
        anyhow::ensure!(
            workspace.left_dock().read(cx).visible_panel().is_some() != compact,
            "Unexpected project visibility"
        );
        Ok(())
    })?;
    dispatch("code_quality::ToggleFocus", cx)?;
    capture("03-output", cx)?;
    anyhow::ensure!(
        cx.read(|cx| workspace
            .read(cx)
            .bottom_dock()
            .read(cx)
            .visible_panel()
            .is_some()
            && workspace
                .read(cx)
                .right_dock()
                .read(cx)
                .visible_panel()
                .is_some()
            && maven.read(cx).running().is_none()),
        "Unexpected dock or Maven execution"
    );
    if activity {
        use workspace::dock::{PanelActivity, PanelCount, PanelStatus};

        let quality = cx
            .read(|cx| {
                workspace
                    .read(cx)
                    .bottom_dock()
                    .read(cx)
                    .visible_panel()
                    .cloned()
            })
            .context("Expected a Code Quality tool window")?;
        anyhow::ensure!(quality.persistent_name() == "CodeQualityPanel");
        let open = |file: &str, cx: &mut VisualTestAppContext| -> Result<()> {
            let path = spring::wait_for(cx, 10, file, |cx| {
                let project = workspace.read(cx).project().read(cx);
                Ok(project
                    .find_project_path(root.join(file), cx)
                    .filter(|path| project.entry_for_path(path, cx).is_some()))
            })?;
            let task = cx.update_window(handle.into(), |_, window, cx| {
                workspace.update(cx, |workspace, cx| {
                    workspace.open_path(path, None, true, window, cx)
                })
            })?;
            cx.background_executor.allow_parking();
            let opened = cx.foreground_executor.block_test(task);
            cx.background_executor.forbid_parking();
            opened?;
            cx.run_until_parked();
            Ok(())
        };
        let expect = |activity, count, cx: &VisualTestAppContext| -> Result<()> {
            let status = cx.read(|cx| quality.button_status(cx));
            anyhow::ensure!(
                status
                    == PanelStatus {
                        activity,
                        count,
                        unread: false
                    },
                "Expected {activity:?} and {count:?}, found {status:?}"
            );
            anyhow::ensure!(
                cx.read(|cx| !workspace.read(cx).bottom_dock().read(cx).is_open()),
                "Analysis must not open the dock"
            );
            Ok(())
        };
        let settle = |cx: &VisualTestAppContext| {
            spring::wait_for(cx, 45, "the local analyzer", |cx| {
                let status = quality.button_status(cx);
                Ok((status.activity != PanelActivity::Running).then_some(()))
            })
        };
        let tool = point(px(17.), px(height - 46.));
        cx.simulate_click(handle.into(), tool, Modifiers::none());
        open("clean.py", cx)?;
        expect(PanelActivity::Idle, None, cx)?;
        capture("03a-idle", cx)?;
        dispatch("code_quality::AnalyzeCurrentFile", cx)?;
        expect(PanelActivity::Running, None, cx)?;
        capture("03b-running", cx)?;
        dispatch("code_quality::CancelAnalysis", cx)?;
        expect(PanelActivity::Stopped, None, cx)?;
        capture("03c-stopped", cx)?;
        dispatch("code_quality::AnalyzeCurrentFile", cx)?;
        settle(cx)?;
        expect(PanelActivity::Completed, None, cx)?;
        capture("03c-completed", cx)?;
        open("stock.py", cx)?;
        dispatch("code_quality::AnalyzeCurrentFile", cx)?;
        settle(cx)?;
        let issues = Some(PanelCount::Issues(1));
        expect(PanelActivity::Completed, issues, cx)?;
        capture("03d-issues", cx)?;
        let badge = point(px(26.), px(height - 55.));
        cx.simulate_mouse_move(handle.into(), badge, None, Modifiers::none());
        cx.advance_clock(std::time::Duration::from_millis(700));
        capture("03e-tooltip", cx)?;
        cx.simulate_click(handle.into(), badge, Modifiers::none());
        cx.run_until_parked();
        anyhow::ensure!(
            cx.read(|cx| workspace
                .read(cx)
                .bottom_dock()
                .read(cx)
                .visible_panel()
                .is_some_and(|panel| panel.panel_id() == quality.panel_id())),
            "Badge swallowed the panel action"
        );
        capture("03f-issue-list", cx)?;
        cx.simulate_click(handle.into(), tool, Modifiers::none());
        open("broken.py", cx)?;
        dispatch("code_quality::AnalyzeCurrentFile", cx)?;
        settle(cx)?;
        expect(PanelActivity::Failed, issues, cx)?;
        capture("03g-error", cx)?;
        cx.simulate_click(handle.into(), tool, Modifiers::none());
        capture("03h-error-list", cx)?;
    }
    cx.simulate_mouse_down(
        handle.into(),
        button,
        gpui::MouseButton::Right,
        Modifiers::none(),
    );
    cx.simulate_mouse_up(
        handle.into(),
        button,
        gpui::MouseButton::Right,
        Modifiers::none(),
    );
    capture("04-menu", cx)?;
    cx.simulate_click(handle.into(), point(px(310.), px(140.)), Modifiers::none());
    cx.run_until_parked();
    let root_button = point(px(68.), px(height - 15.));
    cx.simulate_click(handle.into(), root_button, Modifiers::none());
    capture("05-directory", cx)?;
    cx.simulate_click(handle.into(), point(px(310.), px(140.)), Modifiers::none());
    cx.run_until_parked();
    let nested = root.join("inventory-service/src/main/resources/config/warehouse/stock/reservations/application-inventory.properties");
    let path = cx
        .read(|cx| {
            workspace
                .read(cx)
                .project()
                .read(cx)
                .find_project_path(&nested, cx)
        })
        .context("Missing test configuration")?;
    let tree = path.worktree_id;
    let task = cx.update_window(handle.into(), |_, window, cx| {
        workspace.update(cx, |workspace, cx| {
            workspace.open_path(path, None, true, window, cx)
        })
    })?;
    cx.background_executor.allow_parking();
    let opened = cx.foreground_executor.block_test(task);
    cx.background_executor.forbid_parking();
    opened?;
    capture("06-path", cx)?;
    cx.update(|cx| -> Result<()> {
        let trust = TrustedWorktrees::try_get_global(cx).context("Missing test trust store")?;
        trust.update(cx, |trust, cx| {
            trust.restrict(
                store.downgrade(),
                [PathTrust::Worktree(tree)].into_iter().collect(),
                cx,
            )
        });
        Ok(())
    })?;
    capture("07-restricted", cx)?;
    cx.update_window(handle.into(), |_, window, _| window.remove_window())?;
    cx.run_until_parked();
    Ok(())
}

#[cfg(target_os = "macos")]
fn run_maven_preview(
    root: &Path,
    output: &Path,
    app_state: Arc<AppState>,
    cx: &mut VisualTestAppContext,
) -> Result<()> {
    use project::{
        maven::MavenStatus,
        trusted_worktrees::{self, PathTrust, TrustedWorktrees},
    };
    use workspace::dock::PanelSizeState;
    let base = root.parent().context("Missing Maven fixture directory")?;
    let mut settings = serde_json::json!({
        "maven": {
            "auto_import": false, "offline": true, "use_wrapper": true,
            "settings": base.join("settings.xml"),
            "global_settings": base.join("global.xml"),
            "toolchains": base.join("toolchains.xml"),
            "global_toolchains": base.join("toolchains.xml"),
            "local_repository": base.join("repository"),
            "importer_java_home": std::env::var("LUMA_MAVEN_IMPORTER")?,
            "runner_java_home": std::env::var("LUMA_MAVEN_RUNNER")?,
        }
    });
    let navigator = std::env::var_os("LUMA_MAVEN_NAVIGATOR_HOME").is_some();
    if navigator {
        settings["maven"]["home"] = std::env::var("LUMA_MAVEN_NAVIGATOR_HOME")?.into();
        settings["maven"]["use_wrapper"] = false.into();
        settings["maven"]["auto_reload_external"] = true.into();
        settings["ui_language"] = "zh-CN".into();
        settings["theme"] = if output.ends_with("light") {
            "Luma Light"
        } else {
            "Luma Dark"
        }
        .into();
        cx.update(|cx| -> Result<()> {
            let registry = theme::ThemeRegistry::global(cx);
            theme_settings::load_user_theme(
                &registry,
                include_bytes!("../../../assets/themes/luma/luma.json"),
            )?;
            Ok(())
        })?;
    } else {
        // The original scenario exercises the wide bottom dock at fixed coordinates.
        settings["tool_windows"] = serde_json::json!({"sidebars":false});
    }
    let java_debug = std::env::var_os("LUMA_JAVA_DEBUG_VISUAL").is_some();
    if java_debug {
        settings["code_quality"] = serde_json::json!({"automatic": false});
    }
    std::fs::create_dir_all(output)?;
    cx.update_global::<settings::SettingsStore, _>(|store, cx| {
        store.set_user_settings(&settings.to_string(), cx).result()
    })?;
    cx.update(tasks_ui::init);
    let _servers = if java_debug {
        cx.update(debugger_ui::init);
        cx.update(dap_adapters::init);
        Some(java_debug::register(root, &app_state)?)
    } else {
        None
    };
    let project = create_project_with_worktree(root, &app_state, cx)?;
    let service = cx.update(|cx| -> Result<_> {
        trusted_worktrees::init(Default::default(), cx);
        let store = project.read(cx).worktree_store();
        trusted_worktrees::track_worktree_trust(store.clone(), None, None, None, cx);
        let id = project
            .read(cx)
            .visible_worktrees(cx)
            .next()
            .context("Missing local Maven worktree")?
            .read(cx)
            .id();
        let trusted = TrustedWorktrees::try_get_global(cx).context("Missing trust store")?;
        trusted.update(cx, |trusted, cx| {
            trusted.trust(&store, [PathTrust::Worktree(id)].into_iter().collect(), cx)
        });
        Ok(project.update(cx, |project, cx| project.maven(cx)))
    })?;
    let handle = open_visual_window(
        cx,
        WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(Bounds {
                origin: point(px(0.), px(0.)),
                size: size(px(1280.), px(700.)),
            })),
            focus: false,
            show: false,
            ..Default::default()
        },
        move |window, cx| {
            let workspace = cx.new(|cx| Workspace::new(None, project, app_state, window, cx));
            cx.new(|cx| MultiWorkspace::new(workspace, window, cx))
        },
    )?;
    let workspace = handle.update(cx, |multi, _, _| multi.workspace().clone())?;
    let capture = |name: &str, cx: &mut VisualTestAppContext| -> Result<()> {
        cx.run_until_parked();
        cx.update_window(handle.into(), |_, window, _| window.refresh())?;
        cx.run_until_parked();
        let path = output.join(format!("{name}.png"));
        anyhow::ensure!(!path.is_symlink(), "Unexpected screenshot link");
        cx.capture_screenshot(handle.into())?.save(path)?;
        println!("Captured {name}");
        Ok(())
    };
    let wait = |cx: &mut VisualTestAppContext, expected: fn(&MavenStatus) -> bool| -> Result<()> {
        let deadline = std::time::Instant::now() + Duration::from_secs(90);
        loop {
            cx.run_until_parked();
            let status = cx.read(|cx| {
                service
                    .read(cx)
                    .get(root)
                    .map(|project| project.status.clone())
            });
            if let Some(status) = status {
                if expected(&status) {
                    return Ok(());
                }
                if !matches!(status, MavenStatus::Syncing | MavenStatus::Running(_)) {
                    capture("unexpected-status", cx)?;
                    anyhow::bail!("Maven did not reach the expected state");
                }
            }
            if std::time::Instant::now() >= deadline {
                cx.update(|cx| service.update(cx, |service, cx| service.cancel(cx)));
                anyhow::bail!("Maven fixture timed out");
            }
            // Advance GPUI's discovery timer without racing the real child process timeout.
            cx.advance_clock(Duration::from_millis(10));
            std::thread::sleep(Duration::from_millis(10));
        }
    };
    wait(cx, |status| matches!(status, MavenStatus::Discovered))?;
    if java_debug {
        cx.update(|cx| service.update(cx, |service, cx| service.sync(root, cx)));
        wait(cx, |status| matches!(status, MavenStatus::Ready))?;
        let result = java_debug::run(root, handle, &workspace, capture, cx);
        if result.is_err() {
            capture("unexpected-java-state", cx)?;
        }
        cx.update_window(handle.into(), |_, window, _| window.remove_window())?;
        cx.run_until_parked();
        return result;
    }
    if navigator {
        let focus = |cx: &mut VisualTestAppContext| -> Result<()> {
            cx.update_window(handle.into(), |_, window, cx| {
                window.focus(&workspace.focus_handle(cx), cx)
            })?;
            cx.capture_screenshot(handle.into())?;
            Ok(())
        };
        focus(cx)?;
        let toggle = cx.read(|cx| cx.build_action("Maven::ToggleFocus", None))?;
        cx.update_window(handle.into(), |_, window, cx| {
            window.dispatch_action(toggle, cx)
        })?;
        capture("01-discovered", cx)?;
        let panel = cx
            .read(|cx| {
                workspace
                    .read(cx)
                    .right_dock()
                    .read(cx)
                    .visible_panel()
                    .cloned()
            })
            .filter(|panel| panel.persistent_name() == "MavenPanel")
            .context("Right Maven dock missing")?;
        let keys = |input: &str, cx: &mut VisualTestAppContext| -> Result<()> {
            cx.update_window(handle.into(), |_, window, cx| {
                window.focus(&panel.panel_focus_handle(cx), cx)
            })?;
            cx.run_until_parked();
            cx.simulate_keystrokes(handle.into(), input);
            cx.run_until_parked();
            Ok(())
        };
        let right_click = |x, y, cx: &mut VisualTestAppContext| {
            let position = point(px(x), px(y));
            cx.simulate_mouse_down(
                handle.into(),
                position,
                gpui::MouseButton::Right,
                Modifiers::none(),
            );
            cx.simulate_mouse_up(
                handle.into(),
                position,
                gpui::MouseButton::Right,
                Modifiers::none(),
            );
            cx.run_until_parked();
        };
        let hover = |x, y, cx: &mut VisualTestAppContext| {
            cx.simulate_mouse_move(handle.into(), point(px(x), px(y)), None, Modifiers::none());
            cx.run_until_parked();
            cx.advance_clock(Duration::from_millis(400));
        };
        cx.update(|cx| service.update(cx, |store, cx| store.sync(root, cx)));
        wait(cx, |status| matches!(status, MavenStatus::Ready))?;
        anyhow::ensure!(
            cx.read(|cx| service.read(cx).roots().count() == 1
                && service
                    .read(cx)
                    .get(root)
                    .and_then(|project| project.model.as_ref())
                    .is_some_and(|model| model.modules.len() == 4
                        && model
                            .root_index(root)
                            .and_then(|i| model.modules.get(i))
                            .is_some_and(|module| module.artifact_id == "inventory"))),
            "Expected the isolated inventory reactor with api, services and services/web"
        );
        capture("02-reactor", cx)?;
        anyhow::ensure!(
            cx.read(|cx| workspace
                .read(cx)
                .bottom_dock()
                .read(cx)
                .visible_panel()
                .is_some_and(|panel| panel.persistent_name() == "MavenBuildPanel")),
            "Missing Maven build output"
        );
        let pom = cx
            .read(|cx| {
                workspace
                    .read(cx)
                    .project()
                    .read(cx)
                    .find_project_path(root.join("pom.xml"), cx)
            })
            .context("Missing root POM")?;
        let task = cx.update_window(handle.into(), |_, window, cx| {
            workspace.update(cx, |workspace, cx| {
                workspace.open_path(pom, None, true, window, cx)
            })
        })?;
        cx.background_executor.allow_parking();
        let item = cx.foreground_executor.block_test(task);
        cx.background_executor.forbid_parking();
        let editor = item?
            .downcast::<editor::Editor>()
            .context("Expected a POM editor")?;
        let buffer = cx
            .read(|cx| editor.read(cx).buffer().read(cx).as_singleton())
            .context("Missing POM buffer")?;
        cx.update(|cx| {
            buffer.update(cx, |buffer, cx| {
                buffer.edit([(0..0, "<!-- local edit -->\n")], None, cx)
            })
        });
        capture("02a-reload", cx)?;
        let revision = cx
            .read(|cx| service.read(cx).get(root).map(|root| root.revision))
            .context("Missing Maven revision")?;
        cx.simulate_click(handle.into(), point(px(908.), px(95.)), Modifiers::none());
        spring::wait_for(cx, 10, "POM save and reload", |cx| {
            Ok((!buffer.read(cx).is_dirty()
                && service.read(cx).get(root).is_some_and(|root| {
                    root.revision > revision || root.status == MavenStatus::Syncing
                }))
            .then_some(()))
        })?;
        wait(cx, |status| matches!(status, MavenStatus::Ready))?;
        cx.advance_clock(Duration::from_millis(500));
        cx.run_until_parked();
        anyhow::ensure!(
            cx.read(|cx| service
                .read(cx)
                .get(root)
                .is_some_and(|root| root.revision == revision + 1
                    && root.status == MavenStatus::Ready
                    && !root.stale)),
            "Save and reload did not produce exactly one fresh Maven model"
        );
        let pom = root.join("pom.xml");
        let saved = std::fs::read_to_string(&pom)?;
        let original = saved
            .strip_prefix("<!-- local edit -->\n")
            .context("POM change was not saved")?;
        std::fs::write(&pom, original)?;
        spring::wait_for(cx, 10, "external POM change", |cx| {
            Ok(service
                .read(cx)
                .get(root)
                .filter(|root| root.revision > revision + 1 || root.status == MavenStatus::Syncing)
                .map(|_| ()))
        })?;
        wait(cx, |status| matches!(status, MavenStatus::Ready))?;
        capture("02a-external-sync", cx)?;
        right_click(172., 105., cx);
        capture("02a-editor-menu", cx)?;
        hover(244., 286., cx);
        capture("02a-editor-maven", cx)?;
        cx.simulate_click(handle.into(), point(px(445.), px(290.)), Modifiers::none());
        cx.run_until_parked();
        anyhow::ensure!(
            cx.read(|cx| service.read(cx).running() == Some(root)),
            "Editor Maven submenu did not sync the root POM"
        );
        wait(cx, |status| matches!(status, MavenStatus::Ready))?;
        right_click(1056., 140., cx);
        capture("02b-project-menu", cx)?;
        cx.simulate_click(handle.into(), point(px(112.), px(88.)), Modifiers::none());
        cx.run_until_parked();
        keys("home right", cx)?;
        capture("03-profiles", cx)?;
        keys("down space", cx)?;
        wait(cx, |status| matches!(status, MavenStatus::Ready))?;
        anyhow::ensure!(
            cx.read(|cx| service
                .read(cx)
                .get(root)
                .is_some_and(|project| project.profiles.get("integration") == Some(&true))),
            "Profile switch failed"
        );
        capture("04-profile-active", cx)?;
        keys("home left down down right", cx)?;
        capture("05-lifecycle", cx)?;
        let validate = point(px(1056.), px(212.));
        right_click(1056., 212., cx);
        capture("05a-actions", cx)?;
        cx.simulate_click(handle.into(), point(px(112.), px(88.)), Modifiers::none());
        cx.run_until_parked();
        keys("left down right right right", cx)?;
        capture("06-plugins", cx)?;
        keys("down enter", cx)?;
        wait(cx, |status| matches!(status, MavenStatus::Ready))?;
        anyhow::ensure!(
            cx.read(|cx| service
                .read(cx)
                .get(root)
                .and_then(|project| project.model.as_ref())
                .is_some_and(|model| model
                    .modules
                    .iter()
                    .flat_map(|module| &module.plugins)
                    .any(|plugin| plugin.goals.iter().any(|goal| goal == "effective-pom")))),
            "Maven did not load plugin goals"
        );
        capture("06a-goals", cx)?;
        keys("home down down down left down down right", cx)?;
        capture("07-repositories", cx)?;
        keys("left end right end right", cx)?;
        capture("08-modules", cx)?;
        keys("end up right right right", cx)?;
        capture("09-dependencies", cx)?;
        keys("down enter", cx)?;
        capture("09a-analyzer", cx)?;
        keys(
            "escape left left left left up up right right down space",
            cx,
        )?;
        capture("10-selected", cx)?;
        anyhow::ensure!(
            cx.read(|cx| service.read(cx).running().is_none()),
            "Selection executed Maven"
        );
        keys("enter", cx)?;
        wait(cx, |status| matches!(status, MavenStatus::Succeeded))?;
        capture("11-console", cx)?;
        let before_drag = cx.capture_screenshot(handle.into())?;
        let left = gpui::MouseButton::Left;
        let divider = |x| point(px(x), px(520.));
        cx.simulate_mouse_down(handle.into(), divider(288.), left, Modifiers::none());
        for x in [302., 350., 410.] {
            cx.simulate_mouse_move(handle.into(), divider(x), Some(left), Modifiers::none());
            cx.run_until_parked();
        }
        cx.simulate_mouse_up(handle.into(), divider(410.), left, Modifiers::none());
        capture("11a-resized", cx)?;
        let after_drag = cx.capture_screenshot(handle.into())?;
        let scale = before_drag.width() / 1280;
        anyhow::ensure!(
            before_drag.get_pixel(360 * scale, 640 * scale)
                != after_drag.get_pixel(360 * scale, 640 * scale),
            "Maven build divider did not resize the tree"
        );
        let double_click = |position, cx: &mut VisualTestAppContext| {
            cx.simulate_event(
                handle.into(),
                gpui::MouseDownEvent {
                    button: left,
                    position,
                    click_count: 2,
                    ..Default::default()
                },
            );
            cx.simulate_event(
                handle.into(),
                gpui::MouseUpEvent {
                    button: left,
                    position,
                    click_count: 2,
                    ..Default::default()
                },
            );
            cx.run_until_parked();
        };
        double_click(divider(410.), cx);
        capture("11b-reset", cx)?;
        let after_reset = cx.capture_screenshot(handle.into())?;
        anyhow::ensure!(
            before_drag.get_pixel(360 * scale, 640 * scale)
                == after_reset.get_pixel(360 * scale, 640 * scale),
            "Double-click did not restore the Maven build divider"
        );
        anyhow::ensure!(
            cx.read(
                |cx| service.read(cx).get(root).is_some_and(|project| project
                    .console
                    .iter()
                    .any(|line| line.contains("Building inventory-web"))
                    && !project
                        .console
                        .iter()
                        .any(|line| line.contains("Building inventory-api")))
            ),
            "Expected a module-scoped validate run"
        );
        keys("escape home down down right", cx)?;
        capture("12-restored", cx)?;
        cx.simulate_click(handle.into(), validate, Modifiers::none());
        cx.run_until_parked();
        anyhow::ensure!(
            cx.read(|cx| service.read(cx).running().is_none()),
            "Single click started Maven"
        );
        double_click(validate, cx);
        anyhow::ensure!(
            cx.read(|cx| service.read(cx).get(root).is_some_and(
                |project| matches!(&project.status,MavenStatus::Running(goal) if goal=="validate")
            )),
            "Double click did not launch validate"
        );
        wait(cx, |status| matches!(status, MavenStatus::Succeeded))?;
        capture("13-reactor-console", cx)?;
        let context = handle.update(cx, |_, window, cx| window.to_async(cx))?;
        cx.background_executor.allow_parking();
        let files = cx
            .foreground_executor
            .block_test(ProjectPanel::load(workspace.downgrade(), context));
        cx.background_executor.forbid_parking();
        let files = files?;
        cx.update_window(handle.into(), |_, window, cx| {
            workspace.update(cx, |workspace, cx| {
                workspace.add_panel(files, window, cx);
                workspace.open_panel::<ProjectPanel>(window, cx);
            });
        })?;
        capture("13a-files", cx)?;
        right_click(128., 154., cx);
        capture("13b-pom-menu", cx)?;
        hover(192., 376., cx);
        capture("13c-pom-maven", cx)?;
        cx.simulate_click(handle.into(), point(px(830.), px(340.)), Modifiers::none());
        cx.run_until_parked();
        let open_preferences = |width,
                                height,
                                cx: &mut VisualTestAppContext|
         -> Result<WindowHandle<SettingsWindow>> {
            let preferences = open_visual_window(
                cx,
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(Bounds {
                        origin: point(px(0.), px(0.)),
                        size: size(px(width), px(height)),
                    })),
                    focus: false,
                    show: false,
                    ..Default::default()
                },
                move |window, cx| {
                    cx.new(|cx| SettingsWindow::test_with_workspace(Some(handle), window, cx))
                },
            )?;
            focus(cx)?;
            cx.simulate_click(handle.into(), point(px(1187.), px(53.)), Modifiers::none());
            cx.run_until_parked();
            cx.update_window(preferences.into(), |_, window, _| window.refresh())?;
            cx.run_until_parked();
            Ok(preferences)
        };
        let save_preferences = |preferences: WindowHandle<SettingsWindow>,
                                name: &str,
                                cx: &mut VisualTestAppContext|
         -> Result<()> {
            cx.run_until_parked();
            cx.update_window(preferences.into(), |_, window, _| window.refresh())?;
            cx.run_until_parked();
            let path = output.join(format!("{name}.png"));
            anyhow::ensure!(!path.is_symlink(), "Unexpected screenshot link");
            let image = cx.capture_screenshot(preferences.into())?;
            if name == "20-narrow" {
                anyhow::ensure!(
                    image.width() == 626 * image.height() / 710,
                    "Unexpected narrow viewport"
                );
            }
            image.save(path)?;
            Ok(())
        };
        let preferences = open_preferences(960., 820., cx)?;
        let capture_settings =
            |name: &str, cx: &mut VisualTestAppContext| save_preferences(preferences, name, cx);
        capture_settings("14-settings", cx)?;
        settings
            .as_object_mut()
            .context("Expected visual settings")?
            .remove("maven");
        cx.update_global::<settings::SettingsStore, _>(|store, cx| {
            store.set_user_settings(&settings.to_string(), cx).result()
        })?;
        capture_settings("15-automatic", cx)?;
        preferences.update(cx, |settings, _, _| {
            anyhow::ensure!(
                settings.test_maven_home() == std::env::var_os("MAVEN_HOME").map(PathBuf::from),
                "Automatic Maven detection failed"
            );
            Ok::<_, anyhow::Error>(())
        })??;
        cx.simulate_click(
            preferences.into(),
            point(px(806.), px(154.)),
            Modifiers::none(),
        );
        capture_settings("16-installations", cx)?;
        let controls = |cx: &mut VisualTestAppContext| {
            preferences.update(cx, |settings, _, _| settings.test_maven_controls())
        };
        anyhow::ensure!(controls(cx)?.0, "Maven installation picker did not open");
        // PopoverMenu defers focus for two frames; offscreen windows have no display link.
        for _ in 0..2 {
            cx.update_window(preferences.into(), |_, window, cx| {
                window.simulate_next_frame(cx)
            })?;
            cx.run_until_parked();
        }
        cx.dispatch_action(preferences.into(), menu::SelectNext);
        capture_settings("16a-keyboard", cx)?;
        cx.dispatch_action(preferences.into(), menu::SelectNext);
        cx.dispatch_action(preferences.into(), menu::SelectNext);
        capture_settings("16b-home-detail", cx)?;
        cx.dispatch_action(preferences.into(), menu::Cancel);
        cx.run_until_parked();
        anyhow::ensure!(
            !controls(cx)?.0,
            "Maven installation picker did not dismiss"
        );
        cx.simulate_click(
            preferences.into(),
            point(px(330.), px(399.)),
            Modifiers::none(),
        );
        capture_settings("17-advanced", cx)?;
        anyhow::ensure!(controls(cx)?.1, "Advanced Maven paths did not expand");
        cx.simulate_click(
            preferences.into(),
            point(px(910.), px(220.)),
            Modifiers::none(),
        );
        capture_settings("18-override", cx)?;
        anyhow::ensure!(
            controls(cx)?.2,
            "Maven settings override did not start editing"
        );
        cx.simulate_input(preferences.into(), "unsaved");
        capture_settings("18a-editing", cx)?;
        cx.dispatch_action(preferences.into(), menu::Cancel);
        cx.run_until_parked();
        anyhow::ensure!(!controls(cx)?.2, "Maven settings edit did not cancel");
        cx.simulate_click(
            preferences.into(),
            point(px(320.), px(35.)),
            Modifiers::none(),
        );
        capture_settings("19-project", cx)?;
        anyhow::ensure!(
            preferences.update(cx, |settings, _, _| settings.test_maven_project_scope())?,
            "Unexpected Maven project scope"
        );
        cx.update_window(preferences.into(), |_, window, _| window.remove_window())?;
        cx.run_until_parked();
        let preferences = open_preferences(626., 710., cx)?;
        save_preferences(preferences, "20-narrow", cx)?;
        anyhow::ensure!(
            preferences
                .update(cx, |settings, _, _| settings.test_maven_home())?
                .is_some(),
            "Missing narrow Maven settings"
        );
        for (name, offset) in [("21-import", -625.), ("22-runner", -650.)] {
            cx.simulate_event(
                preferences.into(),
                gpui::ScrollEvent {
                    position: point(px(444.), px(405.)),
                    delta: gpui::ScrollDelta::Pixels(point(px(0.), px(offset))),
                    touch_phase: gpui::TouchPhase::Moved,
                    ..Default::default()
                },
            );
            save_preferences(preferences, name, cx)?;
        }
        cx.update_window(preferences.into(), |_, window, _| window.remove_window())?;
        cx.update_window(handle.into(), |_, window, _| window.remove_window())?;
        cx.run_until_parked();
        return Ok(());
    }
    // The hidden Metal window has no display link. Paint the workspace once so
    // action dispatch sees the same focused pane as an interactive window.
    cx.update_window(handle.into(), |_, window, cx| {
        window.focus(&workspace.focus_handle(cx), cx)
    })?;
    cx.capture_screenshot(handle.into())?;
    let toggle = cx.read(|cx| cx.build_action("Maven::ToggleFocus", None))?;
    cx.update_window(handle.into(), |_, window, cx| {
        window.dispatch_action(toggle, cx)
    })?;
    cx.run_until_parked();
    let panel = cx.update(|cx| -> Result<_> {
        let dock = workspace.read(cx).bottom_dock().clone();
        let panel = dock
            .read(cx)
            .visible_panel()
            .filter(|panel| panel.persistent_name() == "MavenPanel")
            .context("Maven dock did not open")?
            .clone();
        dock.update(cx, |dock, cx| {
            dock.set_panel_size_state(
                panel.as_ref(),
                PanelSizeState {
                    size: Some(px(410.)),
                    flex: None,
                },
                cx,
            )
        });
        Ok(panel)
    })?;
    capture("01-initial", cx)?;
    cx.simulate_click(handle.into(), point(px(786.), px(499.)), Modifiers::none());
    capture("02-syncing", cx)?;
    wait(cx, |status| matches!(status, MavenStatus::Ready))?;
    capture("03-effective-pom", cx)?;
    let focus = |cx: &mut VisualTestAppContext| -> Result<()> {
        cx.update_window(handle.into(), |_, window, cx| {
            window.focus(&panel.panel_focus_handle(cx), cx)
        })?;
        cx.run_until_parked();
        Ok(())
    };
    focus(cx)?;
    cx.simulate_keystrokes(handle.into(), "left down down enter");
    capture("04-module", cx)?;
    for (x, name) in [
        (396., "05-lifecycle"),
        (444., "06-plugins"),
        (480., "07-dependencies"),
        (516., "08-profiles"),
    ] {
        cx.simulate_click(handle.into(), point(px(x), px(308.)), Modifiers::none());
        capture(name, cx)?;
        if name == "06-plugins" {
            cx.simulate_click(handle.into(), point(px(405.), px(337.)), Modifiers::none());
            wait(cx, |status| matches!(status, MavenStatus::Ready))?;
            anyhow::ensure!(
                cx.read(|cx| service
                    .read(cx)
                    .get(root)
                    .and_then(|project| project.model.as_ref())
                    .is_some_and(|model| model
                        .modules
                        .iter()
                        .flat_map(|module| &module.plugins)
                        .any(|plugin| plugin.goals.iter().any(|goal| goal == "effective-pom")))),
                "The Help Plugin did not return its goals"
            );
            capture("06a-all-goals", cx)?;
        }
    }
    cx.simulate_click(handle.into(), point(px(398.), px(389.)), Modifiers::none());
    wait(cx, |status| matches!(status, MavenStatus::Ready))?;
    anyhow::ensure!(
        cx.read(|cx| service
            .read(cx)
            .get(root)
            .and_then(|project| project.model.as_ref())
            .is_some_and(|model| model
                .profiles
                .iter()
                .any(|profile| profile.id == "integration" && profile.active))),
        "Maven did not activate the integration profile"
    );
    capture("08a-integration", cx)?;
    let submit = |goals: &str, cx: &mut VisualTestAppContext| -> Result<()> {
        focus(cx)?;
        cx.simulate_keystrokes(handle.into(), "/");
        cx.capture_screenshot(handle.into())?;
        cx.dispatch_action(handle.into(), editor::actions::SelectAll);
        cx.simulate_input(handle.into(), goals);
        cx.dispatch_action(handle.into(), menu::Confirm);
        Ok(())
    };
    submit("not-a-lifecycle-phase", cx)?;
    wait(cx, |status| matches!(status, MavenStatus::Failed(_)))?;
    capture("09-failed", cx)?;
    cx.simulate_click(handle.into(), point(px(74.), px(276.)), Modifiers::none());
    wait(cx, |status| matches!(status, MavenStatus::Ready))?;
    capture("10-retry", cx)?;
    submit("test", cx)?;
    wait(cx, |status| matches!(status, MavenStatus::Succeeded))?;
    capture("11-test-console", cx)?;
    focus(cx)?;
    let analyzer = cx.read(|cx| cx.build_action("Maven::OpenDependencyAnalyzer", None))?;
    cx.update_window(handle.into(), |_, window, cx| {
        window.dispatch_action(analyzer, cx)
    })?;
    capture("12-analyzer", cx)?;
    let settle = |cx: &mut VisualTestAppContext| {
        for _ in 0..25 {
            cx.advance_clock(Duration::from_millis(10));
            std::thread::sleep(Duration::from_millis(10));
        }
    };
    focus(cx)?;
    cx.simulate_keystrokes(handle.into(), "home down right down");
    capture("13-expand", cx)?;
    let click = |x: f32, y: f32, cx: &mut VisualTestAppContext| {
        cx.simulate_click(handle.into(), point(px(x), px(y)), Modifiers::none());
        settle(cx);
    };
    let search = |query: &str, cx: &mut VisualTestAppContext| -> Result<()> {
        focus(cx)?;
        cx.simulate_keystrokes(handle.into(), "/");
        cx.capture_screenshot(handle.into())?;
        cx.dispatch_action(handle.into(), editor::actions::SelectAll);
        cx.simulate_input(handle.into(), query);
        settle(cx);
        Ok(())
    };
    click(795., 518., cx);
    capture("13a-paths", cx)?;
    click(795., 443., cx);
    capture("13b-downstream", cx)?;
    click(795., 393., cx);
    capture("13c-upstream", cx)?;
    search("commons-lang3", cx)?;
    capture("14-search", cx)?;
    click(795., 593., cx);
    capture("14a-parent", cx)?;
    click(705., 369., cx);
    click(795., 619., cx);
    capture("14b-bom", cx)?;
    click(705., 369., cx);
    cx.simulate_click(handle.into(), point(px(795.), px(442.)), Modifiers::none());
    settle(cx);
    capture("15-archive", cx)?;
    click(762., 368., cx);
    capture("16-classes", cx)?;
    let extra_fixture = cx.read(|cx| {
        service
            .read(cx)
            .get(root)
            .and_then(|project| project.model.as_ref())
            .and_then(|model| model.graph.as_ref())
            .is_some_and(|graph| {
                graph
                    .iter(None)
                    .any(|(_, node)| node.coordinate == "fixture.graph:left:1.0")
            })
    });
    if extra_fixture {
        search("equal-depth", cx)?;
        click(407., 395., cx);
        capture("16a-conflict", cx)?;
        click(790., 418., cx);
        capture("16b-winner", cx)?;
        search("commons-collections4", cx)?;
        click(795., 442., cx);
        click(834., 368., cx);
        capture("16c-source-jar", cx)?;
        click(794., 593., cx);
        capture("16d-source", cx)?;
        search("commons-lang3", cx)?;
    }
    cx.simulate_click(handle.into(), point(px(1220.), px(338.)), Modifiers::none());
    wait(cx, |status| matches!(status, MavenStatus::Succeeded))?;
    settle(cx);
    anyhow::ensure!(
        cx.read(
            |cx| service.read(cx).get(root).is_some_and(|reactor| reactor
                .usage
                .as_ref()
                .is_some_and(|report| report.has_evidence(2)))
        ),
        "Dependency analysis did not produce module bytecode evidence"
    );
    capture("17-analysis", cx)?;
    search("spring-context", cx)?;
    capture("18-references", cx)?;
    cx.update_window(handle.into(), |_, window, _| window.remove_window())?;
    cx.run_until_parked();
    Ok(())
}

#[cfg(target_os = "macos")]
mod java_debug {
    use anyhow::{Context as _, Result, ensure};
    use debugger_ui::{
        debugger_panel::DebugPanel,
        java::{RunJavaTests, ShowJavaTests, selected_test},
    };
    use editor::Editor;
    use gpui::{
        App, Entity, Focusable as _, Modifiers, VisualTestAppContext, WindowHandle, point, px,
    };
    use language::{FakeLspAdapter, Language, LanguageConfig, LanguageMatcher};
    use project::{
        debugger::java::{TestScope, TestSpec, TestState},
        java_project::JavaImportStatus,
        maven::test_run::TestStatus,
    };
    use serde_json::{Value, json};
    use std::{
        fs,
        path::Path,
        sync::Arc,
        time::{Duration, Instant},
    };
    use workspace::{AppState, MultiWorkspace, Workspace};

    const SOURCE: &str = "library/src/test/java/com/example/multimodule/service/MyServiceTest.java";
    const CLASS: &str = "com.example.multimodule.service.MyServiceTest";
    const APP_TEST: &str = "com.example.multimodule.application.DemoApplicationTest";

    pub(super) fn register(
        root: &Path,
        app_state: &AppState,
    ) -> Result<futures::channel::mpsc::UnboundedReceiver<lsp::FakeLanguageServer>> {
        let repository = root.parent().context("Missing fixture")?.join("repository");
        let repository = repository.to_str().context("Invalid repository path")?;
        let root = root.to_str().context("Invalid reactor path")?;
        let import = serde_json::from_str::<Value>(
            &include_str!("../../project/src/java_project/jdt_responses.json")
                .replace("file:/project/", "file:///project/")
                .replace("/project/", &format!("{root}/"))
                .replace("/sandbox/home/.m2/repository", repository),
        )?["maven"]
            .take();
        let mut import = import;
        for entry in import["entries"]
            .as_object_mut()
            .context("Missing JDT projects")?
            .values_mut()
        {
            entry["org.eclipse.jdt.ls.core.vm.location"] =
                json!(std::env::var("LUMA_MAVEN_IMPORTER")?);
        }
        let probe = fs::read_to_string(std::env::var("LUMA_JAVA_TEST_RECORDING")?)
            .context("Missing T09 JDT LS recording")?;
        let recording = serde_json::from_str::<Value>(
            &probe
                .replace("file:/fixture", "file:///fixture")
                .replace("/fixture", root)
                .replace("/isolated/home/.m2/repository", repository),
        )?;
        let tests = recording["tests"]
            .as_object()
            .context("Missing JDT test replies")?
            .clone();
        ensure!(
            tests.contains_key("library-test"),
            "Missing recorded library test classpath"
        );

        app_state.languages.add(Arc::new(Language::new(
            LanguageConfig {
                name: "Java".into(),
                matcher: Arc::new(LanguageMatcher {
                    path_suffixes: vec!["java".into()],
                    ..Default::default()
                }),
                ..Default::default()
            },
            None,
        )));
        let adapter = FakeLspAdapter {
            name: "jdtls",
            capabilities: lsp::ServerCapabilities {
                text_document_sync: Some(lsp::TextDocumentSyncCapability::Kind(
                    lsp::TextDocumentSyncKind::INCREMENTAL,
                )),
                ..Default::default()
            },
            initializer: Some(Box::new(move |server| {
                let import = import.clone();
                let tests = tests.clone();
                server.set_request_handler::<lsp::request::ExecuteCommand, _, _>(
                    move |params, _| {
                        let response = match params.command.as_str() {
                            "java.project.getAll" if params.arguments.is_empty() => {
                                import.get("projects")
                            }
                            "java.project.getAll" => import.get("all"),
                            "java.project.listSourcePaths" => import.get("sourcePaths"),
                            "java.project.getSettings" => params
                                .arguments
                                .first()
                                .and_then(Value::as_str)
                                .and_then(|uri| import["entries"].get(uri)),
                            _ => tests
                                .values()
                                .find(|reply| {
                                    reply["params"]["command"] == params.command
                                        && reply["params"]["arguments"].as_array()
                                            == Some(&params.arguments)
                                })
                                .and_then(|reply| reply.get("result")),
                        }
                        .cloned();
                        async move {
                            Ok(Some(response.with_context(|| {
                                format!("Unrecorded JDT command: {}", params.command)
                            })?))
                        }
                    },
                );
            })),
            ..Default::default()
        };
        Ok(app_state.languages.register_fake_lsp("Java", adapter))
    }

    fn wait(
        state: &str,
        cx: &mut VisualTestAppContext,
        ready: impl Fn(&App) -> Result<bool>,
    ) -> Result<()> {
        let deadline = Instant::now() + Duration::from_secs(90);
        loop {
            cx.run_until_parked();
            if cx
                .read(&ready)
                .with_context(|| format!("Waiting for {state}"))?
            {
                return Ok(());
            }
            ensure!(Instant::now() < deadline, "Timed out waiting for {state}");
            // The compiler and Surefire run in real child processes outside GPUI's clock.
            cx.advance_clock(Duration::from_millis(10));
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    pub(super) fn run(
        root: &Path,
        handle: WindowHandle<MultiWorkspace>,
        workspace: &Entity<Workspace>,
        capture: impl Fn(&str, &mut VisualTestAppContext) -> Result<()>,
        cx: &mut VisualTestAppContext,
    ) -> Result<()> {
        let project = cx.read(|cx| workspace.read(cx).project().clone());
        let source = root.join(SOURCE);
        let path = cx
            .read(|cx| project.read(cx).find_project_path(&source, cx))
            .context("Missing MyServiceTest source")?;
        let tree = path.worktree_id;
        let task = cx.update_window(handle.into(), |_, window, cx| {
            workspace.update(cx, |workspace, cx| {
                let panel = DebugPanel::new(workspace, window, cx);
                workspace.add_panel(panel, window, cx);
                workspace.open_path(path, None, true, window, cx)
            })
        })?;
        cx.background_executor.allow_parking();
        let item = cx.foreground_executor.block_test(task);
        cx.background_executor.forbid_parking();
        let editor = item?
            .downcast::<Editor>()
            .context("Expected a Java editor")?;
        wait("JDT LS Maven import", cx, |cx| {
            match project
                .read(cx)
                .java_project(tree)
                .map(|state| state.status())
            {
                None | Some(JavaImportStatus::Loading) => Ok(false),
                Some(JavaImportStatus::Ready) => Ok(true),
                Some(status) => anyhow::bail!("Java import failed: {status:?}"),
            }
        })?;
        cx.update_window(handle.into(), |_, window, cx| {
            window.focus(&editor.focus_handle(cx), cx)
        })?;
        capture("01-source", cx)?;
        cx.dispatch_action(handle.into(), ShowJavaTests);
        wait("Java test discovery", cx, |cx| {
            Ok(selected_test(workspace.read(cx), cx)?
                .is_some_and(|spec| spec.scope == TestScope::Class && spec.names == [CLASS]))
        })?;
        capture("02-discovery", cx)?;
        cx.simulate_keystrokes(handle.into(), "left");
        capture("03-collapsed", cx)?;
        cx.simulate_keystrokes(handle.into(), "right down");
        let expected = TestSpec {
            scope: TestScope::Method,
            names: vec![format!("{CLASS}#contextLoads")],
            integration: false,
        };
        let method_selected = |cx: &App| -> Result<bool> {
            Ok(selected_test(workspace.read(cx), cx)?.as_ref() == Some(&expected))
        };
        ensure!(
            cx.read(method_selected)?,
            "Expected the contextLoads method before running"
        );
        capture("04-method", cx)?;
        cx.dispatch_action(handle.into(), RunJavaTests);
        wait("Surefire startup", cx, |cx| {
            selected_test(workspace.read(cx), cx)?;
            Ok(!matches!(project.read(cx).java_tests(), TestState::Idle))
        })?;
        capture("05-running", cx)?;
        wait("Surefire results", cx, |cx| {
            let result = match project.read(cx).java_tests() {
                TestState::Running { .. } => return Ok(false),
                TestState::Failed { message, .. } => anyhow::bail!("{message}"),
                TestState::Idle => anyhow::bail!("Test run disappeared"),
                TestState::Finished(result) => result,
            };
            ensure!(
                result.tree == tree
                    && result.module == "library-complete"
                    && result.spec == expected
                    && result.report.success
                    && matches!(result.report.cases.as_slice(), [case] if case.class == CLASS
                        && case.name == "contextLoads" && case.status == TestStatus::Passed)
                    && matches!(result.locations.as_slice(), [Some((path, 18))] if path == &source),
                "Expected one passing contextLoads test with its source location"
            );
            Ok(true)
        })?;
        capture("06-results", cx)?;
        cx.simulate_keystrokes(handle.into(), "end enter");
        wait("result navigation", cx, |cx| {
            Ok(workspace.read(cx).active_item_as::<Editor>(cx).as_ref() == Some(&editor))
        })?;
        capture("07-result-source", cx)?;
        cx.dispatch_action(handle.into(), ShowJavaTests);
        wait("method selection from source", cx, method_selected)?;
        let path = root.join(paths::local_debug_file_relative_path().as_std_path());
        ensure!(!path.try_exists()?, "Expected a fresh debug configuration");
        cx.simulate_click(handle.into(), point(px(280.), px(112.)), Modifiers::none());
        wait("debug.json save", cx, |cx| {
            selected_test(workspace.read(cx), cx)?;
            let Some(editor) = workspace.read(cx).active_item_as::<Editor>(cx) else {
                return Ok(false);
            };
            let text = editor.read(cx).text(cx);
            if !text.contains("contextLoads") || fs::read_to_string(&path)? != text {
                return Ok(false);
            }
            let scenarios = settings::parse_json_with_comments::<Vec<Value>>(&text)?;
            ensure!(
                matches!(scenarios.as_slice(), [config] if config["adapter"] == "Java (JDT)"
                    && config["request"] == "launch" && config["projectName"] == "library-complete"
                    && config["test"] == json!(expected)),
                "Saved configuration did not match the selected test"
            );
            Ok(true)
        })?;
        capture("08-debug-config", cx)?;

        // The isolated Spring Guides application asserts a value from this resource.
        // Withhold it for the first run and restore it for "Rerun failed tests".
        let resource = root.join("application/src/main/resources/application.properties");
        let withheld = root.join("application.properties.withheld");
        ensure!(
            !withheld.try_exists()?
                && !root
                    .join("application/target/classes/application.properties")
                    .try_exists()?,
            "Expected a fresh application module"
        );
        fs::rename(&resource, &withheld)?;
        let source = root.join("application/src/test/java/com/example/multimodule/application/DemoApplicationTest.java");
        let path = cx
            .read(|cx| project.read(cx).find_project_path(&source, cx))
            .context("Missing application test")?;
        let task = cx.update_window(handle.into(), |_, window, cx| {
            workspace.update(cx, |workspace, cx| {
                workspace.open_path(path, None, true, window, cx)
            })
        })?;
        cx.background_executor.allow_parking();
        let item = cx.foreground_executor.block_test(task);
        cx.background_executor.forbid_parking();
        let editor = item?
            .downcast::<Editor>()
            .context("Missing application editor")?;
        cx.update_window(handle.into(), |_, window, cx| {
            window.focus(&editor.focus_handle(cx), cx)
        })?;
        cx.dispatch_action(handle.into(), ShowJavaTests);
        let selected = |cx: &App| -> Result<bool> {
            Ok(selected_test(workspace.read(cx), cx)?
                .is_some_and(|spec| spec.scope == TestScope::Class && spec.names == [APP_TEST]))
        };
        wait("application test discovery", cx, selected)?;
        cx.dispatch_action(handle.into(), RunJavaTests);
        let failed = TestSpec {
            scope: TestScope::Failed,
            names: vec![format!("{APP_TEST}#contextLoads")],
            integration: false,
        };
        wait("application failure", cx, |cx| {
            selected_test(workspace.read(cx), cx)?;
            match project.read(cx).java_tests() {
                TestState::Failed { message, .. } => anyhow::bail!("{message}"),
                TestState::Finished(result)
                    if result.module == "multi-module-application-complete" =>
                {
                    ensure!(
                        !result.report.success
                            && result.failed.as_ref() == Some(&failed)
                            && matches!(result.report.cases.as_slice(),[case] if case.status==TestStatus::Failed && case.class==APP_TEST)
                            && matches!(result.locations.as_slice(),[Some((path,20))] if path==&source),
                        "Expected one application assertion failure with its source and selector"
                    );
                    Ok(true)
                }
                _ => Ok(false),
            }
        })?;
        capture("09-failed", cx)?;
        cx.simulate_keystrokes(handle.into(), "end enter");
        wait("failure navigation", cx, |cx| {
            Ok(workspace.read(cx).active_item_as::<Editor>(cx).as_ref() == Some(&editor))
        })?;
        capture("10-failure-source", cx)?;
        fs::rename(withheld, resource)?;
        cx.dispatch_action(handle.into(), ShowJavaTests);
        wait("application selection after navigation", cx, selected)?;
        cx.simulate_click(handle.into(), point(px(174.), px(81.)), Modifiers::none());
        cx.run_until_parked();
        cx.simulate_click(handle.into(), point(px(49.), px(112.)), Modifiers::none());
        wait("rerun failed tests", cx, |cx| {
            selected_test(workspace.read(cx), cx)?;
            match project.read(cx).java_tests() {
                TestState::Failed { message, .. } => anyhow::bail!("{message}"),
                TestState::Finished(result) if result.spec == failed => {
                    ensure!(
                        result.report.success
                            && result.failed.is_none()
                            && matches!(result.report.cases.as_slice(),[case] if case.status==TestStatus::Passed && case.name=="contextLoads" && case.class==APP_TEST),
                        "Rerun must pass only the previously failed method"
                    );
                    Ok(true)
                }
                _ => Ok(false),
            }
        })?;
        capture("11-rerun", cx)
    }
}

#[cfg(target_os = "macos")]
mod java_refactor {
    use super::{create_project_with_worktree, open_visual_window, run_visual_tests};
    use anyhow::{Context as _, Result, ensure};
    use editor::{
        Editor, SelectionEffects,
        actions::{Refactor, ShowLocalHistory, UndoRefactoring},
        java_refactoring::{
            error, form_ready, menu_ready, preview_ready, preview_test_count, stale_preview,
        },
        scroll::Autoscroll,
    };
    use gpui::{
        App, AppContext as _, Bounds, Entity, Focusable as _, VisualTestAppContext, WindowBounds,
        WindowHandle, WindowOptions, point, px, size,
    };
    use language::{Buffer, FakeLspAdapter, Language, LanguageConfig, LanguageMatcher};
    use lsp::{Range, request};
    use project::{
        java_project::JavaImportStatus,
        spring::fixture::{APPLICATION, PROPERTIES, SERVICE},
        trusted_worktrees::{self, PathTrust, TrustedWorktrees},
    };
    use serde_json::{Value, json};
    use std::{
        fs,
        path::{Component, Path},
        sync::Arc,
        time::{Duration, Instant},
    };
    use workspace::{AppState, MultiWorkspace, Workspace};

    const INPUTS: [&str; 9] = [
        "pom.xml",
        "library/pom.xml",
        "application/pom.xml",
        APPLICATION,
        PROPERTIES,
        SERVICE,
        "library/src/main/java/com/example/multimodule/service/ServiceProperties.java",
        "library/src/test/java/com/example/multimodule/service/MyServiceTest.java",
        "application/src/test/java/com/example/multimodule/application/DemoApplicationTest.java",
    ];
    const FIXTURE: &str = "../../target/maven-intelligence/fixtures/reactor";
    const PROBE: &str = "../../.craft/flow/20261220-java-intelligence/evidence/T08/probe";

    pub(super) fn run_isolated(output: &Path) -> Result<()> {
        ensure!(
            output.is_absolute() && !output.components().any(|part| part == Component::ParentDir),
            "LUMA_JAVA_REFACTOR_VISUAL must be an absolute directory without '..'"
        );
        let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
        let fixture = std::env::var_os("LUMA_JAVA_REFACTOR_FIXTURE")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| manifest.join(FIXTURE))
            .canonicalize()
            .context("Missing reactor fixture")?;
        let parent = output
            .ancestors()
            .find(|path| path.exists())
            .context("Missing screenshot parent")?
            .canonicalize()?;
        if let Some(recording) = std::env::var_os("LUMA_JAVA_REFACTOR_CAPTURE") {
            let recording = Path::new(&recording);
            ensure!(
                recording.is_absolute()
                    && recording.extension().is_some_and(|ext| ext == "json")
                    && recording.canonicalize()? == recording
                    && recording.is_file()
                    && recording.metadata()?.len() < 12 * 1024 * 1024,
                "Expected an absolute local JDT recording"
            );
        } else {
            ensure!(
                !parent.starts_with(manifest.join(PROBE).canonicalize()?),
                "Keep screenshots outside the JDT LS probe"
            );
        }
        ensure!(
            !parent.starts_with(&fixture),
            "Keep screenshots outside the reactor"
        );
        let isolated = tempfile::Builder::new()
            .prefix("luma-java-refactor-")
            .tempdir()?;
        let home = isolated.path().join("home");
        let tmp = isolated.path().join("tmp");
        let root = isolated.path().join("reactor");
        fs::create_dir_all(home.join("bin"))?;
        fs::create_dir(&tmp)?;
        for name in INPUTS {
            let source = fixture.join(name);
            ensure!(
                source.is_file() && source.canonicalize()? == source,
                "Missing or linked reactor input: {name}"
            );
            let target = root.join(name);
            fs::create_dir_all(target.parent().context("Missing reactor directory")?)?;
            fs::copy(source, target)?;
        }
        let keys = std::env::vars_os().map(|(key, _)| key).collect::<Vec<_>>();
        // SAFETY: main runs this before GPUI starts. Keep user credentials,
        // shell configuration and installed Java tooling out of the trusted copy.
        unsafe {
            for key in keys {
                if !matches!(
                    key.to_str(),
                    Some(
                        "LANG"
                            | "LC_ALL"
                            | "ZED_STATELESS"
                            | "XPC_SERVICE_NAME"
                            | "XPC_FLAGS"
                            | "__CF_USER_TEXT_ENCODING"
                            | "LUMA_JAVA_REFACTOR_VISUAL"
                            | "LUMA_JAVA_REFACTOR_CAPTURE"
                    )
                ) {
                    std::env::remove_var(key);
                }
            }
            std::env::set_var("HOME", &home);
            std::env::set_var("CFFIXED_USER_HOME", &home);
            std::env::set_var("TMPDIR", &tmp);
            std::env::set_var("PATH", home.join("bin"));
        }
        ensure!(
            paths::home_dir() == &home
                && paths::settings_file().starts_with(&home)
                && paths::data_dir().starts_with(&home),
            "Expected isolated Java settings and data directories"
        );
        fs::create_dir_all(output)?;
        ui::i18n::init(
            if output.ends_with("dark") || output.parent().is_some_and(|dir| dir.ends_with("en")) {
                ui::i18n::Locale::English
            } else {
                ui::i18n::Locale::SimplifiedChinese
            },
        );
        run_visual_tests(root, false)
    }

    // Decoding an edit as WorkspaceEdit before forwarding it can lose wire
    // details such as an explicit null version or simultaneous empty changes.
    enum RecordedRename {}
    impl request::Request for RecordedRename {
        type Params = lsp::RenameParams;
        type Result = Value;
        const METHOD: &'static str = request::Rename::METHOD;
    }

    enum RecordedResolve {}
    impl request::Request for RecordedResolve {
        type Params = Value;
        type Result = Value;
        const METHOD: &'static str = request::CodeActionResolveRequest::METHOD;
    }

    enum RecordedSignature {}
    impl request::Request for RecordedSignature {
        type Params = Value;
        type Result = Value;
        const METHOD: &'static str = "java/getChangeSignatureInfo";
    }
    enum RecordedEdit {}
    impl request::Request for RecordedEdit {
        type Params = Value;
        type Result = Value;
        const METHOD: &'static str = "java/getRefactorEdit";
    }

    fn adapter(root: &Path) -> Result<FakeLspAdapter> {
        let base = url::Url::from_directory_path(root)
            .ok()
            .context("Invalid reactor URI")?;
        let probe = Path::new(env!("CARGO_MANIFEST_DIR")).join(PROBE);
        let recording = |file: &str| -> Result<Value> {
            let raw = fs::read_to_string(probe.join(file))
                .with_context(|| format!("Missing T08 probe: {file}"))?;
            Ok(serde_json::from_str(
                &raw.replace("file:///fixture/", base.as_str()),
            )?)
        };
        let source = lsp::Uri::from_file_path(root.join(SERVICE))
            .ok()
            .context("Invalid MyService URI")?;
        let import;
        let renames;
        let actions;
        let action_range;
        let make_static;
        let signature;
        let edit;
        let mut hierarchy = None;
        if let Some(capture) = std::env::var_os("LUMA_JAVA_REFACTOR_CAPTURE") {
            let raw = fs::read_to_string(capture)?;
            let mut capture: Value = serde_json::from_str(
                &raw.replace("file:///fixture/workspace/", base.as_str())
                    .replace("/fixture/workspace/", &format!("{}/", root.display())),
            )?;
            for name in INPUTS.into_iter().filter(|name| name.ends_with(".java")) {
                ensure!(
                    capture["sources"][name] == fs::read_to_string(root.join(name))?,
                    "JDT source changed: {name}"
                );
            }
            import = capture["model"].take();
            let method: Range = serde_json::from_value(
                capture["methods"]["method"]["definition"][0]["range"].clone(),
            )?;
            renames = vec![(method, "serviceMessage", capture["edits"]["method"].take())];
            action_range =
                serde_json::from_value(capture["forms"]["signature"]["params"]["range"].clone())?;
            actions = capture["forms"]["signature"]["offers"].take();
            signature = capture["signature"]["signature"].take();
            edit = json!({
                "params": {"commandArguments":capture["signature"]["commandArguments"]},
                "result": {"edit":capture["edits"]["signature"]},
            });
            make_static = Value::Null;
            hierarchy = Some(capture["methods"]["method"].take());
        } else {
            let tests = recording("standard.json")?["tests"].take();
            let method: Range = serde_json::from_value(tests["method-prepare"]["result"].clone())?;
            let class: Range = serde_json::from_value(tests["class-prepare"]["result"].clone())?;
            renames = vec![
                (method, "serviceMessage", recording("method-rename.json")?),
                (class, "GreetingService", recording("class-rename.json")?),
            ];
            action_range = method;
            actions = tests["method"]["result"].clone();
            make_static = tests["method-1"].clone();
            let extended = recording("extended.json")?["tests"].take();
            signature = extended["signature-info"]["result"].clone();
            edit = extended["signature-edit"].clone();
            import = serde_json::from_str::<Value>(
                &include_str!("../../project/src/java_project/jdt_responses.json")
                    .replace("file:/project/", base.as_str())
                    .replace("/project/", &format!("{}/", root.display())),
            )?["maven"]
                .take();
        }
        let renames = Arc::new(renames);
        Ok(FakeLspAdapter {
            name: "jdtls",
            capabilities: lsp::ServerCapabilities {
                definition_provider: hierarchy.is_some().then_some(lsp::OneOf::Left(true)),
                call_hierarchy_provider: hierarchy
                    .is_some()
                    .then_some(lsp::CallHierarchyServerCapability::Simple(true)),
                rename_provider: Some(lsp::OneOf::Right(lsp::RenameOptions {
                    prepare_provider: Some(true),
                    work_done_progress_options: Default::default(),
                })),
                code_action_provider: Some(lsp::CodeActionProviderCapability::Options(
                    lsp::CodeActionOptions {
                        resolve_provider: Some(true),
                        ..Default::default()
                    },
                )),
                text_document_sync: Some(lsp::TextDocumentSyncCapability::Kind(
                    lsp::TextDocumentSyncKind::INCREMENTAL,
                )),
                ..Default::default()
            },
            initializer: Some(Box::new(move |server| {
                if let Some(hierarchy) = &hierarchy {
                    let definition = hierarchy["definition"].clone();
                    server.set_request_handler::<request::GotoDefinition, _, _>(move |_, _| {
                        let response = definition.clone();
                        async move { Ok(Some(serde_json::from_value(response)?)) }
                    });
                    let items = hierarchy["items"].clone();
                    server.set_request_handler::<request::CallHierarchyPrepare, _, _>(
                        move |_, _| {
                            let items = items.clone();
                            async move { Ok(Some(serde_json::from_value(items)?)) }
                        },
                    );
                    let incoming = hierarchy["incoming"].clone();
                    let parents = hierarchy["overrides"].clone();
                    server.set_request_handler::<request::CallHierarchyIncomingCalls, _, _>(
                        move |params, _| {
                            let response = if params.item.name == "message() : String" {
                                Some(incoming.clone())
                            } else {
                                parents
                                    .as_array()
                                    .and_then(|entries| {
                                        entries.iter().find(|entry| {
                                            entry["item"]["uri"] == params.item.uri.as_str()
                                                && entry["item"]["name"] == params.item.name
                                        })
                                    })
                                    .map(|entry| entry["parents"].clone())
                            };
                            async move {
                                Ok(Some(serde_json::from_value(
                                    response.context("Unrecorded caller")?,
                                )?))
                            }
                        },
                    );
                }
                let import = import.clone();
                server.set_request_handler::<request::ExecuteCommand, _, _>(move |params, _| {
                    let response = match params.command.as_str() {
                        "java.project.getAll" if params.arguments.is_empty() => {
                            import.get("projects")
                        }
                        "java.project.getAll" => import.get("all"),
                        "java.project.listSourcePaths" => import.get("sourcePaths"),
                        "java.project.getSettings" => params
                            .arguments
                            .first()
                            .and_then(Value::as_str)
                            .and_then(|uri| import["entries"].get(uri)),
                        _ => None,
                    }
                    .cloned();
                    async move { Ok(Some(response.context("Unrecorded JDT project query")?)) }
                });
                let matching = {
                    let source = source.clone();
                    let renames = renames.clone();
                    move |position: &lsp::TextDocumentPositionParams| {
                        renames
                            .iter()
                            .find(|(range, _, _)| {
                                position.text_document.uri == source
                                    && range.start <= position.position
                                    && position.position < range.end
                            })
                            .cloned()
                    }
                };
                let prepared = matching.clone();
                server.set_request_handler::<request::PrepareRenameRequest, _, _>(
                    move |params, _| {
                        let prepared = prepared(&params)
                            .map(|(range, _, _)| lsp::PrepareRenameResponse::Range(range));
                        async move { Ok(prepared) }
                    },
                );
                server.set_request_handler::<RecordedRename, _, _>(move |params, _| {
                    let response = matching(&params.text_document_position);
                    async move {
                        let (_, expected, edit) = response.context("Unexpected rename location")?;
                        ensure!(params.new_name == expected, "Unexpected rename input");
                        Ok(edit)
                    }
                });
                let source = source.clone();
                let actions = actions.clone();
                server.set_request_handler::<request::CodeActionRequest, _, _>(move |params, _| {
                    let selected =
                        params.text_document.uri == source && params.range == action_range;
                    let actions = selected.then(|| actions.clone());
                    async move { Ok(actions.map(serde_json::from_value).transpose()?) }
                });
                let info = signature.clone();
                server.set_request_handler::<RecordedSignature, _, _>(move |_, _| {
                    let info = info.clone();
                    async move { Ok(info) }
                });
                let response = edit.clone();
                server.set_request_handler::<RecordedEdit, _, _>(move |params, _| {
                    let response = response.clone();
                    async move {
                        ensure!(
                            params["command"] == "changeSignature"
                                && params["commandArguments"]
                                    == response["params"]["commandArguments"],
                            "Signature form lost argument identity"
                        );
                        Ok(response["result"].clone())
                    }
                });
                let make_static = make_static.clone();
                server.set_request_handler::<RecordedResolve, _, _>(move |params, _| {
                    let response =
                        (params == make_static["params"]).then(|| make_static["result"].clone());
                    async move { response.context("Expected JDT Make Static action") }
                });
            })),
            ..Default::default()
        })
    }

    #[derive(Clone, Copy, PartialEq)]
    enum Change {
        Original,
        Method,
        Class,
    }

    struct Scene<'a> {
        root: &'a Path,
        output: &'a Path,
        original: Vec<(&'static str, String)>,
        handle: WindowHandle<MultiWorkspace>,
        workspace: Entity<Workspace>,
        editor: Entity<Editor>,
        buffer: Entity<Buffer>,
    }

    impl Scene<'_> {
        fn check(&self, change: Change, cx: &VisualTestAppContext) -> Result<()> {
            let service = self.root.join(SERVICE);
            let renamed = service.with_file_name("GreetingService.java");
            ensure!(
                service.try_exists()? == (change != Change::Class)
                    && renamed.try_exists()? == (change == Change::Class),
                "Unexpected Java resource rename"
            );
            for (name, original) in &self.original {
                let mut path = self.root.join(name);
                let expected = match change {
                    Change::Original => original.clone(),
                    Change::Method => original.replace("message()", "serviceMessage()"),
                    Change::Class => {
                        if path == service {
                            path = renamed.clone();
                        }
                        original
                            .replace("MyService", "GreetingService")
                            .replace("GreetingServiceTest", "MyServiceTest")
                    }
                };
                ensure!(
                    fs::read_to_string(&path)? == expected,
                    "Unexpected contents after refactoring: {name}"
                );
                if *name == SERVICE {
                    ensure!(
                        cx.read(|cx| {
                            let buffer = self.buffer.read(cx);
                            !buffer.is_dirty()
                                && !buffer.has_conflict()
                                && !buffer.read_only()
                                && buffer.text() == expected
                                && buffer
                                    .file()
                                    .and_then(|file| file.as_local())
                                    .is_some_and(|file| file.abs_path(cx) == path)
                        }),
                        "Open service buffer disagrees with the saved file"
                    );
                }
            }
            Ok(())
        }

        fn wait_for(
            &self,
            state: &str,
            ready: impl Fn(&Workspace, &mut gpui::Window, &mut App) -> Result<bool>,
            cx: &mut VisualTestAppContext,
        ) -> Result<()> {
            let deadline = Instant::now() + Duration::from_secs(12);
            loop {
                cx.run_until_parked();
                if cx.update_window(self.handle.into(), |_, window, cx| {
                    self.workspace.update(cx, |workspace, cx| {
                        if let Some(message) = error(workspace, cx) {
                            anyhow::bail!("{state}: {message}");
                        }
                        ready(workspace, window, cx)
                    })
                })?? {
                    return Ok(());
                }
                ensure!(Instant::now() < deadline, "Timed out waiting for {state}");
                // The transaction uses RealFs worker threads outside GPUI's test clock.
                cx.advance_clock(Duration::from_millis(10));
                std::thread::sleep(Duration::from_millis(5));
            }
        }

        fn capture(&self, name: &str, cx: &mut VisualTestAppContext) -> Result<image::RgbaImage> {
            cx.update_window(self.handle.into(), |_, window, _| {
                ensure!(!window.is_window_active(), "{name} activated the window");
                window.refresh();
                Ok::<_, anyhow::Error>(())
            })??;
            cx.run_until_parked();
            let frame = cx.capture_screenshot(self.handle.into())?;
            let mut screenshot = tempfile::NamedTempFile::new_in(self.output)?;
            frame.write_to(&mut screenshot, image::ImageFormat::Png)?;
            screenshot.persist(self.output.join(format!("{name}.png")))?;
            println!("Captured {name} (recorded JDT LS, isolated reactor) active=false");
            Ok(frame)
        }

        fn select(
            &self,
            row: u32,
            columns: std::ops::Range<u32>,
            cx: &mut VisualTestAppContext,
        ) -> Result<()> {
            cx.update_window(self.handle.into(), |_, window, cx| {
                self.editor.update(cx, |editor, cx| {
                    let start = language::Point::new(row, columns.start);
                    let end = language::Point::new(row, columns.end);
                    editor.change_selections(
                        SelectionEffects::scroll(Autoscroll::center()),
                        window,
                        cx,
                        |selections| selections.select_ranges([start..end]),
                    );
                });
                window.focus(&self.editor.focus_handle(cx), cx);
                window.refresh();
            })?;
            cx.run_until_parked();
            cx.capture_screenshot(self.handle.into())?;
            Ok(())
        }

        fn preview(&self, cx: &mut VisualTestAppContext) -> Result<()> {
            self.wait_for(
                "Java preview",
                |workspace, _, cx| Ok(preview_ready(workspace, cx)),
                cx,
            )
        }

        fn dismiss(&self, key: &str, change: Change, cx: &mut VisualTestAppContext) -> Result<()> {
            cx.simulate_keystrokes(self.handle.into(), key);
            self.wait_for(
                "Java dialog dismissal",
                |workspace, window, cx| Ok(!workspace.has_active_modal(window, cx)),
                cx,
            )?;
            self.check(change, cx)
        }

        fn rename(
            &self,
            class: bool,
            input: Option<&str>,
            cx: &mut VisualTestAppContext,
        ) -> Result<()> {
            let (row, column, from, to) = if class {
                (7, 15, "MyService", "GreetingService")
            } else {
                (15, 16, "message", "serviceMessage")
            };
            self.select(row, column..column, cx)?;
            cx.simulate_keystrokes(self.handle.into(), "shift-f6");
            self.wait_for(
                "inline rename editor",
                |_, _, cx| {
                    Ok(self
                        .editor
                        .read(cx)
                        .pending_rename()
                        .is_some_and(|rename| rename.old_name.as_ref() == from))
                },
                cx,
            )?;
            cx.capture_screenshot(self.handle.into())?;
            cx.simulate_input(self.handle.into(), to);
            ensure!(
                cx.read(|cx| self
                    .editor
                    .read(cx)
                    .pending_rename()
                    .is_some_and(|rename| rename.editor.read(cx).text(cx) == to)),
                "Inline rename input was not accepted"
            );
            if let Some(name) = input {
                self.capture(name, cx)?;
            }
            cx.simulate_keystrokes(self.handle.into(), "enter");
            self.preview(cx)?;
            self.check(Change::Original, cx)
        }

        fn apply_and_undo(
            &self,
            change: Change,
            names: [&str; 3],
            cx: &mut VisualTestAppContext,
        ) -> Result<()> {
            let [applied, inverse, undone] = names;
            self.dismiss("cmd-enter", change, cx)?;
            self.capture(applied, cx)?;
            cx.dispatch_action(self.handle.into(), UndoRefactoring);
            self.preview(cx)?;
            self.check(change, cx)?;
            self.capture(inverse, cx)?;
            self.dismiss("cmd-enter", Change::Original, cx)?;
            self.capture(undone, cx)?;
            Ok(())
        }

        fn review_tests(&self, cx: &mut VisualTestAppContext) -> Result<()> {
            self.wait_for(
                "two callers in separate Maven test roots",
                |workspace, _, cx| {
                    let Some(count) = preview_test_count(workspace, cx) else {
                        return Ok(false);
                    };
                    ensure!(count == 2, "Expected two test callers, got {count}");
                    Ok(preview_ready(workspace, cx))
                },
                cx,
            )
        }

        fn review_changes(&self, cx: &mut VisualTestAppContext) -> Result<()> {
            let project = cx.read(|cx| self.workspace.read(cx).project().clone());
            let caller = project.update(cx, |project, cx| {
                project.open_local_buffer(self.root.join(APPLICATION), cx)
            });
            cx.background_executor.allow_parking();
            let caller = cx.foreground_executor.block_test(caller);
            cx.background_executor.forbid_parking();
            let caller = caller?;
            cx.run_until_parked();
            self.rename(false, Some("01-rename"), cx)?;
            self.review_tests(cx)?;
            self.capture("02-changes", cx)?;
            cx.simulate_keystrokes(self.handle.into(), "tab end");
            self.capture("03-tests", cx)?;
            cx.simulate_keystrokes(self.handle.into(), "enter");
            self.capture("04-test-details", cx)?;
            if self.output.ends_with("short") {
                cx.simulate_keystrokes(self.handle.into(), "shift-tab space");
                self.capture("04a-warnings", cx)?;
                cx.simulate_keystrokes(self.handle.into(), "down up space tab");
            }
            caller.update(cx, |buffer, cx| {
                buffer.edit([(0..0, " ")], None, cx);
                buffer.finalize_last_transaction();
                buffer.undo(cx).context("Expected an edit in the caller")
            })?;
            self.wait_for(
                "invalidated preview after editing a caller",
                |workspace, _, cx| Ok(stale_preview(workspace, cx)),
                cx,
            )?;
            cx.simulate_keystrokes(self.handle.into(), "cmd-enter");
            cx.run_until_parked();
            ensure!(
                cx.read(|cx| stale_preview(self.workspace.read(cx), cx)),
                "Secondary confirmation bypassed the stale preview"
            );
            self.check(Change::Original, cx)?;
            self.capture("05-stale", cx)?;
            cx.simulate_keystrokes(self.handle.into(), "enter");
            self.review_tests(cx)?;
            self.check(Change::Original, cx)?;
            self.capture("06-refreshed", cx)?;
            self.apply_and_undo(Change::Method, ["07-saved", "08-inverse", "09-undone"], cx)?;
            self.select(15, 17..17, cx)?;
            cx.simulate_keystrokes(self.handle.into(), "cmd-f6");
            self.wait_for(
                "Change Signature from the default keymap",
                |workspace, _, cx| Ok(form_ready(workspace, cx)),
                cx,
            )?;
            self.capture("10-signature", cx)?;
            cx.simulate_keystrokes(self.handle.into(), "alt-insert");
            cx.simulate_input(self.handle.into(), "boolean");
            cx.simulate_keystrokes(self.handle.into(), "tab");
            cx.simulate_input(self.handle.into(), "verbose");
            cx.simulate_keystrokes(self.handle.into(), "tab enter");
            ensure!(
                cx.read(|cx| form_ready(self.workspace.read(cx), cx)),
                "Empty default value must keep the parameter form open"
            );
            self.capture("11-missing-value", cx)?;
            cx.simulate_input(self.handle.into(), "false");
            self.capture("12-parameter", cx)?;
            cx.simulate_keystrokes(self.handle.into(), "enter");
            self.review_tests(cx)?;
            self.capture("13-call-sites", cx)?;
            self.dismiss("escape", Change::Original, cx)
        }

        fn run(&self, cx: &mut VisualTestAppContext) -> Result<()> {
            self.wait_for(
                "JDT document sync and Maven import",
                |workspace, _, cx| {
                    let project = workspace.project().read(cx);
                    let tree = project
                        .find_project_path(self.root.join(SERVICE), cx)
                        .context("Missing MyService")?
                        .worktree_id;
                    let Some(java) = project.java_project(tree) else {
                        return Ok(false);
                    };
                    match java.status() {
                        JavaImportStatus::Loading => return Ok(false),
                        JavaImportStatus::Ready => {}
                        other => anyhow::bail!("Java import failed: {other:?}"),
                    }
                    let store = project.lsp_store().read(cx);
                    Ok(store
                        .relevant_server_ids_for_capability_check(&self.buffer, cx)
                        .into_iter()
                        .any(|id| {
                            store
                                .current_document_version(self.buffer.read(cx), id)
                                .is_some()
                        }))
                },
                cx,
            )?;
            if std::env::var_os("LUMA_JAVA_REFACTOR_CAPTURE").is_some() {
                return self.review_changes(cx);
            }
            self.rename(false, Some("01-rename-input"), cx)?;
            let first = self.capture("02-preview", cx)?;
            if self.output.ends_with("compact") {
                cx.simulate_keystrokes(self.handle.into(), "tab");
                ensure!(
                    first != self.capture("02a-impact", cx)?,
                    "Tab did not open the impact tree"
                );
                cx.simulate_keystrokes(self.handle.into(), "tab");
            }
            cx.simulate_keystrokes(self.handle.into(), "right");
            ensure!(
                first != self.capture("03-next-file", cx)?,
                "Right did not change the preview"
            );
            self.dismiss("escape", Change::Original, cx)?;
            self.capture("04-cancelled", cx)?;
            self.rename(false, None, cx)?;
            self.capture("05-confirm", cx)?;
            self.apply_and_undo(
                Change::Method,
                ["06-applied", "07-undo-preview", "08-undone"],
                cx,
            )?;

            self.select(15, 15..22, cx)?;
            cx.dispatch_action(self.handle.into(), Refactor);
            self.wait_for(
                "Java refactoring menu",
                |workspace, _, cx| Ok(menu_ready(workspace, cx)),
                cx,
            )?;
            self.capture("09-refactor", cx)?;
            cx.simulate_keystrokes(self.handle.into(), "down enter");
            self.preview(cx)?;
            self.capture("10-make-static", cx)?;
            self.dismiss("escape", Change::Original, cx)?;

            self.select(15, 15..22, cx)?;
            cx.dispatch_action(self.handle.into(), Refactor);
            self.wait_for(
                "Signature action",
                |workspace, _, cx| Ok(menu_ready(workspace, cx)),
                cx,
            )?;
            cx.simulate_keystrokes(self.handle.into(), "enter");
            self.wait_for(
                "Signature form",
                |workspace, _, cx| Ok(form_ready(workspace, cx)),
                cx,
            )?;
            self.capture("10a-signature", cx)?;
            cx.simulate_keystrokes(self.handle.into(), "alt-insert");
            cx.simulate_input(self.handle.into(), "boolean");
            cx.simulate_keystrokes(self.handle.into(), "tab");
            cx.simulate_input(self.handle.into(), "verbose");
            cx.simulate_keystrokes(self.handle.into(), "tab");
            cx.simulate_input(self.handle.into(), "false");
            self.capture("10b-parameter", cx)?;
            cx.dispatch_action(self.handle.into(), menu::Confirm);
            self.preview(cx)?;
            self.capture("10c-signature-preview", cx)?;
            self.dismiss("escape", Change::Original, cx)?;
            self.rename(true, None, cx)?;
            self.capture("11-class-preview", cx)?;
            cx.simulate_keystrokes(self.handle.into(), "right right");
            self.capture("11a-resource", cx)?;
            self.apply_and_undo(
                Change::Class,
                ["12-class-applied", "13-class-undo", "14-class-undone"],
                cx,
            )?;
            self.rename(true, None, cx)?;
            self.dismiss("cmd-enter", Change::Class, cx)?;
            cx.dispatch_action(self.handle.into(), ShowLocalHistory);
            self.wait_for(
                "Local history preview",
                |workspace, _, cx| editor::local_history::preview_ready(workspace, cx),
                cx,
            )?;
            self.capture("15-history", cx)?;
            cx.simulate_keystrokes(self.handle.into(), "tab tab");
            self.capture("16-history-diff", cx)?;
            cx.simulate_keystrokes(self.handle.into(), "r");
            self.wait_for(
                "Local history confirmation",
                |workspace, _, cx| editor::local_history::confirmation_ready(workspace, cx),
                cx,
            )?;
            self.check(Change::Class, cx)?;
            self.capture("17-history-confirm", cx)?;
            self.dismiss("cmd-enter", Change::Original, cx)?;
            self.capture("18-history-restored", cx)?;
            self.run_configuration(cx)
        }

        fn run_configuration(&self, cx: &mut VisualTestAppContext) -> Result<()> {
            // Load run controls after the import/rename fixture has settled so
            // discovering the task configuration cannot invalidate its previews.
            let workspace = &self.workspace;
            let handle = self.handle;
            cx.update(tasks_ui::init);
            cx.update(debugger_ui::init);
            cx.update(dap_adapters::init);
            let mut context = handle.update(cx, |_, window, cx| window.to_async(cx))?;
            cx.background_executor.allow_parking();
            let panel = cx.foreground_executor.block_test(
                debugger_ui::debugger_panel::DebugPanel::load(workspace.downgrade(), &mut context),
            )?;
            cx.background_executor.forbid_parking();
            handle.update(cx, |_, window, cx| {
                workspace.update(cx, |workspace, cx| workspace.add_panel(panel, window, cx));
            })?;
            let inventory = cx
                .read(|cx| {
                    workspace
                        .read(cx)
                        .project()
                        .read(cx)
                        .task_store()
                        .read(cx)
                        .task_inventory()
                        .cloned()
                })
                .context("No local task inventory")?;
            inventory
                .update(cx, |inventory, _| {
                    inventory.update_file_based_tasks(
                        project::task_store::TaskSettingsLocation::Global(
                            &self.root.join("tasks.json"),
                        ),
                        Some(r#"[{"label":"Check reactor","command":"echo","args":["reactor"]}]"#),
                    )
                })
                .map_err(|_| anyhow::anyhow!("Failed to load the isolated task"))?;
            cx.run_until_parked();
            cx.dispatch_action(self.handle.into(), debugger_ui::SelectRunConfiguration);
            self.wait_for(
                "Run configuration list",
                |workspace, _, cx| Ok(debugger_ui::run_configuration_ready(workspace, cx)),
                cx,
            )?;
            self.capture("19-run-configurations", cx)?;
            cx.simulate_keystrokes(self.handle.into(), "down");
            self.dismiss("enter", Change::Original, cx)?;
            self.capture("20-pinned", cx)?;
            ensure!(
                cx.read(|cx| self.workspace.read(cx).running_task(cx).is_none()),
                "Choosing a configuration must not launch it"
            );
            debugger_ui::step_replay::run(
                &self.workspace,
                self.handle.into(),
                &self.root.join(
                    "library/src/test/java/com/example/multimodule/service/MyServiceTest.java",
                ),
                cx,
                |name, cx| self.capture(name, cx).map(|_| ()),
            )
        }
    }

    pub(super) fn preview(
        root: &Path,
        output: &Path,
        app_state: Arc<AppState>,
        cx: &mut VisualTestAppContext,
    ) -> Result<()> {
        let original = INPUTS
            .into_iter()
            .map(|name| fs::read_to_string(root.join(name)).map(|text| (name, text)))
            .collect::<std::io::Result<_>>()?;
        let theme = if output.ends_with("dark") {
            "Luma Dark"
        } else {
            "Luma Light"
        };
        let settings = json!({
            "theme": theme,
            "ui_language": if ui::is_chinese() {"zh-CN"} else {"en"},
            "code_quality": {"automatic": false},
            "maven": {"auto_import": false, "offline": true},
        });
        cx.update_global::<settings::SettingsStore, _>(|store, cx| {
            store.set_user_settings(&settings.to_string(), cx).result()
        })?;
        cx.update(|cx| -> Result<()> {
            use theme::ActiveTheme as _;
            let registry = theme::ThemeRegistry::global(cx);
            theme_settings::load_user_theme(
                &registry,
                include_bytes!("../../../assets/themes/luma/luma.json"),
            )?;
            theme::GlobalTheme::update_theme(cx, registry.get(theme)?);
            app_state.languages.set_theme(cx.theme().clone());
            Ok(())
        })?;
        app_state.languages.add(Arc::new(Language::new(
            LanguageConfig {
                name: "Java".into(),
                matcher: Arc::new(LanguageMatcher {
                    path_suffixes: vec!["java".into()],
                    ..Default::default()
                }),
                ..Default::default()
            },
            None,
        )));
        let _servers = app_state
            .languages
            .register_fake_lsp("Java", adapter(root)?);
        let project = create_project_with_worktree(root, &app_state, cx)?;
        let path = cx.update(|cx| -> Result<_> {
            cx.clear_key_bindings();
            for path in [
                settings::DEFAULT_KEYMAP_PATH,
                settings::SPECIFIC_OVERRIDES_KEYMAP_PATH,
            ] {
                let mut bindings =
                    settings::KeymapFile::load_asset_allow_partial_failure(path, cx)?;
                for binding in &mut bindings {
                    binding.set_meta(settings::KeybindSource::Default.meta());
                }
                cx.bind_keys(bindings);
            }
            trusted_worktrees::init(Default::default(), cx);
            let store = project.read(cx).worktree_store();
            trusted_worktrees::track_worktree_trust(store.clone(), None, None, None, cx);
            let path = project
                .read(cx)
                .find_project_path(root.join(SERVICE), cx)
                .context("Missing reactor worktree")?;
            let trust = TrustedWorktrees::try_get_global(cx).context("Missing worktree trust")?;
            trust.update(cx, |trust, cx| {
                trust.trust(
                    &store,
                    [PathTrust::Worktree(path.worktree_id)]
                        .into_iter()
                        .collect(),
                    cx,
                )
            });
            Ok(path)
        })?;
        let handle = open_visual_window(
            cx,
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds {
                    origin: point(px(0.), px(0.)),
                    size: if output.ends_with("short") {
                        size(px(465.), px(450.))
                    } else if output.ends_with("compact") {
                        size(px(730.), px(610.))
                    } else {
                        size(px(1280.), px(830.))
                    },
                })),
                focus: false,
                show: false,
                ..Default::default()
            },
            move |window, cx| {
                let workspace = cx.new(|cx| Workspace::new(None, project, app_state, window, cx));
                cx.new(|cx| MultiWorkspace::new(workspace, window, cx))
            },
        )?;
        let workspace = handle.update(cx, |multi, _, _| multi.workspace().clone())?;
        let task = cx.update_window(handle.into(), |_, window, cx| {
            workspace.update(cx, |workspace, cx| {
                workspace.open_path(path, None, true, window, cx)
            })
        })?;
        cx.background_executor.allow_parking();
        let item = cx.foreground_executor.block_test(task);
        cx.background_executor.forbid_parking();
        let editor = item?
            .downcast::<Editor>()
            .context("Expected a MyService editor")?;
        let buffer = cx
            .read(|cx| editor.read(cx).active_buffer(cx))
            .context("Missing MyService buffer")?;
        let scene = Scene {
            root,
            output,
            original,
            handle,
            workspace,
            editor,
            buffer,
        };
        let result = scene.run(cx);
        cx.update_window(handle.into(), |_, window, _| window.remove_window())?;
        cx.run_until_parked();
        result
    }
}

#[cfg(target_os = "macos")]
fn run_native_runtime_preview(
    project_path: &Path,
    output: &Path,
    app_state: Arc<AppState>,
    cx: &mut VisualTestAppContext,
) -> Result<()> {
    use agent_servers::NativeProvider;
    use agent_ui::{
        AgentPanel, AgentThreadSource, NewThreadChoice, ToggleNewThreadMenu, ToggleOptionsMenu,
    };
    use project::trusted_worktrees::{self, PathTrust, TrustedWorktrees};
    use theme::ActiveTheme as _;
    let logged_out = std::env::var_os("LUMA_NATIVE_SIGNED_OUT").is_some();
    let details = std::env::var_os("LUMA_NATIVE_DETAILS").is_some();
    let gallery = std::env::var_os("LUMA_NATIVE_GALLERY").is_some();
    let light = std::env::var_os("LUMA_NATIVE_LIGHT").is_some();
    let selected_theme = (light || std::env::var_os("LUMA_NATIVE_DARK").is_some())
        .then_some(if light { "Luma Light" } else { "Luma Dark" });
    if let Some(name) = selected_theme {
        cx.update_global::<settings::SettingsStore, _>(|store, cx| {
            store
                .set_user_settings(&serde_json::json!({"theme":name}).to_string(), cx)
                .result()
        })?;
        cx.update(|cx| -> Result<()> {
            let registry = theme::ThemeRegistry::global(cx);
            theme_settings::load_user_theme(
                &registry,
                include_bytes!("../../../assets/themes/luma/luma.json"),
            )?;
            theme::GlobalTheme::update_theme(cx, registry.get(name)?);
            Ok(())
        })?;
    }
    let replay = std::env::var("LUMA_NATIVE_REPLAY").ok();
    let native_provider = match replay.as_deref().and_then(|case| case.split_once('-')) {
        Some(("acp" | "ide", "420")) => None,
        Some(("claude", _)) => {
            NativeProvider::use_claude_fixture(
                std::env::current_exe()?,
                vec!["--claude-fixture".into(), std::env::var("HOME")?],
            )?;
            Some(NativeProvider::Claude)
        }
        Some(("opencode", display)) => {
            NativeProvider::use_opencode_fixture(
                std::env::current_exe()?,
                vec![
                    "--opencode-fixture".into(),
                    std::env::var("HOME")?,
                    display.to_owned(),
                ],
            )?;
            Some(NativeProvider::OpenCode)
        }
        _ => Some(NativeProvider::Codex),
    };
    let acp_executable = if native_provider.is_none() {
        let home = std::env::var("HOME")?;
        anyhow::ensure!(
            paths::config_dir().starts_with(&home),
            "expected isolated ACP settings"
        );
        std::fs::create_dir_all(paths::config_dir())?;
        Some((std::env::current_exe()?, home))
    } else {
        None
    };
    let ide = replay.as_deref() == Some("ide-420");
    let root = if ide {
        agent_replay::ide::configure(output, &app_state, cx)?;
        output.join("orders")
    } else if replay.as_deref() == Some("wide-native") {
        project_path.join("orders-native")
    } else if logged_out {
        project_path.join("signed-out")
    } else if replay.is_some() {
        project_path.join("orders")
    } else if gallery {
        project_path.join("gallery")
    } else if details {
        project_path.join("inspector")
    } else {
        project_path.to_owned()
    };
    std::fs::create_dir_all(output)?;
    std::fs::create_dir_all(&root)?;
    if !ide && native_provider != Some(NativeProvider::Codex) {
        std::fs::File::create_new(root.join("Order.java"))?;
        std::fs::File::create_new(root.join("pom.xml"))?;
    }
    if replay.is_some() && !ide {
        for file in ["OrderService.java", "OrderServiceTest.java"] {
            let mut marker = std::fs::File::create_new(root.join(file))?;
            if replay.as_deref() == Some("group-2")
                || native_provider != Some(NativeProvider::Codex)
            {
                use std::io::Write as _;
                let (line, text) = if file == "OrderService.java" {
                    (12, "return empty ? ZERO : amount;")
                } else {
                    (21, "assertEquals(ZERO, total);")
                };
                writeln!(marker, "{}{text}", "\n".repeat(line - 1))?;
            }
        }
        if replay
            .as_deref()
            .is_some_and(|name| name.starts_with("mixed-"))
        {
            std::fs::File::create_new(root.join(".message-phase"))?;
        }
    }
    if replay
        .as_deref()
        .is_some_and(|name| name.starts_with("motion-"))
    {
        std::fs::File::create_new(root.join(".message-phase"))?;
        std::fs::File::create_new(root.join(".motion"))?;
    }
    if replay.as_deref() == Some("layout-420-luma") {
        std::fs::write(
            root.join("orders.txt"),
            "An empty order has no items.\nReturn zero for the total.\n",
        )?;
    }
    let project = create_project_with_worktree(&root, &app_state, cx)?;
    cx.update(|cx| -> Result<()> {
        trusted_worktrees::init(Default::default(), cx);
        let store = project.read(cx).worktree_store();
        trusted_worktrees::track_worktree_trust(store.clone(), None, None, None, cx);
        let id = project
            .read(cx)
            .visible_worktrees(cx)
            .next()
            .context("fixture worktree")?
            .read(cx)
            .id();
        let trusted = TrustedWorktrees::try_get_global(cx).context("test trust store")?;
        trusted.update(cx, |trusted, cx| {
            trusted.trust(&store, [PathTrust::Worktree(id)].into_iter().collect(), cx)
        });
        Ok(())
    })?;
    // Leave real space between the centered message column and the scroll track.
    let width = if ide {
        1300.
    } else if replay
        .as_deref()
        .is_some_and(|case| case.starts_with("wide-"))
    {
        1440.
    } else if replay
        .as_deref()
        .is_some_and(|case| case.ends_with("-960-light"))
    {
        1720.
    } else if gallery {
        1740.
    } else {
        1100.
    };
    let handle = open_visual_window(
        cx,
        WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(Bounds {
                origin: point(px(0.), px(0.)),
                size: size(px(width), px(820.)),
            })),
            focus: false,
            show: false,
            ..Default::default()
        },
        move |window, cx| {
            let workspace = cx.new(|cx| Workspace::new(None, project, app_state, window, cx));
            cx.new(|cx| MultiWorkspace::new(workspace, window, cx))
        },
    )?;
    let workspace = handle.update(cx, |multi, _, _| multi.workspace().clone())?;
    let sidebar = cx.update_window(handle.into(), |root, window, cx| {
        let multi = root
            .downcast::<MultiWorkspace>()
            .map_err(|_| anyhow::anyhow!("Expected workspace root"))?;
        Ok::<_, anyhow::Error>(cx.new(|cx| sidebar::Sidebar::new(multi, window, cx)))
    })??;
    handle.update(cx, |multi, _, cx| multi.register_sidebar(sidebar, cx))?;
    cx.update(|cx| {
        use gpui::UpdateGlobal as _;
        let zoom = replay
            .as_deref()
            .is_some_and(|case| case.ends_with("-320-zoom"));
        let reduced_motion =
            zoom || matches!(replay.as_deref(), Some("motion-reduced" | "meter-reduced"));
        if reduced_motion {
            cx.set_reduce_motion(true);
        }
        settings::SettingsStore::update_global(cx, |store, cx| {
            store.update_user_settings(cx, |content| {
                if replay.as_deref() == Some("legacy-420") {
                    content.workspace.use_system_prompts = Some(false);
                }
                if reduced_motion {
                    content.reduce_motion = Some(settings::ReduceMotionMode::On);
                }
                if zoom {
                    content.theme.ui_font_size = Some(19.0.into());
                    content.theme.agent_ui_font_size = Some(19.0.into());
                }
                if replay.is_some() {
                    content
                        .agent
                        .get_or_insert_default()
                        .set_flexible_size(false);
                }
                if gallery {
                    content
                        .agent
                        .get_or_insert_default()
                        .prompt_predictions
                        .get_or_insert_default()
                        .enabled = Some(true);
                }
                let server = |path, args| settings::CustomAgentServerSettings::Custom {
                    path,
                    args,
                    env: Default::default(),
                    default_mode: None,
                    default_config_options: Default::default(),
                    favorite_config_option_values: Default::default(),
                };
                let servers = content.agent_servers.get_or_insert_default();
                if let Some((path, gates)) = acp_executable {
                    for id in agent_replay::acp::SERVERS {
                        let mut args = vec!["--acp-fixture".into(), id.into(), gates.clone()];
                        if ide {
                            args.push("--ide-workbench".into());
                        }
                        servers.insert(id.into(), server(path.clone(), args));
                    }
                } else {
                    servers.insert(
                        "Codex ACP".into(),
                        server(PathBuf::from("/nonexistent/fixture-acp"), Vec::new()),
                    );
                }
            });
        });
    });
    if native_provider.is_none() {
        // A confirmed ACP model is persisted by reloading the settings file.
        // Keep the same isolated commands, theme and fixed dock width on disk.
        let file = std::fs::File::create_new(paths::settings_file())?;
        cx.read(|cx| {
            serde_json::to_writer(
                file,
                &cx.global::<settings::SettingsStore>().raw_user_settings(),
            )
        })?;
    }
    let panel = cx.update_window(handle.into(), |_, window, cx| {
        workspace.update(cx, |workspace, cx| {
            let panel = cx.new(|cx| AgentPanel::test_new(workspace, window, cx));
            if replay.as_deref() == Some("legacy-420") {
                panel.update(cx, |panel, cx| panel.test_retired_default(cx));
            }
            workspace.add_panel(panel.clone(), window, cx);
            workspace.set_agent_mode(true, window, cx);
            panel
        })
    })?;
    let capture = |name: &str, cx: &mut VisualTestAppContext| -> Result<()> {
        cx.run_until_parked();
        cx.advance_clock(Duration::from_millis(450));
        cx.update_window(handle.into(), |_, window, _| window.refresh())?;
        cx.run_until_parked();
        cx.capture_screenshot(handle.into())?
            .save(output.join(format!("{name}.png")))?;
        println!("Captured {name}");
        Ok(())
    };
    let settle = |cx: &mut VisualTestAppContext, ready: &dyn Fn(&App) -> bool| -> Result<()> {
        let deadline = std::time::Instant::now() + Duration::from_secs(15);
        loop {
            cx.run_until_parked();
            if cx.read(ready) {
                return Ok(());
            }
            anyhow::ensure!(std::time::Instant::now() < deadline, "fixture timed out");
            // The fixture is a real child process, independent of the GPUI clock.
            std::thread::yield_now();
        }
    };
    cx.run_until_parked();
    if !logged_out && replay.is_none() {
        for index in 0..2 {
            cx.update_window(handle.into(), |_, window, cx| {
                panel.update(cx, |panel, cx| {
                    panel.toggle_new_thread_menu(&ToggleNewThreadMenu, window, cx)
                });
            })?;
            cx.run_until_parked();
            if index == 0 {
                capture("menu", cx)?;
            }
        }
    }
    if replay.as_deref() == Some("legacy-420") {
        cx.update(ui_prompt::init);
        agent_replay::run("legacy-420", None, output, handle, workspace, panel, cx)?;
        cleanup_sidebar_test_window(handle, cx)?;
        cx.run_until_parked();
        agent_replay::measure_resources("after-window-close")?;
        println!("Replay finished");
        return Ok(());
    }
    if replay.as_deref() == Some("layout-420-en") {
        let paint_menu = |cx: &mut VisualTestAppContext| -> Result<()> {
            for _ in 0..3 {
                cx.update_window(handle.into(), |_, window, cx| {
                    window.simulate_next_frame(cx)
                })?;
                cx.run_until_parked();
            }
            Ok(())
        };
        cx.update_window(handle.into(), |_, window, cx| {
            panel.update(cx, |panel, cx| {
                panel.toggle_new_thread_menu(&ToggleNewThreadMenu, window, cx)
            })
        })?;
        paint_menu(cx)?;
        cx.dispatch_action(handle.into(), menu::SelectFirst);
        cx.dispatch_action(handle.into(), menu::SelectChild);
        paint_menu(cx)?;
        capture("select-interface", cx)?;
        cx.dispatch_action(handle.into(), menu::SelectFirst);
        cx.dispatch_action(handle.into(), menu::Confirm);
        cx.run_until_parked();
    } else if let Some(provider) = native_provider {
        cx.update_window(handle.into(), |_, window, cx| {
            workspace.update(cx, |workspace, cx| {
                NewThreadChoice::NativeRuntime(provider).open(
                    workspace,
                    AgentThreadSource::AgentPanel,
                    window,
                    cx,
                );
            })
        })?;
    }
    settle(cx, &|cx| {
        native_provider.is_none()
            || panel
                .read(cx)
                .active_conversation_view()
                .is_some_and(|view| !view.read(cx).is_loading())
    })?;
    if let Some(name) = selected_theme {
        anyhow::ensure!(
            cx.read(|cx| cx.theme().name.as_ref() == name),
            "fixture theme changed before capture"
        );
    }
    println!(
        "Active theme: {}",
        cx.read(|cx| cx.theme().name.to_string())
    );
    if let Some(case) = replay {
        agent_replay::run(&case, native_provider, output, handle, workspace, panel, cx)?;
        cleanup_sidebar_test_window(handle, cx)?;
        cx.run_until_parked();
        agent_replay::measure_resources("after-window-close")?;
        println!("Replay finished");
        return Ok(());
    }
    if logged_out {
        capture("sign-in", cx)?;
        return cleanup_sidebar_test_window(handle, cx);
    }
    if std::env::var_os("LUMA_NATIVE_HISTORY").is_some() {
        cx.update_window(handle.into(), |_, window, cx| {
            workspace.update(cx, |workspace, cx| {
                workspace.set_agent_mode(false, window, cx);
                workspace.focus_panel::<AgentPanel>(window, cx);
            });
        })?;
        capture("classic-chat", cx)?;
        handle.update(cx, |multi, window, cx| multi.toggle_sidebar(window, cx))?;
        capture("classic-history", cx)?;
        handle.update(cx, |multi, window, cx| multi.toggle_sidebar(window, cx))?;
        capture("classic-back", cx)?;
        return cleanup_sidebar_test_window(handle, cx);
    }
    if gallery {
        cx.update(|cx| cx.set_global(client::LocalProxy::default()));
        let view = cx
            .read(|cx| panel.read(cx).active_thread_view(cx))
            .context("native draft")?;
        let thread = cx.read(|cx| view.read(cx).thread.clone());
        let click = |x, y, cx: &mut VisualTestAppContext| {
            cx.simulate_click(handle.into(), point(px(x), px(y)), Modifiers::none())
        };
        let image = acp_v2::ImageContent::new(visual_attachment()?, "image/png");
        let submitted = thread.update(cx, |thread, cx| {
            thread.set_provisional_title("识别图标".into(), cx);
            thread.send(
                vec![acp_v2::ContentBlock::Image(image), "这是什么图标？".into()],
                cx,
            )
        });
        settle(cx, &|cx| {
            thread.read(cx).status() == acp_thread::ThreadStatus::Idle
        })?;
        anyhow::ensure!(
            submitted
                .now_or_never()
                .context("first prompt not acknowledged")??
                .is_some()
        );
        cx.update_window(handle.into(), |_, window, cx| {
            view.update(cx, |view, cx| {
                view.message_editor.update(cx, |editor, cx| {
                    editor.set_text("请展示这张图片。", window, cx);
                })
            })
        })?;
        capture("ready-to-send", cx)?;
        let viewport = cx.read(|cx| view.read(cx).list_state.viewport_bounds());
        let center = f32::from(viewport.center().x);
        let left = f32::from(viewport.left());
        click(center + 349., 777., cx);
        settle(cx, &|cx| {
            thread.read(cx).entries().len() >= 4
                && thread.read(cx).status() == acp_thread::ThreadStatus::Idle
        })?;
        settle(cx, &|cx| {
            view.read(cx).message_editor.read(cx).prediction().is_some()
        })
        .context("Codex prediction did not appear")?;
        capture("second-turn", cx)?;
        let editor = cx.read(|cx| view.read(cx).message_editor.clone());
        cx.update_window(handle.into(), |_, window, cx| {
            window.focus(&editor.focus_handle(cx), cx);
        })?;
        cx.run_until_parked();
        cx.dispatch_action(handle.into(), editor::actions::Tab);
        cx.run_until_parked();
        anyhow::ensure!(
            cx.read(|cx| {
                editor.read(cx).text(cx) == "再看看这个图标在深色背景下的效果。"
                    && thread.read(cx).status() == acp_thread::ThreadStatus::Idle
                    && thread
                        .read(cx)
                        .entries()
                        .iter()
                        .filter(|entry| entry.user_message().is_some())
                        .count()
                        == 2
            }),
            "Tab must only insert the suggestion"
        );
        capture("prediction-accepted", cx)?;
        cx.update_window(handle.into(), |_, window, cx| {
            editor.update(cx, |editor, cx| editor.set_text("", window, cx));
        })?;
        cx.run_until_parked();
        click(center + 332., 128., cx);
        capture("user-image", cx)?;
        anyhow::ensure!(
            cx.read(|cx| workspace
                .read(cx)
                .active_modal::<workspace::ImageInspector>(cx)
                .is_some()),
            "user preview missing"
        );
        cx.simulate_keystrokes(handle.into(), "escape");
        click(center - 276., 510., cx);
        capture("assistant-image", cx)?;
        anyhow::ensure!(
            cx.read(|cx| workspace
                .read(cx)
                .active_modal::<workspace::ImageInspector>(cx)
                .is_some()),
            "assistant preview missing"
        );
        cx.simulate_keystrokes(handle.into(), "escape");
        click(center - 242., 777., cx);
        capture("permissions", cx)?;
        click(655., 220., cx);
        click(left + 116., 58., cx);
        capture("title-menu", cx)?;
        click(655., 220., cx);
        cx.simulate_mouse_down(
            handle.into(),
            point(px(108.), px(168.)),
            gpui::MouseButton::Right,
            Modifiers::none(),
        );
        cx.simulate_mouse_up(
            handle.into(),
            point(px(108.), px(168.)),
            gpui::MouseButton::Right,
            Modifiers::none(),
        );
        capture("thread-menu", cx)?;
        cx.simulate_mouse_move(
            handle.into(),
            point(px(205.), px(253.)),
            None,
            Modifiers::none(),
        );
        cx.advance_clock(Duration::from_millis(600));
        capture("copy-menu", cx)?;
        let original = cx
            .read(|cx| panel.read(cx).active_thread_id(cx))
            .context("missing thread id")?;
        let dirs = cx.read(|cx| thread.read(cx).work_dirs().cloned());
        click(655., 220., cx);
        cx.update_window(handle.into(), |_, window, cx| {
            panel.update(cx, |panel, cx| {
                panel.test_close_external_thread(original, window, cx)
            })
        })?;
        settle(cx, &|cx| {
            panel
                .read(cx)
                .conversation_view_for_id(&original, cx)
                .is_none()
        })
        .context("closing history fixture")?;
        cx.update_window(handle.into(), |_, window, cx| {
            panel.update(cx, |panel, cx| {
                panel.load_agent_thread(
                    agent_ui::Agent::NativeRuntime(NativeProvider::Codex),
                    original,
                    dirs,
                    None,
                    true,
                    AgentThreadSource::Sidebar,
                    window,
                    cx,
                );
            })
        })?;
        settle(cx, &|cx| {
            panel
                .read(cx)
                .active_agent_thread(cx)
                .is_some_and(|current| {
                    current != thread
                        && current
                            .read(cx)
                            .entries()
                            .first()
                            .and_then(|entry| entry.user_message())
                            .is_some_and(|user| {
                                user.content.blocks().any(|block| block.image().is_some())
                            })
                })
        })
        .context("recover image history")?;
        capture("reopened", cx)?;
        click(center + 332., 128., cx);
        capture("restored-image", cx)?;
        anyhow::ensure!(
            cx.read(|cx| workspace
                .read(cx)
                .active_modal::<workspace::ImageInspector>(cx)
                .is_some()),
            "restored image did not open"
        );
        cx.simulate_keystrokes(handle.into(), "escape");
        let restored = cx
            .read(|cx| panel.read(cx).active_thread_view(cx))
            .context("reopened native view")?;
        let restored_thread = cx.read(|cx| restored.read(cx).thread.clone());
        anyhow::ensure!(cx.read(|cx| {
            restored
                .read(cx)
                .message_editor
                .read(cx)
                .prediction()
                .is_none()
        }));
        let provider =
            Arc::new(language_model::fake_provider::FakeLanguageModelProvider::default());
        let model = provider.model("fake");
        cx.update(|cx| {
            use gpui::UpdateGlobal as _;
            language_model::LanguageModelRegistry::global(cx).update(cx, |registry, cx| {
                registry.register_provider(provider.clone(), cx);
            });
            settings::SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |content| {
                    content.agent.get_or_insert_default().prompt_enhancer_model =
                        Some(settings::LanguageModelSelection {
                            provider: settings::LanguageModelProviderSetting("fake".into()),
                            model: "fake".into(),
                            enable_thinking: false,
                            effort: None,
                            speed: None,
                        });
                });
            });
        });
        let editor = cx.read(|cx| restored.read(cx).message_editor.clone());
        cx.update_window(handle.into(), |_, window, cx| {
            editor.update(cx, |editor, cx| {
                editor.set_text("分析图片加载失败", window, cx)
            });
        })?;
        capture("before-enhancement", cx)?;
        click(center - 290., 777., cx);
        settle(cx, &|_| {
            !provider.pending_completions_for(&model).is_empty()
        })
        .context("enhancement request")?;
        let replacement = "分析图片加载失败的原因，说明触发条件和验证方法。";
        provider.send_last_text(
            &model,
            serde_json::json!({"prompt":replacement}).to_string(),
        );
        provider.send_last_event(
            &model,
            language_model::LanguageModelCompletionEvent::Stop(language_model::StopReason::EndTurn),
        );
        provider.end_last(&model);
        settle(cx, &|cx| editor.read(cx).text(cx) == replacement)
            .context("enhancement applied to the reopened composer")?;
        capture("enhanced", cx)?;
        let requests = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        cx.update(|cx| {
            let requests = requests.clone();
            let client = http_client::FakeHttpClient::create(move |request| {
                let requests = requests.clone();
                async move {
                    let response = http_client::Response::builder();
                    if request.uri().host() != Some("192.0.2.1") {
                        return Ok(response
                            .status(404)
                            .body(http_client::AsyncBody::default())?);
                    }
                    requests.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    Ok(match request.uri().path() {
                        "/icon.png" => {
                            use base64::Engine as _;
                            response.status(200).body(
                                base64::engine::general_purpose::STANDARD
                                    .decode(visual_attachment()?)?
                                    .into(),
                            )?
                        }
                        "/text.jpg" => response.status(200).body("plain text".into())?,
                        _ => response.status(404).body("not found".into())?,
                    })
                }
            });
            let proxy = http_client::Url::parse("http://127.0.0.1:8080").expect("test proxy");
            cx.set_global(client::LocalProxy {
                http: Some(proxy.clone()),
                https: Some(proxy.clone()),
            });
            cx.set_http_client(Arc::new(http_client::HttpClientWithProxy::new_url(
                client,
                Some(proxy),
            )));
        });
        for (label, message) in [("refused", "查看图片"), ("reply-images", "请展示图片。")]
        {
            cx.update_window(handle.into(), |_, window, cx| {
                restored.update(cx, |view, cx| {
                    view.message_editor
                        .update(cx, |editor, cx| editor.set_text(message, window, cx));
                    view.send(window, cx);
                })
            })?;
            settle(cx, &|cx| {
                let current = restored_thread.read(cx);
                current.status() == acp_thread::ThreadStatus::Idle
                    && if label == "refused" {
                        current.had_error()
                    } else {
                        requests.load(std::sync::atomic::Ordering::SeqCst) >= 3
                    }
            })?;
            capture(label, cx)?;
            anyhow::ensure!(
                cx.read(
                    |cx| panel.read(cx).active_agent_thread(cx) == Some(restored_thread.clone())
                )
            );
        }
        anyhow::ensure!(requests.load(std::sync::atomic::Ordering::SeqCst) == 3);
        anyhow::ensure!(
            cx.read(|cx| restored_thread.read(cx).notices().is_empty()),
            "tool inspection leaked into the notice bar"
        );
        let viewport = cx.read(|cx| restored.read(cx).list_state.viewport_bounds());
        anyhow::ensure!(
            (viewport.right() - px(width)).abs() <= px(8.),
            "unexpected scroll edge {viewport:?}"
        );
        cx.simulate_mouse_move(
            handle.into(),
            point(viewport.right() - px(3.), px(360.)),
            None,
            Modifiers::none(),
        );
        capture("wide-transcript", cx)?;
        click(center - 308., 350., cx);
        capture("image-inspections", cx)?;
        return cleanup_sidebar_test_window(handle, cx);
    }
    if details {
        let click = |x, y, cx: &mut VisualTestAppContext| {
            cx.simulate_click(handle.into(), point(px(x), px(y)), Modifiers::none());
            cx.run_until_parked();
        };
        let hover = |x, y, cx: &mut VisualTestAppContext| {
            cx.simulate_mouse_move(handle.into(), point(px(x), px(y)), None, Modifiers::none());
            cx.advance_clock(Duration::from_millis(600));
        };
        let view = cx
            .read(|cx| panel.read(cx).active_thread_view(cx))
            .context("native draft")?;
        let thread = cx.read(|cx| view.read(cx).thread.clone());
        // Submissions and response streaming use the real connection. The isolated
        // server deliberately withholds turn/completed on this path.
        thread.update(cx, |thread, cx| {
            thread.set_provisional_title("检查图片格式和尺寸".into(), cx)
        });
        let data = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";
        let image = acp_v2::ImageContent::new(data, "image/png");
        let submission = thread.update(cx, |thread, cx| {
            thread.send(
                vec![acp_v2::ContentBlock::Image(image), "检查这张图片。".into()],
                cx,
            )
        });
        settle(cx, &|cx| {
            thread.read(cx).turn_progress() == Some(acp_thread::TurnProgress::RunningHook)
        })?;
        capture("finalizing", cx)?;
        cx.advance_clock(Duration::from_secs(3));
        settle(cx, &|cx| {
            thread.read(cx).status() == acp_thread::ThreadStatus::Idle
        })?;
        anyhow::ensure!(
            submission
                .now_or_never()
                .context("missing completion")??
                .is_some()
        );
        capture("idle", cx)?;
        hover(90., 136., cx);
        capture("project-actions", cx)?;
        cx.simulate_mouse_down(
            handle.into(),
            point(px(126.), px(136.)),
            gpui::MouseButton::Right,
            Modifiers::none(),
        );
        cx.simulate_mouse_up(
            handle.into(),
            point(px(126.), px(136.)),
            gpui::MouseButton::Right,
            Modifiers::none(),
        );
        capture("project-context", cx)?;
        click(410., 195., cx);
        hover(90., 136., cx);
        click(187., 136., cx);
        capture("project-menu", cx)?;
        click(410., 195., cx);
        cx.simulate_mouse_down(
            handle.into(),
            point(px(140.), px(165.)),
            gpui::MouseButton::Right,
            Modifiers::none(),
        );
        cx.simulate_mouse_up(
            handle.into(),
            point(px(140.), px(165.)),
            gpui::MouseButton::Right,
            Modifiers::none(),
        );
        hover(221., 245., cx);
        capture("close-hint", cx)?;
        click(410., 195., cx);
        click(1040., 58., cx);
        capture("overview", cx)?;
        click(919., 58., cx);
        capture("context", cx)?;
        click(822., 99., cx);
        capture("resources", cx)?;
        click(855., 58., cx);
        capture("usage", cx)?;
        click(823., 380., cx);
        capture("breakdown", cx)?;
        click(1000., 681., cx);
        capture("quota-used", cx)?;
        let drag = |x, y| point(px(x), px(y));
        hover(746., 420., cx);
        capture("divider", cx)?;
        cx.simulate_mouse_down(
            handle.into(),
            drag(746., 420.),
            gpui::MouseButton::Left,
            Modifiers::none(),
        );
        // Metal windows have no display link in the offscreen test. Paint
        // between drag samples so each event sees the new hitboxes.
        cx.capture_screenshot(handle.into())?;
        for x in [735., 720., 696.] {
            cx.simulate_mouse_move(
                handle.into(),
                drag(x, 420.),
                gpui::MouseButton::Left,
                Modifiers::none(),
            );
            cx.run_until_parked();
            anyhow::ensure!(
                cx.read(|cx| cx.has_active_drag()),
                "session divider did not capture the drag at x={x}"
            );
            cx.capture_screenshot(handle.into())?;
        }
        cx.simulate_mouse_up(
            handle.into(),
            drag(696., 420.),
            gpui::MouseButton::Left,
            Modifiers::none(),
        );
        capture("resized", cx)?;
        click(779., 58., cx);
        capture("summary-wide", cx)?;
        click(1040., 58., cx);
        click(924., 778., cx);
        cx.simulate_keystrokes(handle.into(), "down");
        hover(750., 506., cx);
        capture("models", cx)?;
        click(620., 194., cx);
        cx.update_window(handle.into(), |_, window, cx| {
            if let Some(config) = view.read(cx).config_options_view.clone() {
                config.update(cx, |config, cx| {
                    config.toggle_category_picker(
                        acp_v2::SessionConfigOptionCategory::ThoughtLevel,
                        window,
                        cx,
                    )
                });
            }
        })?;
        cx.simulate_keystrokes(handle.into(), "down");
        hover(860., 700., cx);
        capture("reasoning", cx)?;
        click(620., 194., cx);
        let settings = open_visual_window(
            cx,
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds {
                    origin: point(px(0.), px(0.)),
                    size: size(px(900.), px(750.)),
                })),
                focus: false,
                show: false,
                ..Default::default()
            },
            move |window, cx| {
                cx.new(|cx| SettingsWindow::test_with_workspace(Some(handle), window, cx))
            },
        )?;
        let capture_settings = |name: &str, cx: &mut VisualTestAppContext| -> Result<()> {
            cx.run_until_parked();
            cx.advance_clock(Duration::from_millis(500));
            cx.update_window(settings.into(), |_, window, _| window.refresh())?;
            cx.run_until_parked();
            cx.capture_screenshot(settings.into())?
                .save(output.join(format!("{name}.png")))?;
            println!("Captured {name}");
            Ok(())
        };
        cx.simulate_mouse_move(
            settings.into(),
            point(px(93.), px(130.)),
            None,
            Modifiers::none(),
        );
        capture_settings("preferences", cx)?;
        cx.simulate_click(settings.into(), point(px(78.), px(515.)), Modifiers::none());
        capture_settings("ai", cx)?;
        for (path, label) in [
            ("native_runtimes", "runtimes"),
            ("agent_servers", "connections"),
            ("llm_providers", "assistance"),
        ] {
            anyhow::ensure!(
                settings.update(cx, |view, window, cx| view
                    .navigate_to_sub_page(path, window, cx))?,
                "settings page {path} was missing"
            );
            capture_settings(label, cx)?;
            if path == "native_runtimes" {
                cx.simulate_click(
                    settings.into(),
                    point(px(334.), px(333.)),
                    Modifiers::none(),
                );
                capture_settings("testing-connection", cx)?;
                for _ in 0..10 {
                    cx.run_until_parked();
                    std::thread::sleep(Duration::from_millis(80));
                }
                capture_settings("connection-result", cx)?;
            }
            cx.simulate_click(settings.into(), point(px(260.), px(36.)), Modifiers::none());
            cx.run_until_parked();
        }
        settings.update(cx, |_, window, _| window.remove_window())?;
        return cleanup_sidebar_test_window(handle, cx);
    }
    capture("controls", cx)?;
    cx.simulate_click(
        handle.into(),
        point(px(440.), px(466.)),
        Modifiers::default(),
    );
    capture("sandbox", cx)?;
    cx.simulate_mouse_move(
        handle.into(),
        point(px(800.), px(464.)),
        None,
        Modifiers::default(),
    );
    cx.advance_clock(Duration::from_millis(700));
    capture("sandbox-picker", cx)?;
    cx.simulate_click(
        handle.into(),
        point(px(630.), px(270.)),
        Modifiers::default(),
    );
    cx.simulate_click(handle.into(), point(px(1040.), px(58.)), Modifiers::none());
    capture("runtime-overview", cx)?;
    cx.simulate_click(handle.into(), point(px(920.), px(58.)), Modifiers::none());
    capture("runtime-info", cx)?;
    cx.simulate_click(handle.into(), point(px(1040.), px(58.)), Modifiers::none());
    cx.run_until_parked();
    let view = cx
        .read(|cx| panel.read(cx).active_thread_view(cx))
        .context("native session")?;
    let thread = cx.read(|cx| view.read(cx).thread.clone());
    cx.update_window(handle.into(), |_, window, cx| {
        view.update(cx, |view, cx| {
            view.message_editor.update(cx, |editor, cx| {
                editor.set_text("检查项目并补充测试。", window, cx)
            });
            view.send(window, cx);
        });
    })?;
    settle(cx, &|cx| thread.read(cx).entries().len() >= 3)?;
    cx.update_window(handle.into(), |_, window, cx| {
        view.update(cx, |view, cx| {
            view.add_to_queue(
                vec!["保留现有接口，优先覆盖边界条件。".into()],
                Vec::new(),
                window,
                cx,
            )
        });
    })?;
    capture("steering", cx)?;
    cx.update_window(handle.into(), |_, window, cx| {
        view.update(cx, |view, cx| {
            let id = view.message_queue.first_id().context("queued message")?;
            view.send_queued_message_now(id, window, cx);
            Ok::<_, anyhow::Error>(())
        })
    })??;
    settle(cx, &|cx| {
        thread
            .read(cx)
            .entries()
            .iter()
            .any(|entry| matches!(entry, acp_thread::AgentThreadEntry::Elicitation(_)))
    })?;
    anyhow::ensure!(cx.read(|cx| view.read(cx).message_queue.pending_steer().is_some()));
    capture("question", cx)?;
    cx.simulate_click(
        handle.into(),
        point(px(490.), px(503.)),
        Modifiers::default(),
    );
    cx.simulate_input(handle.into(), "compatibility");
    capture("custom-answer", cx)?;
    cx.dispatch_action(handle.into(), menu::Confirm);
    settle(cx, &|cx| {
        thread
            .read(cx)
            .pending_permission_requests()
            .next()
            .is_some()
            && view.read(cx).message_queue.is_empty()
    })?;
    capture("approval", cx)?;
    thread.update(cx, |thread, cx| {
        let id = thread
            .pending_permission_requests()
            .next()
            .context("permission request")?
            .id;
        thread.select_permission_option(id, "deny".into(), cx);
        Ok::<_, anyhow::Error>(())
    })?;
    settle(cx, &|cx| {
        thread.read(cx).status() == acp_thread::ThreadStatus::Idle
    })?;
    capture("submitted", cx)?;
    cx.run_until_parked();
    for index in 0..2 {
        cx.update_window(handle.into(), |_, window, cx| {
            panel.update(cx, |panel, cx| {
                panel.toggle_options_menu(&ToggleOptionsMenu, window, cx)
            });
        })?;
        cx.run_until_parked();
        if index == 0 {
            capture("actions", cx)?;
        }
    }
    cx.update_window(handle.into(), |_, window, cx| {
        let source = panel
            .read(cx)
            .active_conversation_view()
            .cloned()
            .context("native source thread")?;
        AgentPanel::test_handoff(
            &source,
            &workspace,
            NewThreadChoice::NativeRuntime(NativeProvider::Claude),
            window,
            cx,
        )
    })??;
    capture("handoff", cx)?;
    cleanup_sidebar_test_window(handle, cx)
}

/// A stub AgentServer for visual testing that returns a pre-programmed connection.
#[derive(Clone)]
#[cfg(target_os = "macos")]
struct StubAgentServer {
    connection: StubAgentConnection,
}

#[cfg(target_os = "macos")]
impl StubAgentServer {
    fn new(connection: StubAgentConnection) -> Self {
        Self { connection }
    }
}

#[cfg(target_os = "macos")]
impl AgentServer for StubAgentServer {
    fn logo(&self) -> ui::IconName {
        ui::IconName::LumaAssistant
    }

    fn agent_id(&self) -> AgentId {
        "Visual Test Agent".into()
    }

    fn connect(
        &self,
        _delegate: AgentServerDelegate,
        _project: Entity<Project>,
        _cx: &mut App,
    ) -> gpui::Task<gpui::Result<Rc<dyn AgentConnection>>> {
        gpui::Task::ready(Ok(Rc::new(self.connection.clone())))
    }

    fn into_any(self: Rc<Self>) -> Rc<dyn Any> {
        self
    }
}

#[cfg(all(target_os = "macos", feature = "visual-tests"))]
fn run_agent_thread_view_test(
    app_state: Arc<AppState>,
    cx: &mut VisualTestAppContext,
    update_baseline: bool,
) -> Result<TestResult> {
    use agent_ui::AgentPanel;

    // Create a temporary directory with the test image
    // Canonicalize to resolve symlinks (on macOS, /var -> /private/var)
    // Use keep() to prevent auto-cleanup - we'll clean up manually after stopping background tasks
    let temp_dir = tempfile::tempdir()?;
    let temp_path = temp_dir.keep();
    let canonical_temp = temp_path.canonicalize()?;
    let project_path = canonical_temp.join("project");
    std::fs::create_dir_all(&project_path)?;
    let image_path = project_path.join("test-image.png");
    std::fs::write(&image_path, EMBEDDED_TEST_IMAGE)?;

    // Create a project with the test image
    let project = cx.update(|cx| {
        project::Project::local(
            app_state.client.clone(),
            app_state.managed_resources.clone(),
            app_state.user_store.clone(),
            app_state.languages.clone(),
            app_state.fs.clone(),
            None,
            project::LocalProjectFlags {
                init_worktree_trust: false,
                ..Default::default()
            },
            cx,
        )
    });

    // Add the test directory as a worktree
    let add_worktree_task = project.update(cx, |project, cx| {
        project.find_or_create_worktree(&project_path, true, cx)
    });

    cx.background_executor.allow_parking();
    let (worktree, _) = cx
        .foreground_executor
        .block_test(add_worktree_task)
        .context("Failed to add worktree")?;
    cx.background_executor.forbid_parking();

    cx.run_until_parked();

    let worktree_name = cx.read(|cx| worktree.read(cx).root_name_str().to_string());

    // Exercise the same ACP content boundary as a runtime read without granting the
    // fixture any tool or filesystem access beyond its temporary worktree.
    use base64::Engine as _;
    let pixels = std::fs::read(&image_path)?;
    let dimensions = image::load_from_memory(&pixels)?;
    anyhow::ensure!(dimensions.width() > 0 && dimensions.height() > 0);
    let encoded = base64::prelude::BASE64_STANDARD.encode(pixels);
    let image = acp_v2::ImageContent::new(encoded, "image/png");
    let tool_content = vec![acp_v2::ToolCallContent::Content(Box::new(
        acp_v2::Content::new(acp_v2::ContentBlock::Image(image)),
    ))];
    let tool_locations = vec![acp_v2::ToolCallLocation::new(image_path)];
    let connection = StubAgentConnection::new();
    let tool_call = acp_v2::ToolCallUpdate::new("read_file")
        .title(format!("Read file `{}/test-image.png`", worktree_name))
        .kind(acp_v2::ToolKind::Read)
        .status(acp_v2::ToolCallStatus::Completed)
        .locations(tool_locations)
        .content(tool_content);
    connection
        .set_next_prompt_action(move |thread, cx| thread.upsert_local_tool_call(tool_call, cx));

    let stub_agent: Rc<dyn AgentServer> = Rc::new(StubAgentServer::new(connection));

    // Create a window sized for the agent panel
    let window_size = size(px(500.0), px(900.0));
    let bounds = Bounds {
        origin: point(px(0.0), px(0.0)),
        size: window_size,
    };

    let project_for_window = project.clone();
    let app_state_for_window = app_state.clone();
    let workspace_window: WindowHandle<Workspace> = open_visual_window(
        cx,
        WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            focus: false,
            show: false,
            ..Default::default()
        },
        move |window, cx| {
            cx.new(|cx| Workspace::new(None, project_for_window, app_state_for_window, window, cx))
        },
    )
    .context("Failed to open agent window")?;

    cx.run_until_parked();

    // Load the AgentPanel
    let (weak_workspace, async_window_cx) = workspace_window
        .update(cx, |workspace, window, cx| {
            (workspace.weak_handle(), window.to_async(cx))
        })
        .context("Failed to get workspace handle")?;

    cx.background_executor.allow_parking();
    let panel = cx
        .foreground_executor
        .block_test(AgentPanel::load(weak_workspace, async_window_cx))
        .context("Failed to load AgentPanel")?;
    cx.background_executor.forbid_parking();

    cx.update_window(workspace_window.into(), |_, _window, cx| {
        workspace_window
            .update(cx, |workspace, window, cx| {
                workspace.add_panel(panel.clone(), window, cx);
                workspace.open_panel::<AgentPanel>(window, cx);
            })
            .log_err();
    })?;

    cx.run_until_parked();

    // Inject the stub server and open the stub thread
    cx.update_window(workspace_window.into(), |_, window, cx| {
        panel.update(cx, |panel, cx| {
            panel.open_external_thread_with_server(stub_agent.clone(), window, cx);
        });
    })?;

    cx.run_until_parked();

    // Get the thread view and send a message
    let thread_view = cx
        .read(|cx| panel.read(cx).active_thread_view_for_tests().cloned())
        .ok_or_else(|| anyhow::anyhow!("No active thread view"))?;

    let thread = cx
        .read(|cx| {
            thread_view
                .read(cx)
                .active_thread()
                .map(|active| active.read(cx).thread.clone())
        })
        .ok_or_else(|| anyhow::anyhow!("Thread not available"))?;

    // Send the message to trigger the image response
    let send_future = thread.update(cx, |thread, cx| {
        thread.send(vec!["Show me the Zed logo".into()], cx)
    });

    cx.background_executor.allow_parking();
    let send_result = cx.foreground_executor.block_test(send_future);
    cx.background_executor.forbid_parking();
    send_result.context("Failed to send message")?;

    cx.run_until_parked();

    // Get the tool call ID for expanding later
    let tool_call_id = cx
        .read(|cx| {
            thread.read(cx).entries().iter().find_map(|entry| {
                if let acp_thread::AgentThreadEntry::ToolCall(tool_call) = entry {
                    Some(tool_call.id.clone())
                } else {
                    None
                }
            })
        })
        .ok_or_else(|| anyhow::anyhow!("Expected a ToolCall entry in thread"))?;

    cx.update_window(workspace_window.into(), |_, window, _cx| {
        window.refresh();
    })?;

    cx.run_until_parked();

    // Capture the COLLAPSED state
    let collapsed_result = run_visual_test(
        "agent_thread_with_image_collapsed",
        workspace_window.into(),
        cx,
        update_baseline,
    )?;

    // Now expand the tool call so the image is visible
    thread_view.update(cx, |view, cx| {
        view.expand_tool_call(tool_call_id, cx);
    });

    cx.run_until_parked();

    cx.update_window(workspace_window.into(), |_, window, _cx| {
        window.refresh();
    })?;

    cx.run_until_parked();

    // Capture the EXPANDED state
    let expanded_result = run_visual_test(
        "agent_thread_with_image_expanded",
        workspace_window.into(),
        cx,
        update_baseline,
    )?;

    // Remove the worktree from the project to stop background scanning tasks
    // This prevents "root path could not be canonicalized" errors when we clean up
    workspace_window
        .update(cx, |workspace, _window, cx| {
            let project = workspace.project().clone();
            project.update(cx, |project, cx| {
                let worktree_ids: Vec<_> =
                    project.worktrees(cx).map(|wt| wt.read(cx).id()).collect();
                for id in worktree_ids {
                    project.remove_worktree(id, cx);
                }
            });
        })
        .log_err();

    cx.run_until_parked();

    // Close the window
    // Note: This may cause benign "editor::scroll window not found" errors from scrollbar
    // auto-hide timers that were scheduled before the window was closed. These errors
    // don't affect test results.
    cx.update_window(workspace_window.into(), |_, window, _cx| {
        window.remove_window();
    })
    .log_err();

    // Run until all cleanup tasks complete
    cx.run_until_parked();

    // Give background tasks time to finish, including scrollbar hide timers (1 second)
    for _ in 0..15 {
        cx.advance_clock(Duration::from_millis(100));
        cx.run_until_parked();
    }

    // Note: We don't delete temp_path here because background worktree tasks may still
    // be running. The directory will be cleaned up when the process exits.

    match (&collapsed_result, &expanded_result) {
        (TestResult::Passed, TestResult::Passed) => Ok(TestResult::Passed),
        (TestResult::BaselineUpdated(p), _) | (_, TestResult::BaselineUpdated(p)) => {
            Ok(TestResult::BaselineUpdated(p.clone()))
        }
    }
}

/// Visual test for the Tool Permissions Settings UI page
///
/// Takes a screenshot showing the tool config page with matched patterns and verdict.
#[cfg(target_os = "macos")]
fn run_tool_permissions_visual_tests(
    app_state: Arc<AppState>,
    cx: &mut VisualTestAppContext,
    _update_baseline: bool,
) -> Result<TestResult> {
    use agent_settings::{AgentSettings, CompiledRegex, ToolPermissions, ToolRules};
    use collections::HashMap;
    use settings::ToolPermissionMode;
    use zed_actions::OpenSettingsAt;

    // Set up tool permissions with "hi" as both always_deny and always_allow for terminal
    cx.update(|cx| {
        let mut tools = HashMap::default();
        tools.insert(
            Arc::from("terminal"),
            ToolRules {
                default: None,
                always_allow: vec![CompiledRegex::new("hi", false).unwrap()],
                always_deny: vec![CompiledRegex::new("hi", false).unwrap()],
                always_confirm: vec![],
                invalid_patterns: vec![],
            },
        );
        let mut settings = AgentSettings::get_global(cx).clone();
        settings.tool_permissions = ToolPermissions {
            default: ToolPermissionMode::Confirm,
            tools,
        };
        AgentSettings::override_global(settings, cx);
    });

    // Create a minimal workspace to dispatch the settings action from
    let window_size = size(px(900.0), px(700.0));
    let bounds = Bounds {
        origin: point(px(0.0), px(0.0)),
        size: window_size,
    };

    let project = cx.update(|cx| {
        project::Project::local(
            app_state.client.clone(),
            app_state.managed_resources.clone(),
            app_state.user_store.clone(),
            app_state.languages.clone(),
            app_state.fs.clone(),
            None,
            project::LocalProjectFlags {
                init_worktree_trust: false,
                ..Default::default()
            },
            cx,
        )
    });

    let project_for_window = project;
    let app_state_for_window = app_state.clone();
    let workspace_window: WindowHandle<MultiWorkspace> = open_visual_window(
        cx,
        WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            focus: false,
            show: false,
            ..Default::default()
        },
        move |window, cx| {
            let workspace = cx.new(|cx| {
                Workspace::new(None, project_for_window, app_state_for_window, window, cx)
            });
            cx.new(|cx| MultiWorkspace::new(workspace, window, cx))
        },
    )
    .context("Failed to open workspace window for settings test")?;

    cx.run_until_parked();

    // Dispatch the OpenSettingsAt action to open settings at the tool_permissions path
    workspace_window
        .update(cx, |_workspace, window, cx| {
            window.dispatch_action(
                Box::new(OpenSettingsAt {
                    path: "agent.tool_permissions".to_string(),
                    target: None,
                }),
                cx,
            );
        })
        .context("Failed to dispatch OpenSettingsAt action")?;

    cx.run_until_parked();

    // Give the settings window time to open and render
    for _ in 0..10 {
        cx.advance_clock(Duration::from_millis(50));
        cx.run_until_parked();
    }

    // Find the settings window - it should be the newest window (last in the list)
    let all_windows = cx.update(|cx| cx.windows());
    let settings_window = all_windows.last().copied().context("No windows found")?;

    let output_dir = std::env::var("VISUAL_TEST_OUTPUT_DIR")
        .unwrap_or_else(|_| "target/visual_tests".to_string());
    std::fs::create_dir_all(&output_dir).log_err();

    // Navigate to the tool permissions sub-page using the public API
    let settings_window_handle = settings_window
        .downcast::<settings_ui::SettingsWindow>()
        .context("Failed to downcast to SettingsWindow")?;

    settings_window_handle
        .update(cx, |settings_window, window, cx| {
            settings_window.navigate_to_sub_page("agent.tool_permissions", window, cx);
        })
        .context("Failed to navigate to tool permissions sub-page")?;

    cx.run_until_parked();

    // Give the sub-page time to render
    for _ in 0..10 {
        cx.advance_clock(Duration::from_millis(50));
        cx.run_until_parked();
    }

    // Now navigate into a specific tool (Terminal) to show the tool config page
    settings_window_handle
        .update(cx, |settings_window, window, cx| {
            settings_window.push_dynamic_sub_page(
                "Terminal",
                "Configure Tool Rules",
                None,
                true,
                settings_ui::pages::render_terminal_tool_config,
                window,
                cx,
            );
        })
        .context("Failed to navigate to Terminal tool config")?;

    cx.run_until_parked();

    // Give the tool config page time to render
    for _ in 0..10 {
        cx.advance_clock(Duration::from_millis(50));
        cx.run_until_parked();
    }

    // Refresh and redraw so the "Test Your Rules" input is present
    cx.update_window(settings_window, |_, window, cx| {
        window.draw(cx).clear(cx);
    })
    .log_err();
    cx.run_until_parked();

    cx.update_window(settings_window, |_, window, _cx| {
        window.refresh();
    })
    .log_err();
    cx.run_until_parked();

    // Focus the first tab stop in the window (the "Test Your Rules" editor
    // has tab_index(0) and tab_stop(true)) and type "hi" into it.
    cx.update_window(settings_window, |_, window, cx| {
        window.focus_next(cx);
    })
    .log_err();
    cx.run_until_parked();

    cx.simulate_input(settings_window, "hi");

    // Let the UI update with the matched patterns
    for _ in 0..5 {
        cx.advance_clock(Duration::from_millis(50));
        cx.run_until_parked();
    }

    // Refresh and redraw
    cx.update_window(settings_window, |_, window, cx| {
        window.draw(cx).clear(cx);
    })
    .log_err();
    cx.run_until_parked();

    cx.update_window(settings_window, |_, window, _cx| {
        window.refresh();
    })
    .log_err();
    cx.run_until_parked();

    // Save screenshot: Tool config page with "hi" typed and matched patterns visible
    let tool_config_output_path =
        PathBuf::from(&output_dir).join("tool_permissions_test_rules.png");

    if let Ok(screenshot) = cx.capture_screenshot(settings_window) {
        screenshot.save(&tool_config_output_path).log_err();
        println!(
            "Screenshot (test rules) saved to: {}",
            tool_config_output_path.display()
        );
    }

    // Clean up - close the settings window
    cx.update_window(settings_window, |_, window, _cx| {
        window.remove_window();
    })
    .log_err();

    // Close the workspace window
    cx.update_window(workspace_window.into(), |_, window, _cx| {
        window.remove_window();
    })
    .log_err();

    cx.run_until_parked();

    // Give background tasks time to finish
    for _ in 0..5 {
        cx.advance_clock(Duration::from_millis(100));
        cx.run_until_parked();
    }

    // Return success - we're just capturing screenshots, not comparing baselines
    Ok(TestResult::Passed)
}

#[cfg(target_os = "macos")]
fn run_multi_workspace_sidebar_visual_tests(
    app_state: Arc<AppState>,
    cx: &mut VisualTestAppContext,
    update_baseline: bool,
) -> Result<TestResult> {
    // Create temporary directories to act as worktrees for active workspaces
    let temp_dir = tempfile::tempdir()?;
    let temp_path = temp_dir.keep();
    let canonical_temp = temp_path.canonicalize()?;

    let workspace1_dir = canonical_temp.join("private-test-remote");
    let workspace2_dir = canonical_temp.join("zed");
    std::fs::create_dir_all(&workspace1_dir)?;
    std::fs::create_dir_all(&workspace2_dir)?;

    // Create both projects upfront so we can build both workspaces during
    // window creation, before the MultiWorkspace entity exists.
    // This avoids a re-entrant read panic that occurs when Workspace::new
    // tries to access the window root (MultiWorkspace) while it's being updated.
    let project1 = cx.update(|cx| {
        project::Project::local(
            app_state.client.clone(),
            app_state.managed_resources.clone(),
            app_state.user_store.clone(),
            app_state.languages.clone(),
            app_state.fs.clone(),
            None,
            project::LocalProjectFlags {
                init_worktree_trust: false,
                ..Default::default()
            },
            cx,
        )
    });

    let project2 = cx.update(|cx| {
        project::Project::local(
            app_state.client.clone(),
            app_state.managed_resources.clone(),
            app_state.user_store.clone(),
            app_state.languages.clone(),
            app_state.fs.clone(),
            None,
            project::LocalProjectFlags {
                init_worktree_trust: false,
                ..Default::default()
            },
            cx,
        )
    });

    let window_size = size(px(1280.0), px(800.0));
    let bounds = Bounds {
        origin: point(px(0.0), px(0.0)),
        size: window_size,
    };

    // Open a MultiWorkspace window with both workspaces created at construction time
    let first_project_for_window = project1;
    let second_project_for_window = project2;
    let app_state_for_window = app_state.clone();
    let multi_workspace_window: WindowHandle<MultiWorkspace> = open_visual_window(
        cx,
        WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            focus: false,
            show: false,
            ..Default::default()
        },
        move |window, cx| {
            let workspace1 = cx.new(|cx| {
                Workspace::new(
                    None,
                    first_project_for_window,
                    app_state_for_window.clone(),
                    window,
                    cx,
                )
            });
            let workspace2 = cx.new(|cx| {
                Workspace::new(
                    None,
                    second_project_for_window,
                    app_state_for_window,
                    window,
                    cx,
                )
            });
            cx.new(|cx| {
                let mut multi_workspace = MultiWorkspace::new(workspace1, window, cx);
                multi_workspace.activate(workspace2, None, window, cx);
                multi_workspace
            })
        },
    )
    .context("Failed to open MultiWorkspace window")?;

    cx.run_until_parked();

    // Add worktree to workspace 1 (index 0) so it shows as "private-test-remote"
    let add_worktree1_task = multi_workspace_window
        .update(cx, |multi_workspace, _window, cx| {
            let workspace1 = multi_workspace.workspaces().next().unwrap();
            let project = workspace1.read(cx).project().clone();
            project.update(cx, |project, cx| {
                project.find_or_create_worktree(&workspace1_dir, true, cx)
            })
        })
        .context("Failed to start adding worktree 1")?;

    cx.background_executor.allow_parking();
    cx.foreground_executor
        .block_test(add_worktree1_task)
        .context("Failed to add worktree 1")?;
    cx.background_executor.forbid_parking();

    cx.run_until_parked();

    // Add worktree to workspace 2 (index 1) so it shows as "zed"
    let add_worktree2_task = multi_workspace_window
        .update(cx, |multi_workspace, _window, cx| {
            let workspace2 = multi_workspace.workspaces().nth(1).unwrap();
            let project = workspace2.read(cx).project().clone();
            project.update(cx, |project, cx| {
                project.find_or_create_worktree(&workspace2_dir, true, cx)
            })
        })
        .context("Failed to start adding worktree 2")?;

    cx.background_executor.allow_parking();
    cx.foreground_executor
        .block_test(add_worktree2_task)
        .context("Failed to add worktree 2")?;
    cx.background_executor.forbid_parking();

    cx.run_until_parked();

    // Switch to workspace 1 so it's highlighted as active (index 0)
    multi_workspace_window
        .update(cx, |multi_workspace, window, cx| {
            let workspace = multi_workspace.workspaces().next().unwrap().clone();
            multi_workspace.activate(workspace, None, window, cx);
        })
        .context("Failed to activate workspace 1")?;

    cx.run_until_parked();

    // Create the sidebar outside the MultiWorkspace update to avoid a
    // re-entrant read panic (Sidebar::new reads the MultiWorkspace).
    let sidebar = cx
        .update_window(multi_workspace_window.into(), |root_view, window, cx| {
            let multi_workspace_handle: Entity<MultiWorkspace> = root_view.downcast().unwrap();
            cx.new(|cx| sidebar::Sidebar::new(multi_workspace_handle, window, cx))
        })
        .context("Failed to create sidebar")?;

    multi_workspace_window
        .update(cx, |multi_workspace, _window, cx| {
            multi_workspace.register_sidebar(sidebar.clone(), cx);
        })
        .context("Failed to register sidebar")?;

    cx.run_until_parked();

    // Save test threads to the ThreadStore for each workspace
    let save_tasks = multi_workspace_window
        .update(cx, |multi_workspace, _window, cx| {
            let thread_store = ide_ai::ThreadStore::global(cx);
            let workspaces: Vec<_> = multi_workspace.workspaces().cloned().collect();
            let mut tasks = Vec::new();

            for (index, workspace) in workspaces.iter().enumerate() {
                let workspace_ref = workspace.read(cx);
                let mut paths = Vec::new();
                for worktree in workspace_ref.worktrees(cx) {
                    let worktree_ref = worktree.read(cx);
                    if worktree_ref.is_visible() {
                        paths.push(worktree_ref.abs_path().to_path_buf());
                    }
                }
                let path_list = util::path_list::PathList::new(&paths);

                let (session_id, title, updated_at) = match index {
                    0 => (
                        "visual-test-thread-0",
                        "Refine thread view scrolling behavior",
                        chrono::TimeZone::with_ymd_and_hms(&chrono::Utc, 2024, 6, 15, 10, 30, 0)
                            .unwrap(),
                    ),
                    1 => (
                        "visual-test-thread-1",
                        "Add line numbers option to FileEditBlock",
                        chrono::TimeZone::with_ymd_and_hms(&chrono::Utc, 2024, 6, 15, 11, 0, 0)
                            .unwrap(),
                    ),
                    _ => continue,
                };

                let task = thread_store.update(cx, |store, cx| {
                    store.seed_for_test(
                        acp_v2::SessionId::new(Arc::from(session_id)),
                        ide_ai::DbThread {
                            title: title.to_string().into(),
                            messages: Vec::new(),
                            updated_at,
                            ..Default::default()
                        },
                        path_list,
                        cx,
                    )
                });
                tasks.push(task);
            }
            tasks
        })
        .context("Failed to create test threads")?;

    cx.background_executor.allow_parking();
    for task in save_tasks {
        cx.foreground_executor
            .block_test(task)
            .context("Failed to save test thread")?;
    }
    cx.background_executor.forbid_parking();

    cx.run_until_parked();

    // Open the sidebar
    multi_workspace_window
        .update(cx, |multi_workspace, window, cx| {
            multi_workspace.toggle_sidebar(window, cx);
        })
        .context("Failed to toggle sidebar")?;

    // Let rendering settle
    for _ in 0..10 {
        cx.advance_clock(Duration::from_millis(100));
        cx.run_until_parked();
    }

    // Refresh the window
    cx.update_window(multi_workspace_window.into(), |_, window, _cx| {
        window.refresh();
    })?;

    cx.run_until_parked();

    // Capture: sidebar open with active workspaces and recent projects
    let test_result = run_visual_test(
        "multi_workspace_sidebar_open",
        multi_workspace_window.into(),
        cx,
        update_baseline,
    )?;

    // Clean up worktrees
    multi_workspace_window
        .update(cx, |multi_workspace, _window, cx| {
            for workspace in multi_workspace.workspaces() {
                let project = workspace.read(cx).project().clone();
                project.update(cx, |project, cx| {
                    let worktree_ids: Vec<_> =
                        project.worktrees(cx).map(|wt| wt.read(cx).id()).collect();
                    for id in worktree_ids {
                        project.remove_worktree(id, cx);
                    }
                });
            }
        })
        .log_err();

    cx.run_until_parked();

    // Close the window
    cx.update_window(multi_workspace_window.into(), |_, window, _cx| {
        window.remove_window();
    })
    .log_err();

    cx.run_until_parked();

    for _ in 0..15 {
        cx.advance_clock(Duration::from_millis(100));
        cx.run_until_parked();
    }

    Ok(test_result)
}

#[cfg(target_os = "macos")]
struct ErrorWrappingTestView;

#[cfg(target_os = "macos")]
impl gpui::Render for ErrorWrappingTestView {
    fn render(
        &mut self,
        _window: &mut gpui::Window,
        cx: &mut gpui::Context<Self>,
    ) -> impl gpui::IntoElement {
        use ui::{Button, Callout, IconName, LabelSize, Severity, prelude::*, v_flex};

        let long_error_message = "Rate limit reached for gpt-5.2-codex in organization \
            org-QmYpir6k6dkULKU1XUSN6pal on tokens per min (TPM): Limit 500000, Used 442480, \
            Requested 59724. Please try again in 264ms. Visit \
            https://platform.openai.com/account/rate-limits to learn more.";

        let retry_description = "Retrying. Next attempt in 4 seconds (Attempt 1 of 2).";

        v_flex()
            .size_full()
            .bg(cx.theme().colors().background)
            .p_4()
            .gap_4()
            .child(
                Callout::new()
                    .icon(IconName::Warning)
                    .severity(Severity::Warning)
                    .title(long_error_message)
                    .description(retry_description),
            )
            .child(
                Callout::new()
                    .severity(Severity::Error)
                    .icon(IconName::XCircle)
                    .title("An Error Happened")
                    .description(long_error_message)
                    .actions_slot(Button::new("dismiss", "Dismiss").label_size(LabelSize::Small)),
            )
            .child(
                Callout::new()
                    .severity(Severity::Error)
                    .icon(IconName::XCircle)
                    .title(long_error_message)
                    .actions_slot(Button::new("retry", "Retry").label_size(LabelSize::Small)),
            )
    }
}

#[cfg(target_os = "macos")]
struct ThreadItemBranchNameTestView;

#[cfg(target_os = "macos")]
impl gpui::Render for ThreadItemBranchNameTestView {
    fn render(
        &mut self,
        _window: &mut gpui::Window,
        cx: &mut gpui::Context<Self>,
    ) -> impl gpui::IntoElement {
        use ui::{
            IconName, Label, LabelSize, ThreadItem, ThreadItemWorktreeInfo, WorktreeKind,
            prelude::*,
        };

        let section_label = |text: &str| {
            Label::new(text.to_string())
                .size(LabelSize::Small)
                .color(Color::Muted)
        };

        let container = || {
            v_flex()
                .w_80()
                .border_1()
                .border_color(cx.theme().colors().border_variant)
                .bg(cx.theme().colors().panel_background)
        };

        v_flex()
            .size_full()
            .bg(cx.theme().colors().background)
            .p_4()
            .gap_3()
            .child(
                Label::new("ThreadItem Branch Names")
                    .size(LabelSize::Large)
                    .color(Color::Default),
            )
            .child(section_label(
                "Linked worktree with branch (worktree / branch)",
            ))
            .child(
                container().child(
                    ThreadItem::new("ti-linked-branch", "Fix scrolling behavior")
                        .icon(IconName::AiClaude)
                        .timestamp("5m")
                        .worktrees(vec![ThreadItemWorktreeInfo {
                            worktree_name: Some("jade-glen".into()),
                            full_path: "/worktrees/jade-glen/zed".into(),
                            highlight_positions: Vec::new(),
                            kind: WorktreeKind::Linked,
                            branch_name: Some("fix-scrolling".into()),
                        }]),
                ),
            )
            .child(section_label(
                "Linked worktree without branch (detached HEAD)",
            ))
            .child(
                container().child(
                    ThreadItem::new("ti-linked-no-branch", "Review worktree cleanup")
                        .icon(IconName::AiClaude)
                        .timestamp("1h")
                        .worktrees(vec![ThreadItemWorktreeInfo {
                            worktree_name: Some("focal-arrow".into()),
                            full_path: "/worktrees/focal-arrow/zed".into(),
                            highlight_positions: Vec::new(),
                            kind: WorktreeKind::Linked,
                            branch_name: None,
                        }]),
                ),
            )
            .child(section_label("Main worktree with branch (nothing shown)"))
            .child(
                container().child(
                    ThreadItem::new("ti-main-branch", "Request for Long Classic Poem")
                        .icon(IconName::LumaAgent)
                        .timestamp("2d")
                        .worktrees(vec![ThreadItemWorktreeInfo {
                            worktree_name: Some("zed".into()),
                            full_path: "/projects/zed".into(),
                            highlight_positions: Vec::new(),
                            kind: WorktreeKind::Main,
                            branch_name: Some("main".into()),
                        }]),
                ),
            )
            .child(section_label(
                "Main worktree without branch (nothing shown)",
            ))
            .child(
                container().child(
                    ThreadItem::new("ti-main-no-branch", "Simple greeting thread")
                        .icon(IconName::LumaAgent)
                        .timestamp("3d")
                        .worktrees(vec![ThreadItemWorktreeInfo {
                            worktree_name: Some("zed".into()),
                            full_path: "/projects/zed".into(),
                            highlight_positions: Vec::new(),
                            kind: WorktreeKind::Main,
                            branch_name: None,
                        }]),
                ),
            )
            .child(section_label("Linked worktree where name matches branch"))
            .child(
                container().child(
                    ThreadItem::new("ti-same-name", "Implement feature")
                        .icon(IconName::AiClaude)
                        .timestamp("6d")
                        .worktrees(vec![ThreadItemWorktreeInfo {
                            worktree_name: Some("stoic-reed".into()),
                            full_path: "/worktrees/stoic-reed/zed".into(),
                            highlight_positions: Vec::new(),
                            kind: WorktreeKind::Linked,
                            branch_name: Some("stoic-reed".into()),
                        }]),
                ),
            )
            .child(section_label(
                "Manually opened linked worktree (main_path resolves to original repo)",
            ))
            .child(
                container().child(
                    ThreadItem::new("ti-manual-linked", "Robust Git Worktree Rollback")
                        .icon(IconName::LumaAgent)
                        .timestamp("40m")
                        .worktrees(vec![ThreadItemWorktreeInfo {
                            worktree_name: Some("focal-arrow".into()),
                            full_path: "/worktrees/focal-arrow/zed".into(),
                            highlight_positions: Vec::new(),
                            kind: WorktreeKind::Linked,
                            branch_name: Some("persist-worktree-3-wiring".into()),
                        }]),
                ),
            )
            .child(section_label(
                "Linked worktree + branch + diff stats + timestamp",
            ))
            .child(
                container().child(
                    ThreadItem::new("ti-linked-full", "Full metadata with diff stats")
                        .icon(IconName::AiClaude)
                        .timestamp("3w")
                        .added(42)
                        .removed(17)
                        .worktrees(vec![ThreadItemWorktreeInfo {
                            worktree_name: Some("jade-glen".into()),
                            full_path: "/worktrees/jade-glen/zed".into(),
                            highlight_positions: Vec::new(),
                            kind: WorktreeKind::Linked,
                            branch_name: Some("feature-branch".into()),
                        }]),
                ),
            )
            .child(section_label("Long branch name truncation with diff stats"))
            .child(
                container().child(
                    ThreadItem::new("ti-long-branch", "Overflow test with very long branch")
                        .icon(IconName::AiClaude)
                        .timestamp("2d")
                        .added(108)
                        .removed(53)
                        .worktrees(vec![ThreadItemWorktreeInfo {
                            worktree_name: Some("my-project".into()),
                            full_path: "/worktrees/my-project/zed".into(),
                            highlight_positions: Vec::new(),
                            kind: WorktreeKind::Linked,
                            branch_name: Some(
                                "fix-very-long-branch-name-that-should-truncate".into(),
                            ),
                        }]),
                ),
            )
            .child(section_label(
                "Main worktree with branch + diff stats + timestamp (branch hidden)",
            ))
            .child(
                container().child(
                    ThreadItem::new("ti-main-full", "Main worktree with everything")
                        .icon(IconName::LumaAgent)
                        .timestamp("5m")
                        .added(23)
                        .removed(8)
                        .worktrees(vec![ThreadItemWorktreeInfo {
                            worktree_name: Some("zed".into()),
                            full_path: "/projects/zed".into(),
                            highlight_positions: Vec::new(),
                            kind: WorktreeKind::Main,
                            branch_name: Some("sidebar-show-branch-name".into()),
                        }]),
                ),
            )
    }
}

#[cfg(target_os = "macos")]
fn run_thread_item_branch_name_visual_tests(
    _app_state: Arc<AppState>,
    cx: &mut VisualTestAppContext,
    update_baseline: bool,
) -> Result<TestResult> {
    let window_size = size(px(400.0), px(1150.0));
    let bounds = Bounds {
        origin: point(px(0.0), px(0.0)),
        size: window_size,
    };

    let window = open_visual_window(
        cx,
        WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            focus: false,
            show: false,
            ..Default::default()
        },
        |_window, cx| cx.new(|_| ThreadItemBranchNameTestView),
    )
    .context("Failed to open thread item branch name test window")?;

    cx.run_until_parked();

    cx.update_window(window.into(), |_, window, _cx| {
        window.refresh();
    })?;

    cx.run_until_parked();

    let test_result = run_visual_test(
        "thread_item_branch_names",
        window.into(),
        cx,
        update_baseline,
    )?;

    cx.update_window(window.into(), |_, window, _cx| {
        window.remove_window();
    })
    .log_err();

    cx.run_until_parked();

    for _ in 0..15 {
        cx.advance_clock(Duration::from_millis(100));
        cx.run_until_parked();
    }

    Ok(test_result)
}

#[cfg(target_os = "macos")]
struct ThreadItemIconDecorationsTestView;

#[cfg(target_os = "macos")]
impl gpui::Render for ThreadItemIconDecorationsTestView {
    fn render(
        &mut self,
        _window: &mut gpui::Window,
        cx: &mut gpui::Context<Self>,
    ) -> impl gpui::IntoElement {
        use ui::{IconName, Label, LabelSize, ThreadItem, prelude::*};

        let section_label = |text: &str| {
            Label::new(text.to_string())
                .size(LabelSize::Small)
                .color(Color::Muted)
        };

        let container = || {
            v_flex()
                .w_80()
                .border_1()
                .border_color(cx.theme().colors().border_variant)
                .bg(cx.theme().colors().panel_background)
        };

        v_flex()
            .size_full()
            .bg(cx.theme().colors().background)
            .p_4()
            .gap_3()
            .child(
                Label::new("ThreadItem Icon Decorations")
                    .size(LabelSize::Large)
                    .color(Color::Default),
            )
            .child(section_label("No decoration (default idle)"))
            .child(
                container()
                    .child(ThreadItem::new("ti-none", "Default idle thread").timestamp("1:00 AM")),
            )
            .child(section_label("Blue dot (notified)"))
            .child(
                container().child(
                    ThreadItem::new("ti-done", "Generation completed successfully")
                        .timestamp("1:05 AM")
                        .notified(true),
                ),
            )
            .child(section_label("Yellow triangle (waiting for confirmation)"))
            .child(
                container().child(
                    ThreadItem::new("ti-waiting", "Waiting for user confirmation")
                        .timestamp("1:10 AM")
                        .status(ui::AgentThreadStatus::WaitingForConfirmation),
                ),
            )
            .child(section_label("Red X (error)"))
            .child(
                container().child(
                    ThreadItem::new("ti-error", "Failed to connect to server")
                        .timestamp("1:15 AM")
                        .status(ui::AgentThreadStatus::Error),
                ),
            )
            .child(section_label("Spinner (running)"))
            .child(
                container().child(
                    ThreadItem::new("ti-running", "Generating response...")
                        .icon(IconName::AiClaude)
                        .timestamp("1:20 AM")
                        .status(ui::AgentThreadStatus::Running),
                ),
            )
            .child(section_label(
                "Spinner + yellow triangle (waiting for confirmation)",
            ))
            .child(
                container().child(
                    ThreadItem::new("ti-running-waiting", "Running but needs confirmation")
                        .icon(IconName::AiClaude)
                        .timestamp("1:25 AM")
                        .status(ui::AgentThreadStatus::WaitingForConfirmation),
                ),
            )
    }
}

#[cfg(target_os = "macos")]
fn run_thread_item_icon_decorations_visual_tests(
    _app_state: Arc<AppState>,
    cx: &mut VisualTestAppContext,
    update_baseline: bool,
) -> Result<TestResult> {
    let window_size = size(px(400.0), px(600.0));
    let bounds = Bounds {
        origin: point(px(0.0), px(0.0)),
        size: window_size,
    };

    let window = open_visual_window(
        cx,
        WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            focus: false,
            show: false,
            ..Default::default()
        },
        |_window, cx| cx.new(|_| ThreadItemIconDecorationsTestView),
    )
    .context("Failed to open thread item icon decorations test window")?;

    cx.run_until_parked();

    cx.update_window(window.into(), |_, window, _cx| {
        window.refresh();
    })?;

    cx.run_until_parked();

    let test_result = run_visual_test(
        "thread_item_icon_decorations",
        window.into(),
        cx,
        update_baseline,
    )?;

    cx.update_window(window.into(), |_, window, _cx| {
        window.remove_window();
    })
    .log_err();

    cx.run_until_parked();

    for _ in 0..15 {
        cx.advance_clock(Duration::from_millis(100));
        cx.run_until_parked();
    }

    Ok(test_result)
}

#[cfg(target_os = "macos")]
fn run_error_wrapping_visual_tests(
    _app_state: Arc<AppState>,
    cx: &mut VisualTestAppContext,
    update_baseline: bool,
) -> Result<TestResult> {
    let window_size = size(px(500.0), px(400.0));
    let bounds = Bounds {
        origin: point(px(0.0), px(0.0)),
        size: window_size,
    };

    let window = open_visual_window(
        cx,
        WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            focus: false,
            show: false,
            ..Default::default()
        },
        |_window, cx| cx.new(|_| ErrorWrappingTestView),
    )
    .context("Failed to open error wrapping test window")?;

    cx.run_until_parked();

    cx.update_window(window.into(), |_, window, _cx| {
        window.refresh();
    })?;

    cx.run_until_parked();

    let test_result =
        run_visual_test("error_message_wrapping", window.into(), cx, update_baseline)?;

    cx.update_window(window.into(), |_, window, _cx| {
        window.remove_window();
    })
    .log_err();

    cx.run_until_parked();

    for _ in 0..15 {
        cx.advance_clock(Duration::from_millis(100));
        cx.run_until_parked();
    }

    Ok(test_result)
}

#[cfg(target_os = "macos")]
/// Helper to create a project, add a worktree at the given path, and return the project.
fn create_project_with_worktree(
    worktree_dir: &Path,
    app_state: &Arc<AppState>,
    cx: &mut VisualTestAppContext,
) -> Result<Entity<Project>> {
    let project = cx.update(|cx| {
        project::Project::local(
            app_state.client.clone(),
            app_state.managed_resources.clone(),
            app_state.user_store.clone(),
            app_state.languages.clone(),
            app_state.fs.clone(),
            None,
            project::LocalProjectFlags {
                init_worktree_trust: false,
                ..Default::default()
            },
            cx,
        )
    });

    add_visual_worktree(project, worktree_dir, cx)
}

#[cfg(target_os = "macos")]
fn add_visual_worktree(
    project: Entity<Project>,
    worktree_dir: &Path,
    cx: &mut VisualTestAppContext,
) -> Result<Entity<Project>> {
    let add_task = cx.update(|cx| {
        project.update(cx, |project, cx| {
            project.find_or_create_worktree(worktree_dir, true, cx)
        })
    });

    cx.background_executor.allow_parking();
    cx.foreground_executor
        .block_test(add_task)
        .context("Failed to add worktree")?;
    cx.background_executor.forbid_parking();

    cx.run_until_parked();
    Ok(project)
}

#[cfg(target_os = "macos")]
fn open_sidebar_test_window(
    projects: Vec<Entity<Project>>,
    app_state: &Arc<AppState>,
    cx: &mut VisualTestAppContext,
) -> Result<WindowHandle<MultiWorkspace>> {
    anyhow::ensure!(!projects.is_empty(), "need at least one project");

    let window_size = size(px(400.0), px(600.0));
    let bounds = Bounds {
        origin: point(px(0.0), px(0.0)),
        size: window_size,
    };

    let mut projects_iter = projects.into_iter();
    let first_project = projects_iter
        .next()
        .ok_or_else(|| anyhow::anyhow!("need at least one project"))?;
    let remaining: Vec<_> = projects_iter.collect();

    let first_project_for_window = first_project;
    let app_state_for_window = app_state.clone();
    let multi_workspace_window: WindowHandle<MultiWorkspace> = open_visual_window(
        cx,
        WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            focus: false,
            show: false,
            ..Default::default()
        },
        move |window, cx| {
            let first_ws = cx.new(|cx| {
                Workspace::new(
                    None,
                    first_project_for_window,
                    app_state_for_window.clone(),
                    window,
                    cx,
                )
            });
            cx.new(|cx| {
                let mut mw = MultiWorkspace::new(first_ws, window, cx);
                for project in remaining {
                    let ws = cx.new(|cx| {
                        Workspace::new(None, project, app_state_for_window.clone(), window, cx)
                    });
                    mw.activate(ws, None, window, cx);
                }
                mw
            })
        },
    )
    .context("Failed to open MultiWorkspace window")?;

    cx.run_until_parked();

    // Create the sidebar outside the MultiWorkspace update to avoid a
    // re-entrant read panic (Sidebar::new reads the MultiWorkspace).
    let sidebar = cx
        .update_window(multi_workspace_window.into(), |root_view, window, cx| {
            let mw_handle: Entity<MultiWorkspace> = root_view
                .downcast()
                .map_err(|_| anyhow::anyhow!("Failed to downcast root view to MultiWorkspace"))?;
            Ok::<_, anyhow::Error>(cx.new(|cx| sidebar::Sidebar::new(mw_handle, window, cx)))
        })
        .context("Failed to create sidebar")??;

    multi_workspace_window
        .update(cx, |mw, _window, cx| {
            mw.register_sidebar(sidebar.clone(), cx);
        })
        .context("Failed to register sidebar")?;

    cx.run_until_parked();

    // Open the sidebar
    multi_workspace_window
        .update(cx, |mw, window, cx| {
            mw.toggle_sidebar(window, cx);
        })
        .context("Failed to toggle sidebar")?;

    // Let rendering settle
    for _ in 0..10 {
        cx.advance_clock(Duration::from_millis(100));
        cx.run_until_parked();
    }

    // Refresh the window
    cx.update_window(multi_workspace_window.into(), |_, window, _cx| {
        window.refresh();
    })?;

    cx.run_until_parked();

    Ok(multi_workspace_window)
}

#[cfg(target_os = "macos")]
fn cleanup_sidebar_test_window(
    window: WindowHandle<MultiWorkspace>,
    cx: &mut VisualTestAppContext,
) -> Result<()> {
    window.update(cx, |mw, _window, cx| {
        for workspace in mw.workspaces() {
            let project = workspace.read(cx).project().clone();
            project.update(cx, |project, cx| {
                let ids: Vec<_> = project.worktrees(cx).map(|wt| wt.read(cx).id()).collect();
                for id in ids {
                    project.remove_worktree(id, cx);
                }
            });
        }
    })?;

    cx.run_until_parked();

    cx.update_window(window.into(), |_, window, _cx| {
        window.remove_window();
    })?;

    cx.run_until_parked();

    for _ in 0..15 {
        cx.advance_clock(Duration::from_millis(100));
        cx.run_until_parked();
    }

    Ok(())
}

#[cfg(target_os = "macos")]
fn run_sidebar_duplicate_project_names_visual_tests(
    app_state: Arc<AppState>,
    cx: &mut VisualTestAppContext,
    update_baseline: bool,
) -> Result<TestResult> {
    let temp_dir = tempfile::tempdir()?;
    let temp_path = temp_dir.keep();
    let canonical_temp = temp_path.canonicalize()?;

    // Create directory structure where every leaf directory is named "zed" but
    // lives at a distinct path. This lets us test that the sidebar correctly
    // disambiguates projects whose names would otherwise collide.
    //
    //   code/zed/       — project1 (single worktree)
    //   code/foo/zed/   — project2 (single worktree)
    //   code/bar/zed/   — project3, first worktree
    //   code/baz/zed/   — project3, second worktree
    //
    // No two projects share a worktree path, so ProjectGroupBuilder will
    // place each in its own group.
    let code_zed = canonical_temp.join("code").join("zed");
    let foo_zed = canonical_temp.join("code").join("foo").join("zed");
    let bar_zed = canonical_temp.join("code").join("bar").join("zed");
    let baz_zed = canonical_temp.join("code").join("baz").join("zed");
    std::fs::create_dir_all(&code_zed)?;
    std::fs::create_dir_all(&foo_zed)?;
    std::fs::create_dir_all(&bar_zed)?;
    std::fs::create_dir_all(&baz_zed)?;

    cx.update(|cx| {
        cx.update_flags(true, vec!["agent-v2".to_string()]);
    });

    let mut has_baseline_update = None;

    // Two single-worktree projects whose leaf name is "zed"
    {
        let project1 = create_project_with_worktree(&code_zed, &app_state, cx)?;
        let project2 = create_project_with_worktree(&foo_zed, &app_state, cx)?;

        let window = open_sidebar_test_window(vec![project1, project2], &app_state, cx)?;

        let result = run_visual_test(
            "sidebar_two_projects_same_leaf_name",
            window.into(),
            cx,
            update_baseline,
        );

        cleanup_sidebar_test_window(window, cx)?;
        match result? {
            TestResult::Passed => {}
            TestResult::BaselineUpdated(path) => {
                has_baseline_update = Some(path);
            }
        }
    }

    // Three projects, third has two worktrees (all leaf names "zed")
    //
    // project1: code/zed
    // project2: code/foo/zed
    // project3: code/bar/zed + code/baz/zed
    //
    // Each project has a unique set of worktree paths, so they form
    // separate groups. The sidebar must disambiguate all three.
    {
        let project1 = create_project_with_worktree(&code_zed, &app_state, cx)?;
        let project2 = create_project_with_worktree(&foo_zed, &app_state, cx)?;

        let project3 = create_project_with_worktree(&bar_zed, &app_state, cx)?;
        let add_second_worktree = cx.update(|cx| {
            project3.update(cx, |project, cx| {
                project.find_or_create_worktree(&baz_zed, true, cx)
            })
        });
        cx.background_executor.allow_parking();
        cx.foreground_executor
            .block_test(add_second_worktree)
            .context("Failed to add second worktree to project 3")?;
        cx.background_executor.forbid_parking();
        cx.run_until_parked();

        let window = open_sidebar_test_window(vec![project1, project2, project3], &app_state, cx)?;

        let result = run_visual_test(
            "sidebar_three_projects_with_multi_worktree",
            window.into(),
            cx,
            update_baseline,
        );

        cleanup_sidebar_test_window(window, cx)?;
        match result? {
            TestResult::Passed => {}
            TestResult::BaselineUpdated(path) => {
                has_baseline_update = Some(path);
            }
        }
    }

    if let Some(path) = has_baseline_update {
        Ok(TestResult::BaselineUpdated(path))
    } else {
        Ok(TestResult::Passed)
    }
}
