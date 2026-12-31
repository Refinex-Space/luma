use super::*;
use crate::java_runtime::JdkSource;
use futures::io::{AsyncReadExt as _, AsyncWriteExt as _};
use std::{ffi::OsString, io::Read, time::Duration};
use util::command::{Stdio, new_command};

#[derive(Clone, Copy)]
pub(super) enum Reader {
    Class,
    Persistence,
    Recording,
    Diagnostic,
}

pub(super) fn select(
    settings: &settings::JdkSettingsContent,
    roots: &[PathBuf],
    reader: Reader,
) -> Result<JdkInstallation> {
    let inventory = java_runtime::scan_jdks(settings, roots);
    inventory
        .installations
        .into_iter()
        .filter(|jdk| match reader {
            Reader::Class => jdk.major >= 24,
            Reader::Persistence => jdk.major >= 25,
            Reader::Recording => jdk.major >= 21,
            Reader::Diagnostic => jdk.major >= 17 && program(jdk, "jcmd").is_ok(),
        })
        .min_by_key(|jdk| {
            (
                jdk.source != JdkSource::Bundled,
                jdk.major != 25,
                std::cmp::Reverse(jdk.major),
            )
        })
        .context(match reader {
            Reader::Persistence => i18n::t("Java persistence analysis requires JDK 25 or newer."),
            Reader::Diagnostic => i18n::t("Add a JDK 17 or newer with jcmd in JDK Manager."),
            Reader::Recording => i18n::t("Add a JDK 21 or newer in JDK Manager to read flight recordings."),
            Reader::Class => i18n::t("Select a compatible JDK in JDK Manager. Class inspection requires JDK 24 or newer."),
        })
}

fn program(jdk: &JdkInstallation, name: &str) -> Result<PathBuf> {
    let executable = jdk
        .home
        .join("bin")
        .join(format!("{name}{}", std::env::consts::EXE_SUFFIX));
    let path = executable
        .canonicalize()
        .ok()
        .context(i18n::t("Required JDK tool not found"))?;
    let path = SanitizedPath::new(&path).as_path();
    ensure!(
        path.starts_with(&jdk.home) && path.is_file(),
        "{}",
        i18n::t("Required JDK tool not found")
    );
    Ok(path.to_owned())
}

pub(super) fn isolated() -> Result<tempfile::TempDir> {
    let mut directory = tempfile::Builder::new();
    directory.prefix("luma-jvm-");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        directory.permissions(std::fs::Permissions::from_mode(0o700));
    }
    directory
        .tempdir()
        .context(i18n::t("Cannot prepare a private JVM inspection directory"))
}

pub(super) struct Invocation<'a> {
    pub jdk: &'a JdkInstallation,
    pub tool: &'static str,
    pub directory: &'a Path,
    pub args: Vec<OsString>,
    pub input: Option<&'a [u8]>,
    pub limit: usize,
    pub seconds: u64,
}

