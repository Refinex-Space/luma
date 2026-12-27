use super::Browser;
use anyhow::{Context as _, Result, ensure};
use gpui::{App, RenderImage, WeakEntity, Window};
use image::{Frame, RgbaImage};
use serde_json::Value;
use smol::io::BlockOn;
use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    io::{BufRead, BufReader, Read, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    rc::{Rc, Weak},
    sync::{Arc, OnceLock, mpsc},
    thread,
    time::{Duration, Instant},
};
use ui::t;

const VERSION: &str = "45.7.0";
const EXECUTABLE: &str = if cfg!(target_os = "macos") {
    "Electron.app/Contents/MacOS/Electron"
} else if cfg!(windows) {
    "electron.exe"
} else {
    "electron"
};

#[derive(Default)]
pub(super) struct Session {
    current: RefCell<Weak<Engine>>,
    pub closed: RefCell<Vec<String>>,
}

pub(super) struct Engine {
    pub session: Rc<Session>,
    sender: async_channel::Sender<String>,
    abort: mpsc::SyncSender<()>,
    pub tabs: RefCell<HashMap<u64, WeakEntity<Browser>>>,
    pub exited: Cell<bool>,
    failure: Arc<OnceLock<String>>,
}

struct Packet {
    data: Value,
    frame: Option<Arc<RenderImage>>,
}

impl Session {
    pub fn remember(&self, url: String) {
        let mut closed = self.closed.borrow_mut();
        if closed.len() >= 16 {
            closed.remove(0);
        }
        closed.push(url);
    }

    pub fn take_closed(&self, url: Option<&str>) -> Option<String> {
        let mut closed = self.closed.borrow_mut();
        if let Some(url) = url {
            // Another pane may have closed or reopened a page since this row rendered.
            let index = closed.iter().rposition(|entry| entry == url)?;
            Some(closed.remove(index))
        } else {
            closed.pop()
        }
    }

    pub fn reopen(self: &Rc<Self>, active: Option<Rc<Self>>) -> Option<(Rc<Self>, String)> {
        // An isolated Agent preview may have siblings created by splitting it.
        // Never fall back to a different session just because its history is empty.
        let session = active.unwrap_or_else(|| self.clone());
        let url = session.take_closed(None)?;
        Some((session, url))
    }

    pub fn notify_tabs(&self, cx: &mut App) {
        if let Some(engine) = self.current.borrow().upgrade() {
            for tab in engine.tabs.borrow().values() {
                cx.notify(tab.entity_id());
            }
        }
    }

