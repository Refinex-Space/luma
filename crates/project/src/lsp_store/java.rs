mod compiled;

use super::LspStore;
use crate::{
    java_runtime::JDTLS,
    trusted_worktrees::{TrustedWorktrees, TrustedWorktreesEvent},
};
use anyhow::{Context as _, Result, anyhow, ensure};
use collections::HashMap;
use futures::future::{FutureExt as _, Shared};
use gpui::{App, AppContext as _, Context, Entity, EntityId, Task, WeakEntity};
use language::{Buffer, Capability};
use lsp::{LanguageServer, LanguageServerId, Uri};
use serde_json::{Value, json};
use settings::WorktreeId;
use std::{
    io::Write as _,
    path::{Component, Path},
    sync::{Arc, OnceLock},
    time::Duration,
};

const MAX_CLASS_BYTES: usize = 8 * 1024 * 1024;
const MAX_PENDING: usize = 32;
type ClassKey = (LanguageServerId, Uri);
type ClassLoad = Shared<Task<Result<Entity<Buffer>, Arc<str>>>>;

struct ClassDocument {
    buffer: WeakEntity<Buffer>,
    title: String,
    compiled: Option<compiled::Compiled>,
}

struct PendingClass {
    identity: Arc<()>,
    task: ClassLoad,
}

#[derive(Default)]
pub(super) struct JavaDocuments {
    pub(super) user_starts: HashMap<WorktreeId, super::java_services::JavaStart>,
    pub(super) restarting: HashMap<(WorktreeId, &'static str), std::sync::Weak<()>>,
    pub(super) pending_restarts:
        HashMap<LanguageServerId, std::sync::Weak<super::java_services::Reload>>,
    pub(super) debug_tools: collections::HashSet<LanguageServerId>,
    project: Option<WeakEntity<crate::Project>>,
    pub(super) preferences: Arc<OnceLock<tempfile::NamedTempFile>>,
    pub(super) gradle_sources: Arc<OnceLock<tempfile::NamedTempFile>>,
    open: HashMap<ClassKey, ClassDocument>,
    pending: HashMap<ClassKey, PendingClass>,
    // Existing tabs remain local-only even when an import invalidates their URI.
    local_only: HashMap<EntityId, WeakEntity<Buffer>>,
}

impl JavaDocuments {
    fn pending_request(&self, key: &ClassKey, identity: &Arc<()>) -> bool {
        self.pending
            .get(key)
            .is_some_and(|task| Arc::ptr_eq(&task.identity, identity))
    }

