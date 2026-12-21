use crate::{Project, java_runtime::JDTLS};
use anyhow::{Context as _, Result, ensure};
use gpui::{App, Entity};
use lsp::{FakeLanguageServer, LanguageServerBinary};
use serde_json::{Value, json};
use settings::WorktreeId;
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::Arc,
};
use url::Url;
use util::{paths::SanitizedPath, rel_path::RelPath};

pub const BEAN_PROBE: &str = "application/src/main/java/sample/BeanProbe.java";

pub const APPLICATION: &str =
    "application/src/main/java/com/example/multimodule/application/DemoApplication.java";
pub const SERVICE: &str = "library/src/main/java/com/example/multimodule/service/MyService.java";
pub const PROPERTIES: &str = "application/src/main/resources/application.properties";

pub fn selected_path(key: &str) -> Result<PathBuf> {
    let path = PathBuf::from(std::env::var_os(key).with_context(|| format!("Set {key}"))?);
    ensure!(path.is_absolute(), "Expected an absolute path for {key}");
    Ok(
        SanitizedPath::new(&path.canonicalize().with_context(|| key.to_owned())?)
            .as_path()
            .to_owned(),
    )
}

fn relocate(path: &mut Value, root: &Path) -> Result<()> {
    let relative = path
        .as_str()
        .and_then(|path| path.strip_prefix("/project/"))
        .context("Expected a recorded JDT source or output path")?;
    *path = json!(root.join(relative));
    Ok(())
}