impl Invocation<'_> {
    pub async fn run(
        self,
        cancel: &Cancel,
        executor: &gpui::BackgroundExecutor,
    ) -> Result<Vec<u8>> {
        check(cancel)?;
        let mut cmd = new_command(program(self.jdk, self.tool)?);
        cmd.current_dir(self.directory).env_clear();
        for key in ["SystemRoot", "WINDIR"] {
            if let Some(value) = std::env::var_os(key) {
                cmd.env(key, value);
            }
        }
        for key in [
            "HOME",
            "USERPROFILE",
            "XDG_CACHE_HOME",
            "TMPDIR",
            "TEMP",
            "TMP",
        ] {
            cmd.env(key, self.directory);
        }
        cmd.env("JAVA_HOME", &self.jdk.home)
            .env("PATH", self.jdk.home.join("bin"))
            .env("LANG", "C")
            .env("LC_ALL", "C");
        let prefix = if self.tool == "java" { "" } else { "-J" };
        for option in [
            "-Xms16m",
            "-Xmx384m",
            "-XX:ActiveProcessorCount=2",
            "-XX:+DisableAttachMechanism",
            "-XX:-UsePerfData",
            "-Djava.awt.headless=true",
            "-Duser.language=en",
            "-Duser.country=US",
            "-Dfile.encoding=UTF-8",
            "-Dstdout.encoding=UTF-8",
        ] {
            cmd.arg(format!("{prefix}{option}"));
        }
        for key in ["-Duser.home=", "-Djava.io.tmpdir="] {
            let mut option = OsString::from(format!("{prefix}{key}"));
            option.push(self.directory);
            cmd.arg(option);
        }
        check(cancel)?;
        let mut child = cmd
            .args(&self.args)
            .kill_on_drop(true)
            .stdin(if self.input.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .ok()
            .context(i18n::t("Could not start the JDK tool"))?;
        let mut reader = child
            .stdout
            .take()
            .context("Missing JVM output pipe")?
            .take((self.limit + 1) as u64);
        let operation = async {
            if let Some(bytes) = self.input {
                let mut writer = child.stdin.take().context("Missing JVM input pipe")?;
                for part in bytes.chunks(32768) {
                    check(cancel)?;
                    writer.write_all(part).await.context("JVM input rejected")?;
                }
            }
            let mut output = Vec::new();
            reader.read_to_end(&mut output).await?;
            ensure!(
                output.len() <= self.limit,
                "{}",
                i18n::t("JVM report exceeds the output limit")
            );
            ensure!(
                child.status().await?.success(),
                "{}",
                match self.tool {
                    "java"
                        if self
                            .args
                            .iter()
                            .any(|arg| Path::new(arg).ends_with("OrmReader.java")) =>
                        i18n::t("The JDK could not inspect persistence declarations."),
                    "java" if self.input.is_some() =>
                        i18n::t("Invalid, truncated or unsupported class file"),
                    "java" => i18n::t("Invalid, incomplete or unsupported flight recording"),
                    _ => i18n::t("The JVM rejected the diagnostic request"),
                }
            );
            check(cancel)?;
            Ok(output)
        };
        let watch = async {
            let timeout = executor.timer(Duration::from_secs(self.seconds));
            futures::pin_mut!(timeout);
            loop {
                check(cancel)?;
                let step = executor.timer(Duration::from_millis(60));
                futures::pin_mut!(step);
                if let futures::future::Either::Left(_) =
                    futures::future::select(timeout.as_mut(), step).await
                {
                    anyhow::bail!("{}", i18n::t("JVM analysis timed out"));
                }
            }
        };
        smol::future::race(operation, watch).await
    }
}

pub(super) async fn inspect(
    bytes: &[u8],
    release: u16,
    jdk: &JdkInstallation,
    cancel: &Cancel,
    executor: &gpui::BackgroundExecutor,
) -> Result<classfile::Decoded> {
    let home = isolated()?;
    let source = home.path().join("ClassInspector.java");
    std::fs::write(&source, include_str!("ClassInspector.java"))?;
    // Source launch compiles only Luma's embedded helper. The project is not
    // on the tool's classpath and the class being examined arrives on stdin.
    let data = Invocation {
        jdk,
        tool: "java",
        directory: home.path(),
        args: vec![
            "--source".into(),
            "24".into(),
            source.into_os_string(),
            release.to_string().into(),
        ],
        input: Some(bytes),
        limit: 9 * 1024 * 1024,
        seconds: 30,
    }
    .run(cancel, executor)
    .await?;
    serde_json::from_slice(&data).context(i18n::t("Invalid class inspection result"))
}

#[derive(Deserialize)]
struct Recording {
    sections: Vec<Section>,
    omitted: usize,
}

struct RecordingCopy(Option<tempfile::TempDir>);