    pub fn engine(self: &Rc<Self>, window: &mut Window, cx: &mut App) -> Rc<Engine> {
        if let Some(engine) = self
            .current
            .borrow()
            .upgrade()
            .filter(|engine| !engine.exited.get())
        {
            return engine;
        }
        let (sender, commands) = async_channel::bounded(256);
        let (abort, shutdown) = mpsc::sync_channel(1);
        let (events, receiver) = async_channel::bounded(8);
        let engine = Rc::new(Engine {
            sender,
            abort,
            session: self.clone(),
            tabs: RefCell::default(),
            exited: Cell::new(false),
            failure: Arc::default(),
        });
        *self.current.borrow_mut() = Rc::downgrade(&engine);
        // Dropping the last tab starts shutdown, but the application can exit
        // before Chromium and its temporary profile are gone. Keep the quit
        // observer alive through cleanup without retaining the engine itself.
        let (stopped, lifetime) = async_channel::bounded::<()>(1);
        let quit = cx.on_app_quit({
            let stopped = stopped.clone();
            let engine = Rc::downgrade(&engine);
            move |_| {
                let stopped = stopped.clone();
                let engine = engine.clone();
                async move {
                    if let Some(engine) = engine.upgrade() {
                        engine.sender.close();
                    }
                    stopped.closed().await;
                }
            }
        });
        cx.spawn(async move |_| {
            stopped.closed().await;
            drop(quit);
        })
        .detach();
        let failure = engine.failure.clone();
        thread::spawn(move || {
            let result = runtime(
                std::env::var_os("LUMA_BROWSER_RUNTIME").map(PathBuf::from),
                paths::data_dir(),
                paths::default_data_dir,
            )
            .and_then(|executable| {
                launch(executable, commands, shutdown, &events, lifetime)
                    .context(t("Cannot launch Chromium. Check Luma logs and retry."))
            });
            if let Err(error) = result {
                failure.get_or_init(|| error.to_string());
                log::warn!("Luma Browser: {error:#}");
            }
        });
        let weak = Rc::downgrade(&engine);
        window
            .spawn(cx, async move |cx| {
                while let Ok(packet) = receiver.recv().await {
                    let Some(engine) = weak.upgrade() else { return };
                    let Some(id) = packet.data["id"].as_u64() else {
                        continue;
                    };
                    let target = engine.tabs.borrow().get(&id).cloned();
                    if let Some(tab) = target {
                        if tab
                            .update_in(cx, |this, window, cx| {
                                this.receive(packet.data, packet.frame, window, cx);
                            })
                            .is_err()
                        {
                            engine.tabs.borrow_mut().remove(&id);
                        }
                    }
                }
                if let Some(engine) = weak.upgrade() {
                    engine.exited.set(true);
                    let tabs: Vec<_> = engine.tabs.borrow().values().cloned().collect();
                    for tab in tabs {
                        if let Some(tab) = tab.upgrade() {
                            tab.update(cx, |this, cx| this.disconnected(cx));
                        }
                    }
                }
            })
            .detach();
        engine
    }
}

impl Engine {
    pub fn failure_message(&self) -> String {
        self.failure
            .get()
            .cloned()
            .unwrap_or_else(|| t("Browser stopped. Check the Chromium runtime and retry.").into())
    }

    pub fn cancel(&self, id: u64, generation: u64, call: u64) -> impl FnOnce() + Send + use<> {
        let sender = self.sender.clone();
        let abort = self.abort.clone();
        move || {
            let message =
                serde_json::json!({"op":"cancel","id":id,"generation":generation,"call":call});
            if sender.try_send(message.to_string()).is_err() && abort.try_send(()).is_err() {
                log::debug!("Browser cancellation after shutdown");
            }
        }
    }

    pub fn send(&self, id: u64, mut message: Value) -> Result<()> {
        ensure!(!self.exited.get(), self.failure_message());
        if self.sender.len() > 128
            && (message["event"]["type"] == "mouseMove"
                || message["request"]["action"] == "highlight"
                    && message["request"].get("x").is_some())
        {
            return Ok(());
        }
        message["id"] = id.into();
        self.sender.try_send(message.to_string()).map_err(|_| {
            // A dropped close or revocation could leave a live MCP grant in the helper.
            if self.abort.try_send(()).is_err() {
                log::debug!("Browser shutdown already requested");
            }
            anyhow::anyhow!(self.failure_message())
        })
    }
}

fn runtime(
    explicit: Option<PathBuf>,
    data: &Path,
    default_data: impl FnOnce() -> PathBuf,
) -> Result<PathBuf> {
    let launch_error = t("Cannot launch Chromium. Check Luma logs and retry.");
    let root = if let Some(root) = explicit {
        ensure!(
            root.is_absolute(),
            t("LUMA_BROWSER_RUNTIME must be an absolute directory.")
        );
        root
    } else {
        ensure!(data.is_absolute(), launch_error);
        let local = data.join("browser").join(VERSION);
        if local.join(EXECUTABLE).try_exists().context(launch_error)? {
            local
        } else {
            let default = default_data();
            ensure!(default.is_absolute(), launch_error);
            default.join("browser").join(VERSION)
        }
    };
    let executable = root.join(EXECUTABLE);
    if !executable.try_exists().context(launch_error)? {
        return Err(anyhow::anyhow!("missing {}", executable.display()))
            .context(t("Chromium runtime missing. Install it and retry."));
    }
    let version = std::fs::read_to_string(root.join("version"))
        .with_context(|| format!("missing runtime version in {}", root.display()))
        .context(launch_error)?;
    if version.trim() != VERSION {
        return Err(anyhow::anyhow!(
            "expected Electron {VERSION} in {}",
            root.display()
        ))
        .context(t(
            "Wrong Chromium runtime version. Install the matching version and retry.",
        ));
    }
    Ok(executable)
}