/// Attach JDT's recorded Maven import to the disposable copy at `root`.
/// Keep the returned peer alive until Spring has finished querying Java symbols.
pub fn recorded_jdt(
    root: &Path,
    fixture: &Path,
    project_jdk: &Path,
    project: &Entity<Project>,
    tree: WorktreeId,
    cx: &mut App,
) -> Result<FakeLanguageServer> {
    let repository = selected_path("MAVEN_REPO_LOCAL")?;
    let classpaths: BTreeMap<String, Vec<String>> = serde_json::from_slice(
        &std::fs::read(fixture.with_file_name("classpaths.json"))
            .context("Expected classpaths.json next to the Spring Guides complete directory")?,
    )?;
    let mut recording =
        serde_json::from_str::<Value>(include_str!("../java_project/jdt_responses.json"))?["maven"]
            .take();
    let mut sources = recording["sourcePaths"].take();
    for source in sources["data"].as_array_mut().context("JDT sources")? {
        relocate(&mut source["path"], root)?;
    }
    let mut modules = BTreeMap::new();
    for name in ["library", "application"] {
        let mut module = recording["entries"][format!("file:/project/{name}/")].take();
        module["org.eclipse.jdt.ls.core.vm.location"] = json!(project_jdk);
        relocate(&mut module["org.eclipse.jdt.ls.core.outputPath"], root)?;
        let entries = module["org.eclipse.jdt.ls.core.classpathEntries"]
            .as_array_mut()
            .context("JDT classpath entries")?;
        // The checked-in capture omits most JARs. Restore the full per-consumer
        // binary classpath without replacing JDT's project edges with class files.
        entries.retain(|entry| entry["kind"] != 1);
        for entry in entries.iter_mut().filter(|entry| entry["kind"] == 3) {
            relocate(&mut entry["path"], root)?;
            if let Some(output) = entry.get_mut("output") {
                relocate(output, root)?;
            }
        }
        let main = classpaths
            .get(&format!("{name}-main"))
            .context("main classpath")?;
        let tests = classpaths
            .get(&format!("{name}-test"))
            .context("test classpath")?;
        for path in tests {
            let Some(relative) = path.strip_prefix("repository/") else {
                continue;
            };
            let binary = repository.join(RelPath::from_unix_str(relative)?.as_std_path());
            ensure!(
                binary.is_file()
                    && SanitizedPath::new(&binary.canonicalize()?)
                        .as_path()
                        .starts_with(&repository),
                "Missing or external Maven dependency: {relative}"
            );
            let scope = if main.contains(path) {
                "compile"
            } else {
                "test"
            };
            entries.push(json!({"kind":1, "path":binary, "attributes":{"maven.scope":scope}}));
        }
        let uri = Url::from_directory_path(root.join(name))
            .ok()
            .context("module URI")?;
        modules.insert(uri.to_string(), module);
    }
    let projects = modules.keys().cloned().collect::<Vec<_>>();
    let mut all = projects.clone();
    all.push(
        Url::from_directory_path(root)
            .ok()
            .context("reactor URI")?
            .to_string(),
    );
    let id = project.read(cx).languages().next_language_server_id();
    let (client, peer) = FakeLanguageServer::new(
        id,
        LanguageServerBinary {
            path: "jdtls".into(),
            arguments: vec![],
            env: None,
        },
        "jdtls".to_string(),
        Default::default(),
        &mut cx.to_async(),
    );
    // Visual dashboard tests use the compiled, read-only Spring Guides fixture.
    // Rebuilds and the real JDT classpath are checked by real_dashboard.
    enum FixtureBuild {}
    impl lsp::request::Request for FixtureBuild {
        type Params = Vec<bool>;
        type Result = i32;
        const METHOD: &'static str = "java/buildWorkspace";
    }
    // CompilePath excludes runtime-only libraries such as LatencyUtils.
    // Replay the actual JDT runtime request when exercising Boot launches.
    let runtime = if let Some(file) = std::env::var_os("LUMA_BOOT_JDT_RECORDING") {
        let recording: Value = serde_json::from_slice(&std::fs::read(file)?)?;
        let paths = recording["modules"]
            .as_array()
            .context("Missing JDT modules")?
            .iter()
            .find(|module| {
                module["runtime"]["projectRoot"] == "file:/isolated/complete/application"
            })
            .context("Missing recorded Spring application")?["runtime"]["classpaths"]
            .as_array()
            .context("Missing JDT runtime")?;
        let mut resolved = Vec::new();
        for path in paths {
            let path = path.as_str().context("Missing JDT runtime entry")?;
            let actual = if let Some(relative) = path.strip_prefix("/isolated/complete/") {
                root.join(RelPath::from_unix_str(relative)?.as_std_path())
            } else {
                let relative = path
                    .strip_prefix("/isolated/home/.m2/repository/")
                    .context("Unknown classpath entry")?;
                repository.join(RelPath::from_unix_str(relative)?.as_std_path())
            };
            ensure!(
                actual.canonicalize()? == actual,
                "Missing or linked runtime entry"
            );
            resolved.push(actual);
        }
        ensure!(
            resolved.len() == 40,
            "Expected all application runtime entries"
        );
        Some(resolved)
    } else {
        None
    };
    let application = Url::from_directory_path(root.join("application"))
        .ok()
        .context("Application module")?;
    let uri = Url::from_file_path(root.join(APPLICATION))
        .map_err(|_| anyhow::anyhow!("Application path"))?;
    let compiled = root.join(
        "application/target/classes/com/example/multimodule/application/DemoApplication.class",
    );
    peer.set_request_handler::<FixtureBuild, _, _>(move |params, _| {
        let exists = compiled.is_file();
        async move {
            ensure!(
                params == [false] && exists,
                "Missing precompiled application fixture"
            );
            Ok(1)
        }
    });
    peer.set_request_handler::<lsp::request::ExecuteCommand, _, _>(move |request, _| {
        let reply = match request.command.as_str() {
            "java.project.getAll" if request.arguments.is_empty() => Some(json!(projects)),
            "java.project.getAll" => Some(json!(all)),
            "java.project.listSourcePaths" => Some(sources.clone()),
            "java.project.getClasspaths" if request.arguments.first().and_then(Value::as_str)==Some(uri.as_str())=>{
                runtime.as_ref().map(|paths|json!({"projectRoot":application.as_str(),"classpaths":paths,"modulepaths":[]}))
            },
            "java.project.getSettings" => request
                .arguments
                .first()
                .and_then(Value::as_str)
                .and_then(|uri| modules.get(uri))
                .cloned(),
            _ => None,
        };
        async move { Ok(Some(reply.context("Unrecorded JDT request")?)) }
    });

    let mut graph_symbols = BTreeMap::new();
    if let Some(folder) = std::env::var_os("LUMA_SPRING_BEAN_PROBE") {
        let dir = PathBuf::from(folder);
        ensure!(
            root.join(BEAN_PROBE).is_file() && dir.is_absolute(),
            "Missing Java source or JDT recording"
        );
        for (source, name) in [
            (BEAN_PROBE, "probe/symbols.json"),
            (APPLICATION, "application-symbols.json"),
            (SERVICE, "library-symbols.json"),
        ] {
            let recording: Value = serde_json::from_slice(&std::fs::read(dir.join(name))?)?;
            ensure!(recording.is_array(), "Expected JDT document symbols");
            graph_symbols.insert(root.join(source), recording);
        }
    }
    let application = root.join(APPLICATION);
    peer.set_request_handler::<lsp::request::DocumentSymbolRequest, _, _>(move |request, _| {
        let document = request.text_document.uri.to_file_path().ok();
        let matches = document.as_ref() == Some(&application);
        let symbols = document
            .as_ref()
            .and_then(|path| graph_symbols.get(path))
            .cloned();
        async move {
            if let Some(symbols) = symbols {
                return Ok(serde_json::from_value(symbols)?);
            }
            if !matches {
                return Ok(None);
            }
            let class = lsp::Range::new(lsp::Position::new(10, 13), lsp::Position::new(10, 28));
            let main = lsp::Range::new(lsp::Position::new(23, 20), lsp::Position::new(23, 24));
            Ok(serde_json::from_value(json!([{
                "kind":5, "name":"DemoApplication", "range":class, "selectionRange":class,
                "children":[{"kind":6, "name":"main(String[])", "detail":" : void",
                    "range":main, "selectionRange":main}]
            }]))?)
        }
    });
    let provider = serde_json::from_value(json!({
        "full":true, "legend":{
            "tokenTypes":["method"],
            "tokenModifiers":["abstract","static","readonly","deprecated","declaration","documentation","public"]
        }
    }))?;
    client
        .update_capabilities(|capabilities| capabilities.semantic_tokens_provider = Some(provider));
    peer.set_request_handler::<lsp::SemanticTokensFullRequest, _, _>(|_, _| async {
        Ok(Some(
            lsp::SemanticTokens {
                data: vec![23, 20, 4, 0, 82],
                ..Default::default()
            }
            .into(),
        ))
    });
    let client = Arc::new(client);
    project.update(cx, |project, cx| {
        project.lsp_store().update(cx, |store, cx| {
            store.register_supplementary_language_server_for_test(id, JDTLS, client.clone(), cx)
        });
        project.attach_java_project(tree, client, cx);
    });
    Ok(peer)
}
