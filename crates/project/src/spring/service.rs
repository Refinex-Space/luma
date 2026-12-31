use super::SpringModule;
use crate::{
    Project,
    java_runtime::{self, JdkRole},
};
use anyhow::{Context as _, Result, ensure};
use gpui::{App, AppContext as _, AsyncApp, BackgroundExecutor, WeakEntity};
use lsp::{LanguageServer, LanguageServerBinary, LanguageServerId, LanguageServerName};
use parking_lot::Mutex;
use serde_json::{Value, json};
use settings::JdkSettingsContent;
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsString,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tempfile::TempDir;
use util::paths::SanitizedPath;

pub(super) const NAME: LanguageServerName = LanguageServerName::new_static("spring-boot");
const TIMEOUT: Duration = Duration::from_secs(30);

macro_rules! request {
    ($type:ident,$method:literal) => {
        pub(super) enum $type {}
        impl lsp::request::Request for $type {
            type Params = Value;
            type Result = Value;
            const METHOD: &'static str = $method;
        }
    };
}
request!(AddListener, "sts/addClasspathListener");
request!(RemoveListener, "sts/removeClasspathListener");
request!(Register, "client/registerCapability");
request!(Unregister, "client/unregisterCapability");
request!(Configuration, "workspace/configuration");
request!(Folders, "workspace/workspaceFolders");
request!(RefreshHints, "workspace/inlayHint/refresh");
request!(RefreshTokens, "workspace/semanticTokens/refresh");
request!(CreateProgress, "window/workDoneProgress/create");
request!(Beans, "spring/index/beans");
request!(Classpath, "workspace/executeCommand");

enum IndexUpdated {}
impl lsp::notification::Notification for IndexUpdated {
    type Params = Value;
    const METHOD: &'static str = "spring/index/updated";
}

#[derive(Clone, Default, PartialEq, Eq)]
pub(super) struct Launch {
    pub jar: Option<PathBuf>,
    pub jdks: JdkSettingsContent,
}

impl Launch {
    pub fn read(cx: &App) -> Self {
        Self {
            jar: super::user_server_jar(cx),
            jdks: java_runtime::jdk_settings(cx),
        }
    }

    pub(super) fn matches(&self, other: &Self, root: &Path) -> bool {
        self.matches_settings(root, other.jar.as_deref(), &other.jdks)
    }

    pub(super) fn matches_settings(
        &self,
        root: &Path,
        jar: Option<&Path>,
        settings: &JdkSettingsContent,
    ) -> bool {
        if self.jar.as_deref() != jar {
            return false;
        }
        if self.jar.is_none() || &self.jdks == settings {
            return true;
        }
        // A pinned launcher never consults the inventory. Changes to other
        // projects, run configurations or module SDKs must not restart it.
        let home =
            |settings| java_runtime::resolve_jdk(settings, root, None, JdkRole::Spring, None).home;
        match (home(&self.jdks), home(settings)) {
            (None, None) => java_runtime::same_jdk_inventory(&self.jdks, settings),
            (old, new) => old == new,
        }
    }