fn launch(
    executable: PathBuf,
    commands: async_channel::Receiver<String>,
    shutdown: mpsc::Receiver<()>,
    events: &async_channel::Sender<Packet>,
    lifetime: async_channel::Receiver<()>,
) -> Result<()> {
    let directory = tempfile::Builder::new().prefix("luma-browser-").tempdir()?;
    let root = directory.path();
    std::fs::create_dir(root.join("profile"))?;
    for (name, script) in [
        (
            "host.cjs",
            include_str!("../../../tooling/browser/host.cjs"),
        ),
        (
            "inspect.cjs",
            include_str!("../../../tooling/browser/inspect.cjs"),
        ),
        ("mcp.cjs", include_str!("../../../tooling/browser/mcp.cjs")),
    ] {
        std::fs::write(root.join(name), script)?;
    }
    let mut process = Command::new(executable);
    process
        .current_dir(root)
        .arg(root.join("host.cjs"))
        .env_remove("NODE_OPTIONS")
        .env_remove("NODE_PATH")
        .env_remove("ELECTRON_RUN_AS_NODE")
        .env_remove("ELECTRON_DISABLE_SANDBOX");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        process.creation_flags(0x08000000);
    }
    let mut child =
        util::process::Child::spawn(process, Stdio::piped(), Stdio::piped(), Stdio::null())
            .context("unable to launch Chromium runtime")?;
    let mut input = BlockOn::new(child.stdin.take().context("no command pipe")?);
    let mut output = BufReader::new(BlockOn::new(
        child.stdout.take().context("no response pipe")?,
    ));
    let (reader, reading) = mpsc::channel::<()>();
    let (finished, waiting) = mpsc::channel::<()>();
    thread::spawn(move || {
        while let Ok(line) = commands.recv_blocking() {
            if writeln!(input, "{line}")
                .and_then(|()| input.flush())
                .is_err()
            {
                break;
            }
        }
        drop(input);
        drop(finished);
    });
    thread::spawn(move || {
        let _lifetime = lifetime;
        let _directory = directory;
        let graceful = loop {
            if !matches!(reading.try_recv(), Err(mpsc::TryRecvError::Empty)) {
                break false;
            }
            match shutdown.try_recv() {
                Err(mpsc::TryRecvError::Empty) => {}
                Err(mpsc::TryRecvError::Disconnected) => break true,
                Ok(()) => break false,
            }

            match child.try_status() {
                Ok(Some(_)) => return,
                Err(error) => {
                    log::warn!("Browser wait failed: {error}");
                    break false;
                }
                Ok(None) => {}
            }
            if let Err(mpsc::RecvTimeoutError::Disconnected) =
                waiting.recv_timeout(Duration::from_millis(300))
            {
                break true;
            }
        };
        if graceful {
            // Reserve half of GPUI's quit deadline for reaping the process
            // and removing the profile if the child ignores EOF.
            let deadline = Instant::now() + Duration::from_millis(100);
            while Instant::now() < deadline && matches!(child.try_status(), Ok(None)) {
                thread::sleep(Duration::from_millis(5));
            }
        }
        if matches!(child.try_status(), Ok(Some(_))) {
            return;
        }
        if let Err(error) = child.kill() {
            log::debug!("Browser shutdown: {error}");
        }
        if let Err(error) = smol::block_on(child.status()) {
            log::warn!("Browser exit: {error}");
        }
    });
    let mut received = false;
    while let Some(packet) = read_packet(&mut output)? {
        received = true;
        if events.send_blocking(packet).is_err() {
            break;
        }
    }
    drop(reader);
    ensure!(received, "Chromium exited before its first event");
    Ok(())
}