    fn document(&self, buffer: &Entity<Buffer>) -> Option<&ClassDocument> {
        self.open
            .values()
            .find(|doc| doc.buffer.entity_id() == buffer.entity_id())
    }
}

pub(super) fn preferences_url(file: &OnceLock<tempfile::NamedTempFile>) -> Result<String> {
    if file.get().is_none() {
        let mut preferences = tempfile::Builder::new()
            .prefix("luma-jdt-")
            .suffix(".prefs")
            .tempfile()?;
        // JDT defaults unused parameters to ignore. Let the compiler retain
        // responsibility for overrides, implementations and documented uses.
        for option in [
            "unusedParameter=warning",
            "unusedParameterWhenImplementingAbstract=disabled",
            "unusedParameterWhenOverridingConcrete=disabled",
            "unusedParameterIncludeDocCommentReference=enabled",
        ] {
            writeln!(
                preferences,
                "org.eclipse.jdt.core.compiler.problem.{option}"
            )?;
        }
        preferences.flush()?;
        if let Err(duplicate) = file.set(preferences) {
            drop(duplicate);
        }
    }
    Ok(
        url::Url::from_file_path(file.get().context("Missing compiler preferences")?.path())
            .map_err(|_| anyhow!("Invalid JDT preferences path"))?
            .to_string(),
    )
}

pub(super) fn gradle_init(file: &OnceLock<tempfile::NamedTempFile>) -> Result<String> {
    if file.get().is_none() {
        let mut init = tempfile::Builder::new()
            .prefix("luma-generated-")
            .suffix(".gradle")
            .tempfile()?;
        init.write_all(include_bytes!(
            "../../../../script/java-generated-sources.gradle"
        ))?;
        init.flush()?;
        if let Err(other) = file.set(init) {
            drop(other);
        }
    }
    file.get()
        .and_then(|file| file.path().to_str())
        .map(str::to_owned)
        .context("Invalid Gradle model script path")
}

pub(super) fn include_gradle_sources(settings: &mut Value, script: &str) {
    let Some(gradle) = settings
        .pointer_mut("/java/import/gradle")
        .and_then(Value::as_object_mut)
    else {
        return;
    };
    if gradle.get("enabled") == Some(&Value::Bool(false))
        || gradle
            .get("annotationProcessing")
            .and_then(|v| v.get("enabled"))
            == Some(&Value::Bool(true))
    {
        return;
    }
    let Some(args) = gradle
        .entry("arguments")
        .or_insert_with(|| json!([]))
        .as_array_mut()
    else {
        return;
    };
    if !args.iter().any(|arg| arg.as_str() == Some(script)) {
        args.push(json!("--init-script"));
        args.push(json!(script));
    }
}

pub(super) fn configure(settings: &mut Value, preferences: Option<&str>) {
    let mut defaults = json!({"java":{
        "references":{"includeDecompiledSources":false},
        "symbols":{"includeGeneratedCode":true},
        "import":{"gradle":{"annotationProcessing":{"enabled":false}}},
        "maven":{"downloadSources":false},
        "eclipse":{"downloadSources":false},
        "referencesCodeLens":{"enabled":true,"includeFields":true},
        "implementationCodeLens":"all",
        "signatureHelp":{"enabled":true},
        "inlayHints":{"parameterNames":{"enabled":"literals"}}
    }});
    if let Some(url) = preferences {
        defaults["java"]["settings"] = json!({"url":url});
    }
    if !settings.is_null() && !settings.is_object() {
        return;
    }
    if settings.is_null() {
        *settings = json!({});
    }
    util::merge_json_value_into(std::mem::take(settings), &mut defaults);
    *settings = defaults;
}

pub(super) fn initialize(options: &mut Option<Value>, workspace: &Value) {
    let Some(options) = options.get_or_insert_with(|| json!({})).as_object_mut() else {
        return;
    };
    if let Some(capabilities) = options
        .entry("extendedClientCapabilities")
        .or_insert_with(|| json!({}))
        .as_object_mut()
    {
        for capability in [
            "overrideMethodsPromptSupport",
            "advancedGenerateAccessorsSupport",
            "generateConstructorsPromptSupport",
            "generateToStringPromptSupport",
            "hashCodeEqualsPromptSupport",
            "generateDelegateMethodsPromptSupport",
            "extractInterfaceSupport",
            "moveRefactoringSupport",
        ] {
            capabilities.entry(capability).or_insert(json!(true));
        }
        capabilities
            .entry("classFileContentsSupport")
            .or_insert(json!(true));
    }
    let settings = options.entry("settings").or_insert_with(|| json!({}));
    // Keep explicit initialization options. A later configuration notification
    // must not silently undo an explicit client preference either.
    let mut merged = workspace.clone();
    if !settings.is_null() {
        util::merge_json_value_into(std::mem::take(settings), &mut merged);
    }
    *settings = merged;
}

enum ClassFileContents {}
impl lsp::request::Request for ClassFileContents {
    type Params = lsp::TextDocumentIdentifier;
    type Result = Option<String>;
    const METHOD: &'static str = "java/classFileContents";
}

pub(crate) fn class_title(uri: &Uri) -> Result<String> {
    ensure!(
        uri.scheme() == "jdt"
            && uri.host_str() == Some("contents")
            && uri.username().is_empty()
            && uri.password().is_none()
            && uri.port().is_none()
            && uri.fragment().is_none()
            && uri.query().is_some_and(|query| !query.is_empty())
            && uri.as_str().len() <= 32 * 1024,
        "Invalid JDT class URI"
    );
    let mut parts = uri.path_segments().context("Missing class file path")?;
    let archive = parts.next().context("Missing Java archive")?;
    let file = parts.next_back().context("Missing Java class name")?;
    ensure!(
        file.ends_with(".class") || file.ends_with(".java"),
        "Unsupported JDT class URI"
    );
    let decode = |name: &str| -> Result<String> {
        let name = percent_encoding::percent_decode_str(name).decode_utf8()?;
        ensure!(
            !name.is_empty()
                && name.len() <= 512
                && !name.contains(['/', '\\'])
                && !name.chars().any(char::is_control),
            "Invalid Java class name"
        );
        Ok(name.into_owned())
    };
    Ok(format!("{} · {}", decode(file)?, decode(archive)?))
}

async fn attachment_exists(fs: &dyn fs::Fs, sources: &Path, archive: &Path) -> bool {
    let local = |path: &Path| {
        path.is_absolute()
            && !path.to_string_lossy().starts_with("//")
            && !path.to_string_lossy().starts_with(r"\\")
            && !path
                .components()
                .any(|component| matches!(component, Component::ParentDir))
    };
    if !local(archive) || !local(sources) {
        return false;
    }
    if fs.is_file(sources).await || fs.is_dir(sources).await {
        return true;
    }
    // Eclipse can report /logical-project/sources.jar for an archive in the
    // imported project. Do not search unrelated directories or users' caches.
    let mut parts = sources.components();
    if parts.next() == Some(Component::RootDir)
        && let Some(Component::Normal(_)) = parts.next()
        && !parts.as_path().as_os_str().is_empty()
        && let Some(parent) = archive.parent()
    {
        let candidate = parent.join(parts.as_path());
        return fs.is_file(&candidate).await || fs.is_dir(&candidate).await;
    }
    false
}

pub(super) fn conflicting_hover(
    hover: &Option<crate::Hover>,
    buffer: &Buffer,
    position: text::PointUtf16,
) -> bool {
    let Some(hover) = hover.as_ref().filter(|hover| hover.range.is_none()) else {
        return false;
    };
    let Some(crate::HoverBlock {
        kind: crate::HoverBlockKind::Code { language },
        text,
    }) = hover.contents.first()
    else {
        return false;
    };
    if language != "java" || text.starts_with('@') || text.contains(['\n', '{', '=']) {
        return false;
    }
    let snapshot = buffer.snapshot();
    let (word, _) = snapshot.surrounding_word(position, None);
    let identifier = snapshot.text_for_range(word).collect::<String>();
    if identifier.is_empty()
        || matches!(
            identifier.as_str(),
            "this" | "super" | "var" | "new" | "class"
        )
    {
        return false;
    }
    let segment = |ch: char| ch != '_' && ch != '$' && !ch.is_alphanumeric();
    if identifier.starts_with(char::is_numeric) || identifier.contains(segment) {
        return false;
    }
    let header = text
        .split_once('(')
        .map_or(text.as_str(), |(header, _)| header);
    if header.split(segment).any(|name| name == identifier) {
        return false;
    }
    // A qualified type or a Java field/method header names its subject.
    // Free-form descriptions and other hover encodings are not declarations.
    header.split_whitespace().next_back().is_some_and(|last| {
        !last.is_empty()
            && (header.contains('.') || header.contains(' '))
            && last
                .split('.')
                .all(|name| !name.is_empty() && !name.contains(segment))
    })
}

impl LspStore {
    pub(super) fn observe_java_trust(cx: &mut Context<Self>) {
        if let Some(trust) = TrustedWorktrees::try_get_global(cx) {
            cx.subscribe(&trust, |store, _, event, cx| {
                if let TrustedWorktreesEvent::Restricted(owner, _) = event
                    && *owner == store.worktree_store.downgrade()
                {
                    store.invalidate_java_classes();
                    cx.notify();
                }
            })
            .detach();
        }
    }