    pub(super) fn prepare(
        &self,
        root: &Path,
        roots: &[PathBuf],
    ) -> Result<(LanguageServerBinary, TempDir)> {
        let jar = self
            .jar
            .as_deref()
            .context("Select a Spring Tools language server JAR")?;
        ensure!(
            jar.is_absolute() && jar.extension().is_some_and(|ext| ext == "jar") && jar.is_file(),
            "Invalid Spring Tools JAR"
        );
        let jar = SanitizedPath::new(&jar.canonicalize()?)
            .as_path()
            .to_path_buf();
        // Auxiliary mapping queries pass the sibling roots. Never rely on
        // callers to include the active worktree when resolving executable paths.
        let roots: Vec<_> = std::iter::once(root)
            .chain(
                roots
                    .iter()
                    .map(PathBuf::as_path)
                    .filter(|path| *path != root),
            )
            .map(|path| {
                path.canonicalize()
                    .map(|p| SanitizedPath::new(&p).as_path().to_owned())
            })
            .collect::<std::io::Result<_>>()?;
        ensure!(
            !roots.iter().any(|root| jar.starts_with(root)),
            "Spring Tools must be installed outside the workspace"
        );
        let jdk = if let Some(home) =
            java_runtime::resolve_jdk(&self.jdks, root, None, JdkRole::Spring, None).home
        {
            java_runtime::inspect_jdk(&home, &roots)?
        } else {
            java_runtime::scan_jdks(&self.jdks, &roots)
                .installations
                .into_iter()
                .filter(|jdk| {
                    java_runtime::compatibility_issue(jdk, JdkRole::Spring, None).is_none()
                })
                .min_by_key(|jdk| jdk.major)
                .context("Spring Tools requires a JDK 21 or newer")?
        };
        java_runtime::check_compatibility(&jdk, JdkRole::Spring, None)?;
        let mut builder = tempfile::Builder::new();
        builder.prefix("luma-spring-");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            builder.permissions(std::fs::Permissions::from_mode(0o700));
        }
        let home = builder.tempdir()?;
        let mut env = collections::HashMap::default();
        for key in ["SystemRoot", "WINDIR", "LANG", "LC_ALL"] {
            if let Ok(value) = std::env::var(key) {
                env.insert(key.to_string(), value);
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
            env.insert(
                key.to_string(),
                home.path()
                    .to_str()
                    .context("Invalid Spring Tools cache path")?
                    .to_owned(),
            );
        }
        env.insert(
            "JAVA_HOME".into(),
            jdk.home
                .to_str()
                .context("Invalid Spring Tools JDK")?
                .to_owned(),
        );
        env.insert(
            "PATH".into(),
            jdk.home
                .join("bin")
                .to_str()
                .context("Invalid Spring Tools JDK")?
                .to_owned(),
        );
        let hosts = home.path().join("hosts");
        std::fs::write(&hosts, "127.0.0.1 localhost\n::1 localhost\n")?;
        let mut arguments:Vec<OsString>=[
            "-Xms96m","-Xmx896m","-XX:ActiveProcessorCount=3","-XX:+DisableAttachMechanism","-XX:-UsePerfData",
            "--limit-modules=java.se,jdk.unsupported,jdk.zipfs,jdk.management,jdk.compiler,jdk.crypto.ec,jdk.naming.dns,jdk.localedata,jdk.charsets",
            "-Dfile.encoding=UTF-8","-Djava.awt.headless=true","-Djava.net.useSystemProxies=false",
            "-Dsts.lsp.client=vscode","-Dspring.config.location=classpath:/application.properties",
            "-Dspring.main.web-application-type=NONE","-Dspring.ai.mcp.server.enabled=false",
            "-Dspring.jmx.enabled=false","-Dboot-java.live-information.automatic-connection.on=false",
            "-Dlanguageserver.boot.enable-jandex-index=true",
        ].into_iter().map(OsString::from).collect();
        for (arg, path) in [
            ("-Duser.home=", home.path()),
            ("-Djava.io.tmpdir=", home.path()),
            ("-Djdk.net.hosts.file=", hosts.as_path()),
        ] {
            let mut value = OsString::from(arg);
            value.push(path);
            arguments.push(value);
        }
        arguments.push("-jar".into());
        arguments.push(jar.into_os_string());
        Ok((
            LanguageServerBinary {
                path: jdk
                    .home
                    .join("bin")
                    .join(format!("java{}", std::env::consts::EXE_SUFFIX)),
                arguments,
                env: Some(env),
            },
            home,
        ))
    }
}

