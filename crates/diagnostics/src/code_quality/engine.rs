use super::{FileResult, Issue};
use anyhow::{Context as _, Result, bail, ensure};
use futures_lite::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, io::BufReader};
use ring::digest;
use serde::Deserialize;
use std::{
    collections::BTreeMap,
    env, fs,
    io::Read as _,
    path::{Component, Path, PathBuf},
    process::{Command, Stdio},
};
use util::process::Child;

#[derive(Deserialize)]
struct Manifest {
    version: u32,
    files: BTreeMap<String, String>,
}
#[derive(Deserialize)]
struct ComponentPin {
    output: String,
    sha256: String,
    #[serde(default)]
    optional: bool,
}

#[derive(Deserialize)]
struct Response {
    id: u64,
    issues: Vec<Issue>,
    error: Option<String>,
    degraded: Option<String>,
}

fn verify(root: &Path) -> Result<()> {
    let manifest: Manifest =
        serde_json::from_slice(&fs::read(root.join("manifest.json")).context(ui::t(
            "Code Quality components missing. Repair the installation",
        ))?)?;
    ensure!(
        manifest.version == 1,
        ui::t("Unsupported Code Quality bundle version")
    );
    let pins: Vec<ComponentPin> = serde_json::from_str(include_str!(
        "../../../../tooling/code_quality/components.json"
    ))?;
    for pin in &pins {
        if pin.optional && !root.join(&pin.output).exists() {
            continue;
        }
        ensure!(
            manifest.files.get(&pin.output) == Some(&pin.sha256),
            "Analyzer missing or incompatible: {}",
            pin.output
        );
    }
    for path in ["bridge.jar", java_path(), node_path()] {
        ensure!(
            manifest.files.contains_key(path),
            "Missing component: {path}"
        );
    }
    for entry in fs::read_dir(root.join("analyzers"))? {
        let name = format!("analyzers/{}", entry?.file_name().to_string_lossy());
        if name.ends_with(".jar") {
            ensure!(
                pins.iter().any(|pin| pin.output == name),
                "Unexpected analyzer"
            );
        }
    }
    let mut chunk = vec![0u8; 128 * 1024];
    for (name, expected) in manifest.files {
        let path = root.join(&name);
        ensure!(
            Path::new(&name)
                .components()
                .all(|part| matches!(part, Component::Normal(_)))
                && path.canonicalize()?.starts_with(root),
            "Invalid component path"
        );
        let mut digest = digest::Context::new(&digest::SHA256);
        let mut file = fs::File::open(path)?;
        loop {
            let size = file.read(&mut chunk)?;
            if size == 0 {
                break;
            }
            digest.update(&chunk[..size]);
        }
        let actual = digest
            .finish()
            .as_ref()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        ensure!(actual == expected, "Damaged Code Quality component: {name}");
    }
    Ok(())
}

fn java_path() -> &'static str {
    if cfg!(windows) {
        "jre/bin/java.exe"
    } else {
        "jre/bin/java"
    }
}
fn node_path() -> &'static str {
    if cfg!(windows) {
        "node/bin/node.exe"
    } else {
        "node/bin/node"
    }
}

fn bundle_dir() -> Result<PathBuf> {
    let exe = env::current_exe()?;
    let dir = exe.parent().context("Unknown executable location")?;
    #[cfg(target_os = "macos")]
    if dir.ends_with("Contents/MacOS") {
        return Ok(dir.join("../Resources/code-quality"));
    }
    #[cfg(test)]
    if let Some(path) = env::var_os("LUMA_TEST_QUALITY_BUNDLE") {
        return Ok(path.into());
    }
    Ok(dir.join("code-quality"))
}

pub(super) fn optional_analyzers() -> (bool, bool) {
    let Ok(root) = bundle_dir() else {
        return (false, false);
    };
    (
        root.join("analyzers/sonarhtml.jar").is_file(),
        root.join("analyzers/sonariac.jar").is_file(),
    )
}

pub(super) struct Engine {
    child: Child,
    replies: BufReader<smol::process::ChildStdout>,
    _cache: tempfile::TempDir,
    pub heap: u32,
}

impl Drop for Engine {
    fn drop(&mut self) {
        if let Err(error) = self.child.kill() {
            log::warn!("Code Quality shutdown: {error}");
        }
    }
}