    pub(crate) fn bind_java_project(&mut self, project: WeakEntity<crate::Project>) {
        if let Some(local) = self.as_local_mut() {
            local.java.project = Some(project);
        }
    }

    pub(crate) fn invalidate_java_classes(&mut self) {
        if let Some(local) = self.as_local_mut() {
            local.java.open.clear();
            local.java.pending.clear();
        }
    }

    pub(crate) fn invalidate_java_classes_for(&mut self, server: LanguageServerId) {
        if let Some(local) = self.as_local_mut() {
            local.java.open.retain(|(id, _), _| *id != server);
            local.java.pending.retain(|(id, _), _| *id != server);
        }
    }

    pub(crate) fn java_debug_tools_initialized(&mut self, id: LanguageServerId) {
        if let Some(local) = self.as_local_mut() {
            local.java.debug_tools.insert(id);
        }
    }

    pub(crate) fn java_debug_tools_loaded(&self, id: LanguageServerId) -> bool {
        self.as_local()
            .is_some_and(|local| local.java.debug_tools.contains(&id))
    }

    pub(crate) fn trusted_jdt(
        &self,
        id: LanguageServerId,
        tree: WorktreeId,
        cx: &mut App,
    ) -> Result<Arc<LanguageServer>> {
        ensure!(
            self.downstream_client.is_none(),
            "Java archive navigation is local only"
        );
        let server = self
            .language_server_for_id(id)
            .filter(|server| server.name() == JDTLS)
            .context("Java language server is no longer running")?;
        let worktree = self
            .worktree_store
            .read(cx)
            .worktree_for_id(tree, cx)
            .context("Java worktree closed")?;
        let worktree = worktree.read(cx);
        ensure!(
            worktree.is_local() && worktree.is_visible() && !worktree.is_single_file(),
            "Expected a local Java project"
        );
        let trust =
            TrustedWorktrees::try_get_global(cx).context("Java navigation needs worktree trust")?;
        ensure!(
            trust.update(cx, |trust, cx| trust.can_trust(
                &self.worktree_store,
                tree,
                cx
            )),
            "Java worktree is restricted"
        );
        Ok(server)
    }