impl Launch {
    pub(super) fn start_reader(
        &self,
        root: &Path,
        others: &[PathBuf],
        filename: &'static str,
        content: &'static str,
        lifetime: &std::sync::Weak<()>,
    ) -> Result<(util::command::Child, TempDir)> {
        use util::command::{Stdio, new_command};
        let (binary, home) = self.prepare(root, others)?;
        let jar = binary
            .arguments
            .last()
            .context("Spring Tools JAR missing")?;
        let classpath = std::env::join_paths([jar])?;
        let source = home.path().join(filename);
        std::fs::write(&source, content)?;
        ensure!(lifetime.strong_count() != 0, "Spring index changed");
        // Only the already trusted Spring Tools distribution supplies executable
        // classes. Controller inputs are compiler data, never files on this classpath.
        let mut cmd = new_command(binary.path);
        cmd.env_clear()
            .envs(binary.env.unwrap_or_default())
            .current_dir(home.path())
            .args([
                "-Xms32m",
                "-Xmx384m",
                "-XX:ActiveProcessorCount=2",
                "-XX:+DisableAttachMechanism",
                "-XX:-UsePerfData",
                "-Dfile.encoding=UTF-8",
                "-Djava.awt.headless=true",
            ]);
        for key in ["-Duser.home=", "-Djava.io.tmpdir="] {
            let mut argument = std::ffi::OsString::from(key);
            argument.push(home.path());
            cmd.arg(argument);
        }
        let child = cmd
            .arg("-cp")
            .arg(classpath)
            .arg(source)
            .kill_on_drop(true)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        Ok((child, home))
    }
}

fn configuration() -> Value {
    json!({"boot-java":{
        "live-information":{"automatic-connection":{"on":false},"all-local-java-processes":false},
        "remote-apps":[],"validation":{"java":{"version-validation":"OFF"}},
        "modulith-project-tracking":false
    }})
}

#[derive(Default)]
struct Listener {
    registered: BTreeMap<String, String>,
    active: Option<String>,
}
impl Listener {
    fn valid(command: &str) -> bool {
        command
            .strip_prefix("sts4.classpath.")
            .is_some_and(|id| id.len() == 8 && id.bytes().all(|byte| byte.is_ascii_alphabetic()))
    }

    fn register(&mut self, params: &Value) {
        for entry in params["registrations"].as_array().into_iter().flatten() {
            if entry["method"] != "workspace/executeCommand" {
                continue;
            }
            if let Some(id) = entry["id"].as_str()
                && id.len() <= 128
            {
                for command in entry["registerOptions"]["commands"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                {
                    if Self::valid(command) && self.registered.len() < 8 {
                        self.registered.insert(id.to_owned(), command.to_owned());
                    }
                }
            }
        }
    }

    fn add(&mut self, params: &Value) -> Result<()> {
        let command = params["callbackCommandId"]
            .as_str()
            .context("Missing Spring classpath callback")?;
        ensure!(
            Self::valid(command)
                && params["batched"] == true
                && self
                    .registered
                    .values()
                    .any(|registered| registered == command),
            "Unregistered Spring classpath callback"
        );
        ensure!(self.active.is_none(), "Duplicate Spring classpath listener");
        self.active = Some(command.to_owned());
        Ok(())
    }
}

pub(super) struct Connection {
    pub server: Arc<LanguageServer>,
    listener: Arc<Mutex<Listener>>,
    executor: BackgroundExecutor,
    home: Mutex<Option<TempDir>>,
}

impl Drop for Connection {
    fn drop(&mut self) {
        self.stop();
    }
}
impl Connection {
    #[cfg(test)]
    pub(super) fn for_navigation_test(
        server: LanguageServer,
        executor: BackgroundExecutor,
    ) -> Arc<Self> {
        Arc::new(Self {
            server: Arc::new(server),
            listener: Arc::new(Mutex::new(Listener {
                active: Some("sts4.classpath.AbcDEfgh".into()),
                ..Listener::default()
            })),
            executor,
            home: Mutex::new(None),
        })
    }

    pub(super) fn stop(&self) {
        self.listener.lock().active = None;
        let Some(home) = self.home.lock().take() else {
            return;
        };
        let shutdown = self.server.shutdown();
        self.executor
            .spawn(async move {
                if let Some(shutdown) = shutdown {
                    shutdown.await;
                }
                drop(home);
            })
            .detach();
    }
}

impl Connection {
    pub fn alive(&self) -> bool {
        self.server.is_connected() && self.listener.lock().active.is_some()
    }