impl RecordingCopy {
    fn close(&mut self) -> Result<()> {
        if let Some(directory) = self.0.take() {
            directory
                .close()
                .ok()
                .context(i18n::t("Could not remove the private recording copy."))?;
        }
        Ok(())
    }
}
impl Drop for RecordingCopy {
    fn drop(&mut self) {
        if self.close().is_err() {
            log::error!("Could not remove the private recording copy");
        }
    }
}

pub(super) async fn recording(
    scope: &Scope,
    mut file: File,
    cancel: &Cancel,
    executor: &gpui::BackgroundExecutor,
) -> Result<Report> {
    // RecordingFile needs a seekable path. Copy from the checked handle so a
    // rename cannot switch the reader to an unrelated file after validation.
    let size = file.metadata()?.len();
    ensure!(
        size > 0 && size <= 512 * 1024 * 1024,
        "{}",
        i18n::t("Choose a completed JFR file up to 512 MiB")
    );
    let mut copy = RecordingCopy(Some(isolated()?));
    let home = copy
        .0
        .as_ref()
        .context("Missing private recording directory")?;
    let data_path = home.path().join("recording.jfr");
    {
        let mut output = File::create_new(&data_path)?;
        let mut buffer = vec![0; 128 * 1024];
        let mut remaining = size;
        while remaining > 0 {
            check(cancel)?;
            let part = remaining.min(buffer.len() as u64) as usize;
            file.read_exact(&mut buffer[..part])?;
            std::io::Write::write_all(&mut output, &buffer[..part])?;
            remaining -= part as u64;
        }
    }
    let jdk = select(&scope.jdks, &scope.roots, Reader::Recording)?;
    let source = home.path().join("RecordingSummary.java");
    std::fs::write(&source, include_str!("RecordingSummary.java"))?;
    let bytes = Invocation {
        jdk: &jdk,
        tool: "java",
        directory: home.path(),
        args: vec![source.into_os_string(), data_path.into_os_string()],
        input: None,
        limit: 512 * 1024,
        seconds: 60,
    }
    .run(cancel, executor)
    .await?;
    copy.close()?;
    let recording: Recording =
        serde_json::from_slice(&bytes).context(i18n::t("Invalid JFR summary"))?;
    let mut report = Report::new("JFR", Kind::Recording, recording.sections);
    report.omitted = recording.omitted;
    Ok(report)
}

pub(crate) fn persistence_jdk(
    settings: &settings::JdkSettingsContent,
    roots: &[PathBuf],
) -> Result<JdkInstallation> {
    let jdk = select(settings, roots, Reader::Persistence)?;
    // A cached report still depends on a usable tool inside the selected JDK.
    program(&jdk, "java")?;
    Ok(jdk)
}

pub(crate) async fn read_persistence(
    jdk: &JdkInstallation,
    mut request: Vec<u8>,
    libraries: Vec<Vec<u8>>,
    cancel: &Cancel,
    executor: &gpui::BackgroundExecutor,
) -> Result<Vec<u8>> {
    check(cancel)?;
    let directory = isolated()?;
    let source = directory.path().join("OrmReader.java");
    std::fs::write(&source, include_bytes!("../java_orm/OrmReader.java"))?;
    request.extend_from_slice(&u32::try_from(libraries.len())?.to_be_bytes());
    for (index, jar) in libraries.into_iter().enumerate() {
        check(cancel)?;
        // Never expose a project path to the source launcher. Only javac's
        // symbol reader receives the private copies, with processing disabled.
        let path = directory.path().join(format!("library-{index}.jar"));
        std::fs::write(&path, jar)?;
        let text = path.to_str().context("Invalid temporary path")?.as_bytes();
        request.extend_from_slice(&u32::try_from(text.len())?.to_be_bytes());
        request.extend_from_slice(text);
    }
    Invocation {
        jdk,
        tool: "java",
        directory: directory.path(),
        args: vec!["--source".into(), "25".into(), source.into_os_string()],
        input: Some(&request),
        limit: 8 * 1024 * 1024,
        seconds: 50,
    }
    .run(cancel, executor)
    .await
}