    pub(crate) fn java_class_origin(
        &self,
        buffer: &Entity<Buffer>,
    ) -> Option<(LanguageServerId, Uri, WorktreeId)> {
        let ((id, uri), _) = self
            .as_local()?
            .java
            .open
            .iter()
            .find(|(_, document)| document.buffer.entity_id() == buffer.entity_id())?;
        Some((
            *id,
            uri.clone(),
            self.language_server_statuses.get(id)?.worktree?,
        ))
    }

    pub fn is_java_class(&self, buffer: &Entity<Buffer>) -> bool {
        self.as_local()
            .is_some_and(|local| local.java.local_only.contains_key(&buffer.entity_id()))
    }

    pub fn java_class_title(&self, buffer: &Entity<Buffer>) -> Option<String> {
        self.as_local()?
            .java
            .document(buffer)
            .map(|doc| doc.title.clone())
    }

    pub(crate) fn compiled_java_selection(
        &self,
        buffer: &Entity<Buffer>,
        word: Option<&str>,
    ) -> Option<std::ops::Range<usize>> {
        let document = self.as_local()?.java.document(buffer)?;
        Some(document.compiled.as_ref()?.selection(word))
    }

    fn check_class_request(
        &self,
        key: &ClassKey,
        identity: &Arc<()>,
        tree: WorktreeId,
        server: &Arc<LanguageServer>,
        cx: &mut App,
    ) -> Result<()> {
        ensure!(
            self.as_local()
                .is_some_and(|local| local.java.pending_request(key, identity))
                && Arc::ptr_eq(server, &self.trusted_jdt(key.0, tree, cx)?),
            "Java class request expired"
        );
        Ok(())
    }