    pub async fn start(
        project: WeakEntity<Project>,
        jdt: LanguageServerId,
        id: LanguageServerId,
        root: Arc<Path>,
        launch: Launch,
        roots: Vec<PathBuf>,
        cx: &mut AsyncApp,
    ) -> Result<Arc<Self>> {
        let input = root.clone();
        let (binary, home) = cx
            .background_spawn(async move { launch.prepare(&input, &roots) })
            .await?;
        project.update(cx, |project, cx| project.require_spring_access(jdt, cx))??;
        let server = LanguageServer::new_isolated(id, NAME, binary, &root, home.path(), cx)?;
        let listener = Arc::new(Mutex::new(Listener::default()));
        let (ready, received) = async_channel::bounded(1);
        server
            .on_request::<Register, _, _>({
                let listener = listener.clone();
                move |params, _| {
                    listener.lock().register(&params);
                    async { Ok(Value::Null) }
                }
            })
            .detach();
        server
            .on_request::<Unregister, _, _>({
                let listener = listener.clone();
                move |params, _| {
                    let mut listener = listener.lock();
                    for entry in params["unregisterations"].as_array().into_iter().flatten() {
                        if let Some(id) = entry["id"].as_str()
                            && let Some(command) = listener.registered.remove(id)
                            && listener.active.as_ref() == Some(&command)
                        {
                            listener.active = None;
                        }
                    }
                    async { Ok(Value::Null) }
                }
            })
            .detach();
        server
            .on_request::<AddListener, _, _>({
                let listener = listener.clone();
                move |params, _| {
                    let registered = listener.lock().add(&params);
                    let ready = ready.clone();
                    async move {
                        ready
                            .try_send(registered.is_ok())
                            .context("Spring handshake ended")?;
                        registered?;
                        Ok(json!({}))
                    }
                }
            })
            .detach();
        server
            .on_request::<RemoveListener, _, _>({
                let listener = listener.clone();
                move |params, _| {
                    let mut state = listener.lock();
                    if params["callbackCommandId"].as_str() == state.active.as_deref() {
                        state.active = None;
                    }
                    async { Ok(json!({})) }
                }
            })
            .detach();
        server
            .on_request::<Configuration, _, _>(|params, _| async move {
                let settings = configuration();
                let values = params["items"]
                    .as_array()
                    .context("Expected configuration list")?
                    .iter()
                    .map(|item| {
                        let Some(section) = item["section"].as_str().filter(|key| !key.is_empty())
                        else {
                            return settings.clone();
                        };
                        section
                            .split('.')
                            .fold(&settings, |value, key| &value[key])
                            .clone()
                    })
                    .collect();
                Ok(Value::Array(values))
            })
            .detach();
        let folder = lsp::Uri::from_file_path(root.as_ref())
            .ok()
            .context("Invalid Spring project folder")?;
        server
            .on_request::<Folders, _, _>(move |_, _| {
                let folder = folder.clone();
                async move { Ok(json!([{"uri":folder,"name":"workspace"}])) }
            })
            .detach();
        server
            .on_request::<RefreshHints, _, _>(|_, _| async { Ok(Value::Null) })
            .detach();
        server
            .on_request::<RefreshTokens, _, _>(|_, _| async { Ok(Value::Null) })
            .detach();
        server
            .on_request::<CreateProgress, _, _>(|_, _| async { Ok(Value::Null) })
            .detach();
        server
            .on_notification::<IndexUpdated, _>(move |event, cx| {
                let names: BTreeSet<_> = event["affectedProjects"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect();
                if let Some(project) = project.upgrade() {
                    project.update(cx, |project, cx| {
                        project.spring_index_reported(jdt, id, names, cx)
                    });
                }
            })
            .detach();
        let settings = configuration();
        let init = cx
            .update(|cx| {
                let mut params = server.default_initialize_params(false, true, cx);
                if let Some(workspace) = &mut params.capabilities.workspace {
                    workspace.apply_edit = Some(false);
                    workspace.workspace_edit = None;
                }
                params.initialization_options = Some(json!({"settings":settings}));
                server.initialize(
                    params,
                    Arc::new(lsp::DidChangeConfigurationParams {
                        settings: settings.clone(),
                    }),
                    TIMEOUT,
                    cx,
                )
            })
            .await?;
        init.notify::<lsp::notification::DidChangeConfiguration>(
            lsp::DidChangeConfigurationParams { settings },
        )?;
        let registered = futures::future::select(
            Box::pin(received.recv()),
            Box::pin(cx.background_executor().timer(TIMEOUT)),
        )
        .await;
        ensure!(
            matches!(registered, futures::future::Either::Left((Ok(true), _))),
            "Spring Tools did not register a classpath listener"
        );
        Ok(Arc::new(Self {
            server: init,
            listener,
            home: Mutex::new(Some(home)),
            executor: cx.background_executor().clone(),
        }))
    }

    pub async fn update(&self, changes: Vec<Value>) -> Result<()> {
        if changes.is_empty() {
            return Ok(());
        }
        let command = self
            .listener
            .lock()
            .active
            .clone()
            .context("Spring classpath listener has stopped")?;
        ensure!(
            changes
                .iter()
                .all(|item| item.as_array().is_some_and(|items| items.len() == 6)),
            "Invalid Spring classpath event"
        );
        let response = self
            .server
            .request::<Classpath>(json!({"command":command,"arguments":changes}), TIMEOUT)
            .await
            .into_response()?;
        ensure!(response == "done", "Spring Tools rejected its classpath");
        Ok(())
    }

    pub async fn beans(&self, module: &SpringModule) -> Result<Value> {
        let result = self
            .server
            .request::<Beans>(json!({"projectName":module.name}), TIMEOUT)
            .await
            .into_response()?;
        ensure!(
            result.is_null() || result.is_array(),
            "Invalid Spring bean response"
        );
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spring_launcher_changes_are_scoped_to_the_selected_project() -> Result<()> {
        let first = Path::new(util::path!("/first"));
        let second = Path::new(util::path!("/second"));
        let original = Path::new(util::path!("/jdk-21"));
        let updated = Path::new(util::path!("/jdk-25"));
        let mut before = Launch {
            jar: Some(PathBuf::from(util::path!("/tools/spring.jar"))),
            ..Default::default()
        };
        for root in [first, second] {
            before
                .jdks
                .assign(root, None, "spring", None, Some(original))?;
        }
        let mut after = before.clone();
        after
            .jdks
            .assign(first, None, "compiler", None, Some(updated))?;
        assert!(before.matches(&after, first));
        assert!(before.matches(&after, second));
        after
            .jdks
            .assign(first, None, "spring", None, Some(updated))?;
        assert!(!before.matches(&after, first));
        assert!(before.matches(&after, second));
        after.jar = Some(PathBuf::from(util::path!("/tools/new.jar")));
        assert!(!before.matches(&after, first));
        assert!(!before.matches(&after, second));
        after.jar = None;
        assert!(!before.matches(&after, second));
        let mut auto = before.clone();
        auto.jdks.assign(second, None, "spring", None, None)?;
        assert!(!before.matches(&auto, second));
        let mut other = auto.clone();
        other
            .jdks
            .assign(first, None, "compiler", None, Some(original))?;
        assert!(auto.matches(&other, second));
        other.jdks.hidden = Some(vec![original.to_string_lossy().into_owned()]);
        assert!(!auto.matches(&other, second));
        Ok(())
    }

    #[test]
    fn rejects_a_server_inside_the_current_tree_even_without_other_worktrees() -> Result<()> {
        let root = tempfile::tempdir()?;
        let jar = root.path().join("server.jar");
        std::fs::write(&jar, [])?;
        let launch = Launch {
            jar: Some(jar),
            ..Default::default()
        };
        let error = launch
            .prepare(root.path(), &[])
            .err()
            .context("Accepted a workspace JAR")?;
        assert!(error.to_string().contains("outside the workspace"));
        Ok(())
    }

    #[test]
    fn spring_handshake_only_accepts_the_registered_classpath_id() {
        let mut listener = Listener::default();
        let params = json!({"callbackCommandId":"sts4.classpath.AbcDEfgh","batched":true});
        assert!(listener.add(&params).is_err());
        listener.register(&json!({"registrations":[{"method":"workspace/executeCommand","id":"id","registerOptions":{"commands":["sts4.classpath.AbcDEfgh","sts/livedata/localAdd"]}}]}));
        assert!(
            listener
                .add(&json!({"callbackCommandId":"sts/livedata/localAdd","batched":true}))
                .is_err()
        );
        listener.add(&params).expect("registered callback");
        assert!(listener.add(&params).is_err());
    }
}