fn read_packet(reader: &mut impl BufRead) -> Result<Option<Packet>> {
    let mut line = String::new();
    if reader.take(24 * 1024 * 1024).read_line(&mut line)? == 0 {
        return Ok(None);
    }
    ensure!(line.ends_with('\n'), "invalid browser event");
    let data: Value = serde_json::from_str(&line)?;
    let frame = if data["event"] == "frame" {
        let width = data["width"].as_u64().context("missing width")?;
        let height = data["height"].as_u64().context("missing height")?;
        ensure!(
            width > 0 && height > 0 && width.saturating_mul(height) <= 16777216,
            "invalid frame size"
        );
        let mut pixels = vec![0; (width * height * 4) as usize];
        reader.read_exact(&mut pixels)?;
        let buffer =
            RgbaImage::from_raw(width as u32, height as u32, pixels).context("malformed frame")?;
        Some(Arc::new(RenderImage::new([Frame::new(buffer)])))
    } else {
        None
    };
    Ok(Some(Packet { data, frame }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn closed_tabs_are_bounded_by_session_and_reopen_by_url() {
        let manual = Session::default();
        let preview = Session::default();
        for page in 0..17 {
            manual.remember(format!("http://localhost:5173/{page}"));
        }
        assert!(preview.take_closed(None).is_none());
        assert!(
            manual
                .take_closed(Some("http://localhost:5173/0"))
                .is_none()
        );
        assert_eq!(
            manual
                .take_closed(Some("http://localhost:5173/2"))
                .as_deref(),
            Some("http://localhost:5173/2")
        );
        assert!(
            manual
                .take_closed(Some("http://localhost:5173/2"))
                .is_none()
        );
        assert_eq!(
            manual.take_closed(None).as_deref(),
            Some("http://localhost:5173/16")
        );
        assert_eq!(
            manual.take_closed(None).as_deref(),
            Some("http://localhost:5173/15")
        );
    }

    #[test]
    fn reopen_from_a_preview_never_consumes_a_manual_tab() {
        let manual = Rc::new(Session::default());
        let preview = Rc::new(Session::default());
        manual.remember("http://localhost:3000/manual".into());
        assert!(manual.reopen(Some(preview.clone())).is_none());
        preview.remember("http://localhost:3000/preview".into());
        assert!(
            manual
                .reopen(Some(preview.clone()))
                .is_some_and(|(session, url)| {
                    Rc::ptr_eq(&session, &preview) && url == "http://localhost:3000/preview"
                })
        );
        assert!(manual.reopen(None).is_some_and(|(session, url)| {
            Rc::ptr_eq(&session, &manual) && url == "http://localhost:3000/manual"
        }));
    }

    fn install_fixture(root: &Path) -> Result<PathBuf> {
        let executable = root.join(EXECUTABLE);
        std::fs::create_dir_all(executable.parent().context("missing parent")?)?;
        std::fs::write(&executable, [])?;
        std::fs::write(root.join("version"), VERSION)?;
        Ok(executable)
    }

    #[test]
    fn custom_profile_uses_default_runtime_only_if_its_own_is_missing() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let custom = temp.path().join("custom");
        let default = temp.path().join("default");
        let resolve = || runtime(None, &custom, || default.clone());
        assert!(resolve().is_err());
        let fallback = install_fixture(&default.join("browser").join(VERSION))?;
        assert_eq!(resolve()?, fallback);
        let root = custom.join("browser").join(VERSION);
        let own = install_fixture(&root)?;
        assert_eq!(resolve()?, own);
        std::fs::write(root.join("version"), "0.0.0")?;
        assert_eq!(
            resolve()
                .err()
                .context("accepted wrong version")?
                .to_string(),
            t("Wrong Chromium runtime version. Install the matching version and retry.")
        );
        Ok(())
    }

    #[test]
    fn explicit_runtime_is_absolute_and_never_silently_replaced() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let data = temp.path();
        install_fixture(&data.join("browser").join(VERSION))?;
        let resolve = |root| runtime(Some(root), data, || data.to_owned());
        assert_eq!(
            resolve(PathBuf::from("relative"))
                .err()
                .context("accepted relative runtime")?
                .to_string(),
            t("LUMA_BROWSER_RUNTIME must be an absolute directory.")
        );
        let root = data.join("override");
        assert_eq!(
            resolve(root.clone())
                .err()
                .context("ignored missing override")?
                .to_string(),
            t("Chromium runtime missing. Install it and retry.")
        );
        let executable = install_fixture(&root)?;
        assert_eq!(resolve(root)?, executable);
        Ok(())
    }

    #[test]
    fn late_input_preserves_launch_diagnostic() -> Result<()> {
        let (sender, commands) = async_channel::bounded(1);
        let (abort, _shutdown) = mpsc::sync_channel(1);
        let message = t("Chromium runtime missing. Install it and retry.");
        let engine = Engine {
            sender,
            abort,
            session: Rc::new(Session::default()),
            tabs: RefCell::default(),
            exited: Cell::new(true),
            failure: Arc::new(OnceLock::from(message.to_owned())),
        };
        let error = engine
            .send(1, serde_json::json!({"op":"focus"}))
            .err()
            .context("sent input after exit")?;
        assert_eq!(error.to_string(), message);
        assert!(commands.is_empty());
        Ok(())
    }

    #[test]
    fn congested_input_preserves_control_or_stops_engine() -> Result<()> {
        let (sender, commands) = async_channel::bounded(130);
        let (abort, shutdown) = mpsc::sync_channel(1);
        let engine = Engine {
            sender,
            abort,
            session: Rc::new(Session::default()),
            tabs: RefCell::default(),
            exited: Cell::new(false),
            failure: Arc::default(),
        };
        for _ in 0..300 {
            engine.send(
                9,
                serde_json::json!({"op":"input","event":{"type":"mouseMove"}}),
            )?;
        }
        assert_eq!(commands.len(), 129);
        engine.send(9, serde_json::json!({"op":"revoke"}))?;
        assert!(engine.send(9, serde_json::json!({"op":"close"})).is_err());
        shutdown.try_recv()?;
        Ok(())
    }

    #[test]
    fn cancelled_request_notifies_only_its_own_generation() -> Result<()> {
        let (sender, commands) = async_channel::bounded(1);
        let (abort, _shutdown) = mpsc::sync_channel(1);
        let engine = Engine {
            sender,
            abort,
            session: Rc::new(Session::default()),
            tabs: RefCell::default(),
            exited: Cell::new(false),
            failure: Arc::default(),
        };
        drop(util::defer(engine.cancel(3, 7, 42)));
        let message: Value = serde_json::from_str(&commands.try_recv()?)?;
        assert_eq!(
            message,
            serde_json::json!({"op":"cancel","id":3,"generation":7,"call":42})
        );
        Ok(())
    }

    #[test]
    fn reject_unbounded_or_incomplete_frames() {
        for data in [
            "{\"event\":\"frame\",\"width\":18446744073709551615,\"height\":2}\n",
            "{\"event\":\"frame\",\"width\":1,\"height\":1}\nabc",
            "{\"event\":\"state\"}",
        ] {
            assert!(read_packet(&mut data.as_bytes()).is_err());
        }
    }

    #[test]
    fn binary_frames_preserve_event_boundaries() -> Result<()> {
        let mut input =
            b"{\"event\":\"frame\",\"width\":1,\"height\":1}\n\nabc{\"event\":\"state\"}\n"
                .as_slice();
        let packet = read_packet(&mut input)?.context("frame")?;
        assert_eq!(
            packet.frame.context("pixels")?.as_bytes(0),
            Some(b"\nabc".as_slice())
        );
        assert_eq!(
            read_packet(&mut input)?.context("state")?.data["event"],
            "state"
        );
        Ok(())
    }
}