    pub(super) fn open_java_class(
        &mut self,
        uri: Uri,
        id: LanguageServerId,
        cx: &mut Context<Self>,
    ) -> Task<Result<Entity<Buffer>>> {
        let Some(tree) = self
            .language_server_statuses
            .get(&id)
            .and_then(|status| status.worktree)
        else {
            return Task::ready(Err(anyhow!("No local Java worktree for this class")));
        };
        self.open_java_class_for_tree(uri, id, tree, cx)
    }

    fn open_java_class_for_tree(
        &mut self,
        uri: Uri,
        id: LanguageServerId,
        tree: WorktreeId,
        cx: &mut Context<Self>,
    ) -> Task<Result<Entity<Buffer>>> {
        let load = self.load_java_class(uri, id, tree, cx);
        cx.spawn(async move |_, _| load?.await.map_err(|error| anyhow!("{error}")))
    }

    fn load_java_class(
        &mut self,
        uri: Uri,
        id: LanguageServerId,
        tree: WorktreeId,
        cx: &mut Context<Self>,
    ) -> Result<ClassLoad> {
        let title = class_title(&uri)?;
        let server = self.trusted_jdt(id, tree, cx)?;
        let key = (id, uri.clone());
        let languages = self.languages.clone();
        let local = self.as_local_mut().context("No local Java server")?;
        let fs = local.fs.clone();
        let java = &mut local.java;
        if let Some(document) = java.open.get(&key)
            && document.compiled.is_none()
            && let Some(buffer) = document.buffer.upgrade()
        {
            return Ok(Task::ready(Ok(buffer)).shared());
        }
        if let Some(load) = java.pending.get(&key) {
            return Ok(load.task.clone());
        }
        java.open.retain(|_, doc| doc.buffer.upgrade().is_some());
        ensure!(
            java.pending.len() < MAX_PENDING,
            "Too many pending Java class requests"
        );
        let identity = Arc::new(());
        let request = identity.clone();
        let project = java.project.clone();
        let task_key = key.clone();
        let load = cx
            .spawn(async move |store, cx| {
                let result = async {
                    // JDT's fallback may query Maven Central by JAR fingerprint even
                    // with Maven offline. Let JDT interpret Eclipse logical paths.
                    let attachment =
                        crate::java_project::source_attachment(&server, uri.as_str()).await?;
                    let owner = project.as_ref().and_then(WeakEntity::upgrade);
                    let source = attachment
                        .source_attachment_path
                        .as_deref()
                        .filter(|path| !path.as_os_str().is_empty());
                    let attached = if let Some(path) = source {
                        let resolved = owner.as_ref().and_then(|project| {
                            project.read_with(cx, |project, _| {
                                project
                                    .java_projects_for_worktree(tree)
                                    .find(|(server_id, _)| *server_id == id)?
                                    .1
                                    .snapshot()
                                    .map(|model| {
                                        model.resolve_source_path(&attachment.jar_path, path)
                                    })
                            })
                        });
                        attachment_exists(
                            &*fs,
                            resolved.as_deref().unwrap_or(path),
                            &attachment.jar_path,
                        )
                        .await
                    } else {
                        false
                    };
                    store.update(cx, |store, cx| {
                        store.check_class_request(&task_key, &request, tree, &server, cx)
                    })??;
                    let (response, compiled, title) = if attached {
                        let response = server
                            .request::<ClassFileContents>(
                                lsp::TextDocumentIdentifier { uri },
                                Duration::from_secs(30),
                            )
                            .await
                            .into_response()
                            .map_err(|_| anyhow!("JDT LS could not read this class"))?
                            .filter(|text| !text.trim().is_empty())
                            .context("No source available for this Java class")?;
                        (response, None, title)
                    } else {
                        let library = owner.as_ref().context("Java project closed")?.read_with(
                            cx,
                            |project, cx| {
                                compiled::Library::bind(
                                    project,
                                    tree,
                                    id,
                                    &uri,
                                    &attachment.jar_path,
                                    cx,
                                )
                            },
                        )?;
                        let (text, compiled) = cx.background_spawn(library.read()).await?;
                        let title = compiled.title();
                        (text, Some(compiled), title)
                    };
                    ensure!(
                        response.len() <= MAX_CLASS_BYTES && !response.contains('\0'),
                        "Invalid or oversized Java class content"
                    );
                    let language = languages
                        .language_for_name("Java")
                        .await
                        .context("Java language unavailable")?;
                    store.update(cx, |store, cx| {
                        store.check_class_request(&task_key, &request, tree, &server, cx)?;
                        if let Some(declaration) = &compiled {
                            owner
                                .as_ref()
                                .context("Java project closed")?
                                .read_with(cx, |project, cx| declaration.check(project, cx))?;
                        }
                        // Compiled declarations are derived locally. Re-read the verified
                        // entry on each navigation so replacing the JAR cannot revive an
                        // obsolete view; unchanged text can keep its existing editor.
                        let java = &mut store.as_local_mut().context("Java project closed")?.java;
                        if let Some(previous) = java.open.get_mut(&task_key)
                            && let Some(buffer) = previous.buffer.upgrade()
                            && previous.title == title
                            && buffer.read(cx).read_only()
                            && buffer.read(cx).text() == response
                        {
                            previous.compiled = compiled;
                            return anyhow::Ok(buffer);
                        }
                        // Registering in BufferStore would let a later collaboration
                        // session request archive text via OpenBufferById.
                        let buffer = cx.new(|cx| {
                            let mut buffer =
                                Buffer::local(response, cx).with_language(language, cx);
                            buffer.set_capability(Capability::ReadOnly, cx);
                            buffer
                        });
                        java.local_only.retain(|_, weak| weak.upgrade().is_some());
                        java.local_only
                            .insert(buffer.entity_id(), buffer.downgrade());
                        java.open.insert(
                            task_key.clone(),
                            ClassDocument {
                                buffer: buffer.downgrade(),
                                title,
                                compiled,
                            },
                        );
                        Ok(buffer)
                    })?
                }
                .await;
                if let Some(store) = store.upgrade() {
                    store.update(cx, |store, _| {
                        if let Some(local) = store.as_local_mut()
                            && local.java.pending_request(&task_key, &request)
                        {
                            local.java.pending.remove(&task_key);
                        }
                    });
                }
                result.map_err(|error: anyhow::Error| Arc::<str>::from(error.to_string()))
            })
            .shared();
        java.pending.insert(
            key,
            PendingClass {
                identity,
                task: load.clone(),
            },
        );
        Ok(load)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        Project,
        trusted_worktrees::{self, PathTrust},
    };
    use fs::FakeFs;
    use gpui::TestAppContext;
    use language::{Language, LanguageConfig};
    use lsp::{FakeLanguageServer, LanguageServerBinary};
    use settings::SettingsStore;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use util::path;