impl Engine {
    fn start(heap: u32) -> Result<Self> {
        let root = bundle_dir()?.canonicalize().context(ui::t(
            "Missing Code Quality bundle. Repair the installation",
        ))?;
        verify(&root)?;
        let cache_dir = paths::temp_dir().join("code-quality");
        fs::create_dir_all(&cache_dir)?;
        let cache = tempfile::Builder::new()
            .prefix("core-10-")
            .tempdir_in(cache_dir)?;
        let cwd = cache.path();
        let mut command = Command::new(root.join(java_path()));
        command.current_dir(cwd).env_clear();
        for key in ["SystemRoot", "WINDIR", "LANG", "LC_ALL"] {
            if let Some(value) = env::var_os(key) {
                command.env(key, value);
            }
        }
        for key in ["HOME", "USERPROFILE", "TEMP", "TMP", "TMPDIR"] {
            command.env(key, cwd);
        }
        command
            .env(
                "PATH",
                env::join_paths([root.join("node/bin"), root.join("jre/bin")])?,
            )
            .args([
                "-Dfile.encoding=UTF-8",
                "-Djava.awt.headless=true",
                "-Dsonarlint.telemetry.disabled=true",
                "-Dsonarlint.monitoring.enabled=false",
                "-Dsonarlint.ondemand.url=",
                "-XX:ActiveProcessorCount=2",
            ])
            .arg(format!("-Duser.home={}", cwd.display()))
            .arg(format!("-Djava.io.tmpdir={}", cwd.display()))
            .arg(format!("-Xmx{heap}m"))
            .arg("-cp")
            .arg(env::join_paths([
                root.join("bridge.jar"),
                root.join("server/sonarlint-ls.jar"),
            ])?)
            .arg("LumaAnalyzer")
            .arg(root.join("analyzers"))
            .arg(cwd)
            .arg(root.join(node_path()));
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt as _;
            command.creation_flags(0x08000000);
        }
        let mut child = Child::spawn(command, Stdio::piped(), Stdio::piped(), Stdio::null())
            .map_err(|_| anyhow::anyhow!(ui::t("Cannot start Code Quality runtime")))?;
        let stdout = child.stdout.take().context("Missing engine output")?;
        Ok(Self {
            child,
            replies: BufReader::new(stdout),
            _cache: cache,
            heap,
        })
    }

    async fn exchange(&mut self, request: &[u8], id: u64) -> Result<Response> {
        let stdin = self.child.stdin.as_mut().context("Missing engine input")?;
        stdin.write_all(request).await?;
        stdin.flush().await?;
        const LIMIT: u64 = 32 * 1024 * 1024;
        let mut line = Vec::new();
        (&mut self.replies)
            .take(LIMIT)
            .read_until(b'\n', &mut line)
            .await?;
        ensure!(
            line.last() == Some(&b'\n'),
            "Engine exited or response exceeded limit"
        );
        let response: Response =
            serde_json::from_slice(&line).context("Invalid Code Quality reply")?;
        ensure!(response.id == id, "Out-of-order Code Quality response");
        Ok(response)
    }

    pub async fn analyze<T: Future<Output = ()>>(
        mut engine: Option<Self>,
        heap: u32,
        request: serde_json::Value,
        id: u64,
        timeout: impl Fn() -> T,
    ) -> (Option<Self>, Result<FileResult>) {
        let digest = request
            .get("text")
            .and_then(|value| value.as_str())
            .map(|text| digest::digest(&digest::SHA256, text.as_bytes()));
        let mut bytes = request.to_string().into_bytes();
        drop(request);
        bytes.push(b'\n');
        for attempt in 0..=1 {
            if engine.as_ref().is_none_or(|engine| engine.heap != heap) {
                engine = match Self::start(heap) {
                    Ok(new) => Some(new),
                    Err(error) => return (None, Err(error)),
                };
            }
            let Some(mut process) = engine.take() else {
                break;
            };
            let reply = futures_lite::future::race(process.exchange(&bytes, id), async {
                timeout().await;
                bail!(ui::t("Code Quality timed out"))
            })
            .await;
            match reply {
                Ok(response) => {
                    let result = match response.error {
                        Some(error) => Err(anyhow::anyhow!(error)),
                        None => Ok(FileResult {
                            digest,
                            issues: response.issues,
                            degraded: response.degraded,
                            ..Default::default()
                        }),
                    };
                    return (Some(process), result);
                }
                Err(error) if attempt == 1 => return (None, Err(error)),
                Err(_) => log::warn!("Code Quality engine unavailable, retrying once"),
            }
        }
        (
            None,
            Err(anyhow::anyhow!(ui::t("Code Quality engine unavailable"))),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "requires compiled Spring gs-multi-module, LUMA_TEST_QUALITY_BUNDLE, MAVEN_REPO_LOCAL and JAVA_8_HOME"]
    fn code_quality_real_java8_spring_modules() -> Result<()> {
        let root = PathBuf::from(env::var("LUMA_TEST_SPRING_ROOT")?).canonicalize()?;
        let root = util::paths::SanitizedPath::new(&root).as_path();
        let properties = project::java_runtime::JavaHomes::default().analysis_properties(root);
        ensure!(properties.contains_key("luma.jdk.8"));
        ensure!(properties.contains_key("luma.maven.repository"));
        let cases: [(&str, &[u32]); 5] = [
            (
                "application/src/main/java/com/example/multimodule/application/DemoApplication.java",
                &[],
            ),
            (
                "library/src/test/java/com/example/multimodule/service/MyServiceTest.java",
                &[12, 18],
            ),
            (
                "library/src/main/java/com/example/multimodule/service/MyService.java",
                &[],
            ),
            (
                "application/src/test/java/com/example/multimodule/application/DemoApplicationTest.java",
                &[13, 19],
            ),
            (
                "library/src/main/java/com/example/multimodule/service/ServiceProperties.java",
                &[],
            ),
        ];
        smol::block_on(async {
            let mut engine = None;
            for (index, (relative, expected)) in cases.iter().chain(cases.iter().rev()).enumerate()
            {
                let path = root.join(relative);
                let id = index as u64;
                let request = serde_json::json!({
                    "id": id, "root": root, "path": path, "text": fs::read_to_string(&path)?,
                    "language": "java", "test": super::super::is_test_file(root, &path),
                    "properties": properties,
                    "rules": {"java:S5786":{"enabled":true}, "java:S2699":{"enabled":true}}
                });
                let (process, response) =
                    Engine::analyze(engine, 512, request, id, std::future::pending).await;
                engine = process;
                let result = response?;
                assert_eq!(result.degraded, None, "{relative}");
                let mut lines = Vec::new();
                for issue in result.issues {
                    assert_eq!(issue.rule, "java:S5786", "{relative}");
                    lines.push(issue.range[0] + 1);
                }
                lines.sort_unstable();
                assert_eq!(lines, *expected, "{relative}");
            }
            Ok(())
        })
    }

    #[test]
    fn rejects_incompatible_and_incomplete_manifests() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let manifest = dir.path().join("manifest.json");
        assert!(verify(dir.path()).is_err());
        fs::write(&manifest, r#"{"version":2,"files":{}}"#)?;
        assert!(verify(dir.path()).is_err());
        fs::write(&manifest, r#"{"version":1,"files":{}}"#)?;
        assert!(verify(dir.path()).is_err());
        Ok(())
    }

    #[test]
    #[ignore = "requires LUMA_TEST_QUALITY_BUNDLE pointing to an offline component bundle"]
    fn code_quality_real_engine_recovers_and_rechecks() -> Result<()> {
        let root = tempfile::tempdir()?;
        let file = root.path().join("test.py");
        let text = "print('😀') # trailing comment\n";
        fs::write(&file, text)?;
        let request = |id, enabled| {
            serde_json::json!({"id":id,"root":root.path(),"path":file,"text":text,
            "language":"py","test":false,"properties":{},"rules":{"python:S139":{"enabled":enabled}}})
        };
        smol::block_on(async {
            let (engine, result) =
                Engine::analyze(None, 512, request(1, true), 1, std::future::pending).await;
            let result = result?;
            let finding = result
                .issues
                .iter()
                .find(|issue| issue.rule == "python:S139")
                .context("Expected python:S139")?;
            assert_eq!(finding.range, [0, 12, 0, 30]);
            assert_eq!(
                finding
                    .fixes
                    .first()
                    .context("missing quick fix")?
                    .edits
                    .len(),
                2
            );
            let mut engine = engine.context("engine")?;
            engine.child.kill()?;
            engine.child.status().await?;
            let (engine, result) = Engine::analyze(
                Some(engine),
                512,
                request(2, false),
                2,
                std::future::pending,
            )
            .await;
            assert!(engine.is_some());
            assert!(
                result?
                    .issues
                    .iter()
                    .all(|issue| issue.rule != "python:S139")
            );
            Ok(())
        })
    }
}