    #[test]
    fn annotation_processing_gradle_arguments_are_preserved_and_idempotent() {
        let mut settings = json!({"java":{"import":{"gradle":{"arguments":["--offline"]}}}});
        include_gradle_sources(&mut settings, "/adapter.gradle");
        include_gradle_sources(&mut settings, "/adapter.gradle");
        assert_eq!(
            settings.pointer("/java/import/gradle/arguments"),
            Some(&json!(["--offline", "--init-script", "/adapter.gradle"]))
        );
        for value in [
            json!({"enabled":false}),
            json!({"annotationProcessing":{"enabled":true}}),
        ] {
            let mut settings = json!({"java":{"import":{"gradle":value}}});
            let original = settings.clone();
            include_gradle_sources(&mut settings, "/adapter.gradle");
            assert_eq!(settings, original);
        }
    }

    #[test]
    fn java_settings_preserve_explicit_preferences_and_capabilities() {
        let mut settings = json!({"java":{"referencesCodeLens":{"enabled":false}, "settings":{"url":"file:///custom.prefs"},"configuration":{"runtimes":[{"name":"JavaSE-17"}]}}});
        configure(&mut settings, Some("file:///defaults.prefs"));
        assert_eq!(settings["java"]["symbols"]["includeGeneratedCode"], true);
        assert_eq!(
            settings["java"]["import"]["gradle"]["annotationProcessing"]["enabled"],
            false
        );
        let mut explicit = json!({"java":{"symbols":{"includeGeneratedCode":false},"import":{"gradle":{"annotationProcessing":{"enabled":true}}}}});
        configure(&mut explicit, None);
        assert_eq!(explicit["java"]["symbols"]["includeGeneratedCode"], false);
        assert_eq!(
            explicit["java"]["import"]["gradle"]["annotationProcessing"]["enabled"],
            true
        );
        assert_eq!(settings["java"]["settings"]["url"], "file:///custom.prefs");
        assert_eq!(settings["java"]["referencesCodeLens"]["enabled"], false);
        assert_eq!(
            settings["java"]["references"]["includeDecompiledSources"],
            false
        );
        assert_eq!(settings["java"]["signatureHelp"]["enabled"], true);
        let mut options = Some(
            json!({"extendedClientCapabilities":{"classFileContentsSupport":false,"generateToStringPromptSupport":false},"settings":{"java":{"signatureHelp":{"enabled":false}}}}),
        );
        initialize(&mut options, &settings);
        let options = options.expect("initialization");
        let capabilities = &options["extendedClientCapabilities"];
        assert_eq!(capabilities["generateToStringPromptSupport"], false);
        assert_eq!(capabilities["hashCodeEqualsPromptSupport"], true);
        assert_eq!(capabilities["generateDelegateMethodsPromptSupport"], true);
        assert_eq!(
            options["settings"]["java"]["signatureHelp"]["enabled"],
            false
        );
        assert_eq!(
            options["settings"]["java"]["configuration"]["runtimes"][0]["name"],
            "JavaSE-17"
        );
        assert_eq!(
            options["extendedClientCapabilities"]["classFileContentsSupport"],
            false
        );
        let mut options = None;
        initialize(&mut options, &settings);
        assert_eq!(
            options.expect("initialization")["extendedClientCapabilities"]["classFileContentsSupport"],
            true
        );
        let preferences = OnceLock::new();
        let url = preferences_url(&preferences).expect("compiler prefs");
        assert_eq!(
            url,
            preferences_url(&preferences).expect("reused compiler prefs")
        );
        let file = url::Url::parse(&url)
            .expect("url")
            .to_file_path()
            .expect("file");
        let text = std::fs::read_to_string(&file).expect("compiler settings");
        assert!(text.contains("unusedParameter=warning"));
        assert!(text.contains("unusedParameterWhenOverridingConcrete=disabled"));
        drop(preferences);
        assert!(!file.exists());
    }

    #[gpui::test]
    async fn java_classes_are_local_read_only_deduplicated_and_revocable(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let store = SettingsStore::test(cx);
            cx.set_global(store);
            trusted_worktrees::init(Default::default(), cx);
        });
        let fs = FakeFs::new(cx.executor());
        let root = Path::new(path!("/workspace"));
        fs.insert_tree(root, json!({"classes.jar":"","sources.jar":""}))
            .await;
        let project = Project::test_with_worktree_trust(fs.clone(), [root], cx).await;
        let (tree, worktrees, store) = project.read_with(cx, |project, cx| {
            project.languages().add(Arc::new(Language::new(
                LanguageConfig {
                    name: "Java".into(),
                    ..Default::default()
                },
                None,
            )));
            (
                project
                    .worktrees(cx)
                    .next()
                    .expect("worktree")
                    .read(cx)
                    .id(),
                project.worktree_store(),
                project.lsp_store(),
            )
        });
        let trust = cx.update(|cx| TrustedWorktrees::try_get_global(cx).expect("trust"));
        let paths = collections::HashSet::from_iter([PathTrust::Worktree(tree)]);
        let id = LanguageServerId(965);
        let (client, fake) = FakeLanguageServer::new(
            id,
            LanguageServerBinary {
                path: "jdtls".into(),
                arguments: vec![],
                env: None,
            },
            "jdtls".into(),
            Default::default(),
            &mut cx.to_async(),
        );
        store.update(cx, |store, cx| {
            store.register_supplementary_language_server_for_test(id, JDTLS, Arc::new(client), cx)
        });
        let attached = Arc::new(AtomicBool::new(false));
        let calls = Arc::new(AtomicUsize::new(0));
        fake.set_request_handler::<lsp::request::ExecuteCommand,_,_>({
            let attached = attached.clone();
            move |params,_| {
                assert_eq!(params.command,"java.project.resolveSourceAttachment");
                let attachment = attached.load(Ordering::SeqCst).then(|| root.join("sources.jar"));
                async move {Ok(Some(json!({"attributes":{"jarPath":root.join("classes.jar"),"sourceAttachmentPath":attachment}})))}
            }
        });
        fake.set_request_handler::<ClassFileContents, _, _>({
            let calls = calls.clone();
            move |params, _| {
                assert_eq!(params.uri.scheme(), "jdt");
                calls.fetch_add(1, Ordering::SeqCst);
                async { Ok(Some("Factory".to_string())) }
            }
        });
        let uri: Uri = "jdt://contents/classes.jar/org.example/Factory.java?=project/classes.jar%3Corg.example%28Factory.class".parse().expect("class URI");
        let load = |cx: &mut TestAppContext| {
            store.update(cx, |store, cx| {
                store.open_java_class_for_tree(uri.clone(), id, tree, cx)
            })
        };
        assert!(load(cx).await.is_err());
        trust.update(cx, |trust, cx| trust.trust(&worktrees, paths.clone(), cx));
        assert!(load(cx).await.is_err());
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        attached.store(true, Ordering::SeqCst);
        let (first, second) = (load(cx), load(cx));
        let buffer = first.await.expect("attached");
        assert_eq!(buffer, second.await.expect("shared"));
        assert_eq!(buffer, load(cx).await.expect("reused"));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        project.read_with(cx, |project, cx| {
            assert_eq!(buffer.read(cx).capability(), Capability::ReadOnly);
            assert!(
                project
                    .buffer_store()
                    .read(cx)
                    .get(buffer.read(cx).remote_id())
                    .is_none()
            );
            assert_eq!(
                store.read(cx).java_class_title(&buffer).as_deref(),
                Some("Factory.java · classes.jar")
            );
        });
        let action = crate::CodeAction {
            server_id: id,
            range: buffer.read_with(cx, |buffer, _| {
                text::Anchor::min_max_range_for_buffer(buffer.remote_id())
            }),
            lsp_action: crate::LspAction::CodeLens(lsp::CodeLens {
                range: lsp::Range::default(),
                command: None,
                data: Some(json!({"uri":uri})),
            }),
            resolved: false,
        };
        assert!(!store.read_with(cx, |store, _| store.can_share_code_action(&action)));
        project
            .update(cx, |project, cx| project.shared(73, cx))
            .expect("local test share");
        assert!(load(cx).await.is_err());
        project
            .update(cx, |project, cx| project.unshare(cx))
            .expect("unshare");
        assert_eq!(buffer, load(cx).await.expect("navigation restored"));
        store.update(cx, |store, _| store.invalidate_java_classes());
        let pending = load(cx);
        store.update(cx, |store, _| store.invalidate_java_classes());
        assert!(pending.await.is_err());
        assert!(store.read_with(cx, |store, _| store.is_java_class(&buffer)));
        assert!(
            store
                .read_with(cx, |store, _| store.java_class_title(&buffer))
                .is_none()
        );
        trust.update(cx, |trust, cx| {
            trust.restrict(worktrees.downgrade(), paths, cx)
        });
        assert!(load(cx).await.is_err());
        assert!(
            !attachment_exists(&*fs, &root.join("absent.jar"), &root.join("classes.jar")).await
        );
    }
}
