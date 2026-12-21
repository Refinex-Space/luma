use super::*;
use std::{
    collections::BTreeSet,
    ffi::OsString,
    time::{Duration, Instant},
};
#[cfg(not(target_os = "macos"))]
use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};

#[derive(Clone)]
pub struct JvmTarget {
    pub pid: u32,
    pub name: String,
    identity: String,
    expires: Instant,
    claimed: Cancel,
}

impl JvmTarget {
    fn new(pid: u32, identity: String) -> Self {
        Self {
            pid,
            name: "java".to_owned(),
            identity,
            expires: Instant::now() + Duration::from_secs(120),
            claimed: Arc::default(),
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn synthetic(pid: u32) -> Self {
        Self::new(pid, String::new())
    }

    fn claim(&self) -> Result<()> {
        ensure!(
            !self.claimed.swap(true, Ordering::AcqRel),
            "{}",
            i18n::t("The selected JVM changed. Confirm again.")
        );
        Ok(())
    }

    fn validate(&self) -> Result<()> {
        ensure!(
            self.pid > 1
                && self.pid <= i32::MAX as u32
                && !self.identity.is_empty()
                && self.expires > Instant::now()
                && identity(self.pid).as_deref() == Some(self.identity.as_str()),
            "{}",
            i18n::t("The selected JVM changed. Confirm again.")
        );
        Ok(())
    }
}

#[cfg(not(target_os = "macos"))]
fn process_details() -> ProcessRefreshKind {
    ProcessRefreshKind::nothing()
        .without_tasks()
        .with_exe(UpdateKind::Always)
        .with_user(UpdateKind::Always)
}

fn java_process(executable: &Path) -> bool {
    executable
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| matches!(name, "java" | "java.exe" | "javaw.exe"))
}

// Apple's KERN_PROCARGS2 exposes arguments and environment together. Use the
// BSD identity record and executable path instead, including on revalidation.
#[cfg(target_os = "macos")]
fn identity(pid: u32) -> Option<String> {
    use std::{
        ffi::CStr,
        mem::{MaybeUninit, size_of},
    };
    let number = i32::try_from(pid).ok().filter(|value| *value > 1)?;
    let mut storage = MaybeUninit::<libc::proc_bsdinfo>::uninit();
    let count = size_of::<libc::proc_bsdinfo>() as i32;
    // SAFETY: The buffer has the exact size and alignment for PROC_PIDTBSDINFO.
    let read = unsafe {
        libc::proc_pidinfo(
            number,
            libc::PROC_PIDTBSDINFO,
            0,
            storage.as_mut_ptr().cast(),
            count,
        )
    };
    if read != count {
        return None;
    }
    // SAFETY: proc_pidinfo returned a complete BSD record for this call.
    let info = unsafe { storage.assume_init() };
    if info.pbi_pid != pid
        || info.pbi_start_tvsec == 0
        || info.pbi_uid != rustix::process::geteuid().as_raw()
        || info.pbi_gid != rustix::process::getegid().as_raw()
    {
        return None;
    }
    let mut path = [0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    // SAFETY: The kernel receives the size of the writable byte buffer.
    if unsafe { libc::proc_pidpath(number, path.as_mut_ptr().cast(), path.len() as u32) } <= 0 {
        return None;
    }
    let command = CStr::from_bytes_until_nul(&path).ok()?.to_str().ok()?;
    if !java_process(Path::new(command)) {
        return None;
    }
    Some(format!(
        "{}:{}:{}:{}",
        pid, info.pbi_start_tvsec, info.pbi_start_tvusec, command
    ))
}

#[cfg(target_os = "macos")]
fn discover(cancel: &AtomicBool) -> Result<Vec<JvmTarget>> {
    check(cancel)?;
    let mut pids = vec![0i32; 65536];
    // SAFETY: proc_listallpids takes a byte count and returns a PID count.
    let count = unsafe {
        libc::proc_listallpids(
            pids.as_mut_ptr().cast(),
            std::mem::size_of_val(pids.as_slice()) as i32,
        )
    };
    ensure!(
        count > 0 && (count as usize) < pids.len(),
        "{}",
        i18n::t("Cannot read the local JVM list")
    );
    let mut result = Vec::new();
    for &raw in pids.iter().take(count as usize) {
        check(cancel)?;
        if let Ok(pid) = u32::try_from(raw)
            && let Some(key) = identity(pid)
        {
            result.push(JvmTarget::new(pid, key));
        }
    }
    result.sort_by_key(|target| target.pid);
    result.truncate(256);
    Ok(result)
}

#[cfg(any(test, target_os = "linux"))]
fn linux_start_ticks(stat: &str) -> Option<u64> {
    // comm can contain spaces and closing parentheses. State is field 3
    // immediately after the last delimiter, and starttime is field 22.
    let (_, fields) = stat.rsplit_once(") ")?;
    fields.split_whitespace().nth(19)?.parse().ok()
}

#[cfg(target_os = "linux")]
fn started(pid: u32) -> Option<u64> {
    linux_start_ticks(&std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?)
}

#[cfg(windows)]
fn started(pid: u32) -> Option<u64> {
    use std::os::windows::io::{AsRawHandle as _, FromRawHandle as _, OwnedHandle};
    use windows_sys::Win32::{
        Foundation::FILETIME,
        System::Threading::{GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION},
    };
    // SAFETY: OpenProcess takes an integer PID and returns a new non-inheritable
    // handle or null. Transfer sole ownership immediately after the null check.
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if handle.is_null() {
        return None;
    }
    let process = unsafe { OwnedHandle::from_raw_handle(handle) };
    let mut creation = FILETIME::default();
    let mut exit = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    // SAFETY: Each output is a distinct writable FILETIME. The handle stays
    // owned by process until after this call.
    let valid = unsafe {
        GetProcessTimes(
            process.as_raw_handle(),
            &mut creation,
            &mut exit,
            &mut kernel,
            &mut user,
        )
    };
    (valid != 0)
        .then(|| (u64::from(creation.dwHighDateTime) << 32) | u64::from(creation.dwLowDateTime))
}

#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
fn started(_pid: u32) -> Option<u64> {
    None
}

#[cfg(not(target_os = "macos"))]
fn identity(pid: u32) -> Option<String> {
    let creation = started(pid).filter(|time| *time != 0)?;
    let mut system = System::new();
    let own = Pid::from_u32(std::process::id());
    let requested = Pid::from_u32(pid);
    system.refresh_processes_specifics(
        ProcessesToUpdate::Some(&[own, requested]),
        true,
        process_details(),
    );
    let process = system.process(requested)?;
    let executable = process.exe()?;
    let current = system.process(own)?;
    #[cfg(target_os = "linux")]
    if process.effective_user_id()? != current.effective_user_id()?
        || process.effective_group_id()? != current.effective_group_id()?
    {
        return None;
    }
    let command = executable.to_str()?;
    (process.user_id()? == current.user_id()?
        && java_process(executable)
        && started(pid)? == creation)
        .then(|| format!("{pid}:{creation}:{command}"))
}

#[cfg(not(target_os = "macos"))]
fn discover(cancel: &AtomicBool) -> Result<Vec<JvmTarget>> {
    check(cancel)?;
    let mut system = System::new();
    system.refresh_processes_specifics(ProcessesToUpdate::All, true, process_details());
    let user = system
        .process(Pid::from_u32(std::process::id()))
        .and_then(|p| p.user_id())
        .context(i18n::t("Cannot establish the local JVM owner"))?;
    let mut processes = Vec::new();
    for (pid, proc) in system.processes() {
        check(cancel)?;
        if proc.user_id() != Some(user) || !proc.exe().is_some_and(java_process) {
            continue;
        }
        let pid = pid.as_u32();
        if pid > 1
            && pid <= i32::MAX as u32
            && let Some(key) = identity(pid)
        {
            processes.push(JvmTarget::new(pid, key));
        }
        if processes.len() == 256 {
            break;
        }
    }
    processes.sort_by_key(|jvm| jvm.pid);
    Ok(processes)
}

fn guard(project: &Project, approved: bool, cancel: &Cancel, cx: &mut App) -> Result<Vec<PathBuf>> {
    ensure!(
        approved,
        "{}",
        i18n::t("This JVM operation needs explicit approval.")
    );
    check(cancel)?;
    let roots = java_runtime::local_roots(&project.worktree_store(), cx);
    ensure!(
        !roots.is_empty(),
        "{}",
        i18n::t("JVM inspection requires a trusted local project")
    );
    let trees = project
        .visible_worktrees(cx)
        .map(|worktree| worktree.read(cx).id())
        .collect::<Vec<_>>();
    for tree in trees {
        trusted(project, tree, cx)?;
    }
    Ok(roots)
}

impl Project {
    pub fn jvm_processes(
        &self,
        approved: bool,
        cancel: Cancel,
        cx: &mut Context<Self>,
    ) -> Task<Result<Vec<JvmTarget>>> {
        let roots = match guard(self, approved, &cancel, cx) {
            Ok(value) => value,
            Err(error) => return Task::ready(Err(error)),
        };
        let subscription = match on_restriction(self, &cancel, cx) {
            Ok(value) => value,
            Err(error) => return Task::ready(Err(error)),
        };
        cx.spawn(async move |project, cx| {
            let _subscription = subscription;
            let pending = Pending(Some(cancel.clone()));
            let targets = cx
                .background_spawn({
                    let cancel = cancel.clone();
                    async move { discover(&cancel) }
                })
                .await?;
            project.update(cx, |project, cx| {
                ensure!(
                    roots == guard(project, approved, &cancel, cx)?,
                    "JVM worktree changed"
                );
                anyhow::Ok(())
            })??;
            pending.finish();
            Ok(targets)
        })
    }

    pub fn collect_jvm(
        &self,
        target: JvmTarget,
        approved: bool,
        cancel: Cancel,
        cx: &mut Context<Self>,
    ) -> Task<Result<Arc<Report>>> {
        let roots = match guard(self, approved, &cancel, cx) {
            Ok(value) => value,
            Err(error) => return Task::ready(Err(error)),
        };
        let subscription = match on_restriction(self, &cancel, cx) {
            Ok(value) => value,
            Err(error) => return Task::ready(Err(error)),
        };
        if let Err(error) = target.claim() {
            return Task::ready(Err(error));
        }
        let settings = java_runtime::jdk_settings(cx);
        let executor = cx.background_executor().clone();
        cx.spawn(async move |project, cx| {
            let _subscription = subscription;
            let pending = Pending(Some(cancel.clone()));
            let jdk = cx
                .background_spawn({
                    let roots = roots.clone();
                    async move { tools::select(&settings, &roots, tools::Reader::Diagnostic) }
                })
                .await?;
            let recheck = |project: &Project, cx: &mut App| {
                ensure!(
                    guard(project, approved, &cancel, cx)? == roots,
                    "JVM worktree changed"
                );
                anyhow::Ok(())
            };
            project.update(cx, |project, cx| recheck(project, cx))??;
            let report = cx
                .background_spawn({
                    let cancel = cancel.clone();
                    async move { collect(&jdk, target, &cancel, &executor).await }
                })
                .await?;
            project.update(cx, |project, cx| recheck(project, cx))??;
            pending.finish();
            Ok(Arc::new(report))
        })
    }
}

async fn collect(
    jdk: &JdkInstallation,
    target: JvmTarget,
    cancel: &Cancel,
    executor: &gpui::BackgroundExecutor,
) -> Result<Report> {
    check(cancel)?;
    let home = tools::isolated()?;
    target.validate()?;
    // jcmd splits the fixed request at line breaks within a single attachment.
    // A zero PID or a class-name selector would target multiple JVMs.
    let request = tools::Invocation {
        jdk,
        tool: "jcmd",
        directory: home.path(),
        args: vec![
            OsString::from(target.pid.to_string()),
            OsString::from("VM.version\nVM.uptime\nGC.heap_info"),
        ],
        input: None,
        limit: 128 * 1024,
        seconds: 12,
    };
    ensure!(
        target.claimed.load(Ordering::Acquire),
        "Missing target approval"
    );
    let bytes = request.run(cancel, executor).await?;
    target.validate()?;
    summary(target.pid, &bytes)
}

fn size_field(line: &str, field: &str) -> Option<String> {
    let (_, rest) = line.split_once(field)?;
    let token = rest.trim_start().split([' ', ',', ']', ')']).next()?;
    let number = token.trim_end_matches(['B', 'K', 'M', 'G', 'T', 'b', 'k', 'm', 'g', 't']);
    if token.len() > 22
        || number.is_empty()
        || token.len() - number.len() > 2
        || !number.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    Some(token.to_owned())
}

fn summary(pid: u32, bytes: &[u8]) -> Result<Report> {
    let message = i18n::t("JVM diagnostic response is incomplete.");
    let mut lines = std::str::from_utf8(bytes)
        .ok()
        .context(message)?
        .lines()
        .map(str::trim);
    ensure!(
        lines.next() == Some(format!("{pid}:").as_str()),
        "{message}"
    );
    let mut version = None;
    let mut uptime = None;
    let mut memory = Vec::new();
    for line in lines {
        if let Some(value) = line.strip_prefix("JDK ")
            && value.len() < 48
            && value
                .bytes()
                .all(|b| b.is_ascii_digit() || b".+-_".contains(&b))
        {
            version = Some(value.to_owned());
        }
        if let Some(value) = line.strip_suffix(" s")
            && value.len() < 32
            && value
                .parse::<f64>()
                .is_ok_and(|v| v.is_finite() && v >= 0.0)
        {
            uptime = Some(format!("{value} s"));
        }
        for (prefix, name) in [
            ("garbage-first heap", "G1"),
            ("G1 Heap", "G1"),
            ("PSYoungGen", "Parallel young"),
            ("ParOldGen", "Parallel old"),
            ("DefNew", "Serial young"),
            ("tenured generation", "Serial old"),
            ("ZHeap", "ZGC"),
            ("ZYoung", "ZGC young"),
            ("ZOld", "ZGC old"),
            ("Shenandoah Heap", "Shenandoah"),
            ("Metaspace", "Metaspace"),
            ("class space", "Class space"),
            ("SerialHeap", "Serial"),
        ] {
            if line.starts_with(prefix) && memory.len() < 48 {
                for key in ["total", "used", "committed", "reserved", "capacity"] {
                    if let Some(size) = size_field(line, &format!("{key} ")) {
                        memory.push(Row::new(format!("{name} · {key}"), size));
                    }
                }
            }
        }
    }
    ensure!(!memory.is_empty(), "{message}");
    Ok(Report::new(
        format!("Java · PID {pid}"),
        Kind::Runtime,
        vec![
            Section::new(
                "JVM process",
                vec![
                    Row::new("PID", pid.to_string()),
                    Row::new("JDK", version.context(message)?),
                    Row::new(i18n::t("Uptime"), uptime.context(message)?),
                ],
            ),
            Section::new("GC and memory", memory),
        ],
    ))
}

fn heap_bytes(text: &str) -> Option<u64> {
    let end = text
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(text.len());
    let power = match text.get(end..)?.to_ascii_uppercase().as_str() {
        "" => 0,
        "K" => 1,
        "M" => 2,
        "G" => 3,
        "T" => 4,
        _ => return None,
    };
    text.get(..end)?
        .parse::<u64>()
        .ok()?
        .checked_mul(1024u64.pow(power))
        .filter(|v| *v > 0)
}

/// Static validation only. JVM arguments can start agents, load configuration
/// files and redirect output. Never pass them to a launcher, even for a dry run.
pub fn check_options(release: u16, options: &str) -> Result<Arc<Report>> {
    ensure!(
        (8..=99).contains(&release)
            && options.len() <= 16384
            && options.split_whitespace().count() <= 256,
        "{}",
        i18n::t("Check the Java release and limit JVM options to 256 arguments.")
    );
    let mut warnings = Vec::new();
    let mut rows = Vec::new();
    let mut initial = None;
    let mut maximum = None;
    let mut unknown = 0;
    let mut collectors = BTreeSet::new();
    for (id, option) in options.split_whitespace().enumerate() {
        let mut matched = false;
        for (prefix, kind) in [
            ("-Xms", "-Xms"),
            ("-Xmx", "-Xmx"),
            ("-Xss", "-Xss"),
            ("-XX:InitialHeapSize=", "-Xms"),
            ("-XX:MaxHeapSize=", "-Xmx"),
        ] {
            let Some(value) = option.strip_prefix(prefix) else {
                continue;
            };
            matched = true;
            let Some(bytes) = heap_bytes(value) else {
                warnings.push(format!("{} · {kind}", i18n::t("Invalid JVM memory size")));
                rows.push(Row::new(kind, i18n::t("Invalid JVM memory size")));
                break;
            };
            let duplicate = match kind {
                "-Xms" => initial.replace(bytes).is_some(),
                "-Xmx" => maximum.replace(bytes).is_some(),
                _ => false,
            };
            if duplicate {
                warnings.push(format!(
                    "{kind} · {}",
                    i18n::t("A later size overrides an earlier value.")
                ));
            }
            rows.push(Row::new(kind, format!("{value} · {bytes} B")));
            break;
        }
        if matched {
            continue;
        }
        if let Some(flag) = option
            .strip_prefix("-XX:+")
            .or_else(|| option.strip_prefix("-XX:-"))
            && let Some((name, since, until)) = [
                ("UseG1GC", 8, 100),
                ("UseSerialGC", 8, 100),
                ("UseParallelGC", 8, 100),
                ("UseConcMarkSweepGC", 8, 14),
                ("UseZGC", 11, 100),
                ("UseShenandoahGC", 12, 100),
                ("UseEpsilonGC", 11, 100),
            ]
            .into_iter()
            .find(|(key, _, _)| *key == flag)
        {
            if option.starts_with("-XX:+") {
                collectors.insert(name);
            } else {
                collectors.remove(name);
            }
            if release < since || release >= until {
                warnings.push(format!(
                    "{name} · {}",
                    i18n::t("Unavailable in the selected Java release")
                ));
            }
            rows.push(Row::new(
                name,
                if option.starts_with("-XX:+") {
                    "+"
                } else {
                    "-"
                },
            ));
        } else if let Some(value) = option.strip_prefix("-XX:MaxRAMPercentage=") {
            let percentage = value
                .parse::<f64>()
                .ok()
                .filter(|v| v.is_finite() && *v > 0.0 && *v <= 100.0);
            if let Some(percentage) = percentage {
                rows.push(Row::new("MaxRAMPercentage", format!("{percentage}%")));
            } else {
                warnings.push(
                    i18n::t("MaxRAMPercentage must be greater than zero and at most 100.").into(),
                );
            }
        } else if option == "--enable-preview"
            || option.starts_with("-XX:MaxPermSize=")
            || option.starts_with("-XX:PermSize=")
            || option.starts_with("-Xlog:")
        {
            let (name, unsupported) = if option == "--enable-preview" {
                ("--enable-preview", release < 12)
            } else if option.starts_with("-Xlog:") {
                ("-Xlog", release < 9)
            } else {
                ("PermSize", true)
            };
            if unsupported {
                warnings.push(format!(
                    "{name} · {}",
                    i18n::t("Unavailable in the selected Java release")
                ));
            }
            rows.push(Row::new(name, format!("Java {release}")));
        } else {
            unknown += 1;
            rows.push(Row::new(
                format!("#{}", id + 1),
                i18n::t("Not checked · value hidden"),
            ));
        }
    }
    if initial.zip(maximum).is_some_and(|(low, high)| low > high) {
        warnings.push(i18n::t("Initial heap (-Xms) exceeds maximum heap (-Xmx).").to_owned());
    }
    if collectors.len() > 1 {
        warnings.push(i18n::t("Multiple garbage collectors are enabled.").to_owned());
    }
    if unknown != 0 {
        warnings.push(i18n::t("Some JVM options require a runtime-specific check.").into());
    }
    ensure!(
        !rows.is_empty(),
        "{}",
        i18n::t("Enter JVM options to check.")
    );
    let mut report = Report::new(
        format!("Java {release}"),
        Kind::Options,
        vec![Section::new("JVM options", rows)],
    );
    report.target = Some(release);
    report.warnings = warnings;
    Ok(Arc::new(report))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn summary_discards_addresses_arguments_and_unrecognized_output() -> Result<()> {
        let sample=b"45:\nOpenJDK 64-Bit Server VM version 25\nJDK 25.0.1\n3.105 s\n garbage-first heap total 65536K, used 3030K [0xF0,0xFF]\n Metaspace used 10K, committed 12K, reserved 16K\nprivate-marker\n";
        let report = summary(45, sample)?;
        let shown = format!("{report:?}");
        assert!(shown.contains("65536K") && shown.contains("3.105"));
        assert!(!shown.contains("private-marker") && !shown.contains("0xF0"));
        assert!(summary(46, sample).is_err());
        assert!(summary(45, b"45:\nJDK 25\n2 s\n").is_err());
        Ok(())
    }

    #[test]
    fn all_process_selectors_are_rejected_before_launch() {
        for pid in [0, 1, u32::MAX] {
            assert!(JvmTarget::new(pid, "none".into()).validate().is_err());
        }
    }

    #[test]
    fn cloned_approval_expires_and_cannot_be_reused() -> Result<()> {
        let mut target = JvmTarget::new(42, "test".into());
        target.expires = Instant::now();
        assert!(target.validate().is_err());
        let copy = target.clone();
        target.claim()?;
        assert!(copy.claim().is_err());
        Ok(())
    }

    #[test]
    fn linux_start_ticks_are_not_rounded_to_seconds() {
        let stat = "42 (java ) worker) S 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20 21 22101 23";
        assert_eq!(linux_start_ticks(stat), Some(22101));
        assert_eq!(
            linux_start_ticks(&stat.replace("22101", "22102")),
            Some(22102)
        );
        assert_eq!(linux_start_ticks("42 (java) S 4 5 6"), None);
    }

    #[test]
    fn options_never_run_or_echo_opaque_arguments() -> Result<()> {
        let result = check_options(
            21,
            "-Xms2g -Xmx512m -XX:+UseG1GC -XX:+UseSerialGC -Ddemo=private-marker @file -javaagent:test",
        )?;
        assert!(result.warnings.len() >= 3);
        assert!(!format!("{result:?}").contains("private-marker"));
        assert!(check_options(8, "--enable-preview")?.warnings.len() == 1);
        assert!(
            check_options(11, "-XX:+UseConcMarkSweepGC")?
                .warnings
                .is_empty()
        );
        assert!(
            !check_options(17, "-XX:+UseConcMarkSweepGC")?
                .warnings
                .is_empty()
        );
        assert!(
            check_options(25, "-Xms256m -Xmx2g -XX:+UseG1GC")?
                .warnings
                .is_empty()
        );
        assert!(heap_bytes("18446744073709551615T").is_none());
        assert!(heap_bytes("-32m").is_none());
        Ok(())
    }

    #[cfg(target_os = "macos")]
    #[gpui::test]
    #[ignore = "requires explicit one-time consent for the private child created by this test"]
    async fn approved_child_only(cx: &mut gpui::TestAppContext) {
        cx.executor().allow_parking();
        run_child(cx).await.expect("one authorized sample");
    }

    #[cfg(target_os = "macos")]
    async fn run_child(cx: &mut gpui::TestAppContext) -> Result<()> {
        use futures::io::{AsyncBufReadExt as _, BufReader};
        use util::command::{Stdio, new_command};
        ensure!(
            std::env::var("LUMA_JVM_APPROVE_TEST_CHILD").as_deref() == Ok("once"),
            "Explicit test approval required"
        );
        let home = tools::isolated()?;
        let space = home.path().join("workspace");
        std::fs::create_dir(&space)?;
        let jdk = java_runtime::inspect_jdk(
            Path::new(
                &std::env::var_os("LUMA_TEST_INSPECTION_JDK").context("Isolated JDK required")?,
            ),
            std::slice::from_ref(&space),
        )?;
        ensure!(jdk.major == 25, "Expected JDK 25");
        let fixture = home.path().join("LiveSample.java");
        std::fs::write(&fixture, include_str!("fixtures/LiveSample.java"))?;
        let mut child = new_command(jdk.home.join("bin/java"))
            .env_clear()
            .current_dir(home.path())
            .env("HOME", home.path())
            .env("LANG", "C")
            .args([
                "-Xms96m",
                "-Xmx128m",
                "-XX:+UseG1GC",
                "-XX:ActiveProcessorCount=2",
                "-Djava.awt.headless=true",
            ])
            .arg(&fixture)
            .kill_on_drop(true)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let pid = child.id();
        let input = child.stdin.take().context("Missing child input")?;
        let mut line = String::new();
        BufReader::new(child.stdout.take().context("Missing child handshake")?)
            .read_line(&mut line)
            .await?;
        ensure!(
            line.trim().parse::<u32>()? == pid && pid > 1,
            "Unexpected child identity"
        );
        let identity = identity(pid).context("Local JVM identity check failed")?;
        ensure!(
            identity.ends_with(jdk.home.join("bin/java").to_str().context("JDK path")?),
            "Fixture executable mismatch"
        );
        let target = JvmTarget::new(pid, identity);
        let repeated = target.clone();
        target.claim()?;
        let executor = cx.executor();
        let result = cx
            .background_spawn(async move {
                let report = collect(&jdk, target, &Arc::default(), &executor).await?;
                ensure!(repeated.claim().is_err(), "Target was reusable");
                ensure!(
                    repeated.claimed.load(Ordering::Acquire),
                    "Unconsumed authorization"
                );
                Ok::<_, anyhow::Error>(report)
            })
            .await;
        drop(input);
        ensure!(
            child.status().await?.success(),
            "Fixture JVM failed to exit"
        );
        println!("Owned child exited after input closed");
        let report = result?;
        ensure!(report.sections.len() == 2, "Incomplete diagnostic response");
        let rows = report.sections.iter().flat_map(|section| &section.rows);
        for row in rows.filter(|r| r.label != "PID") {
            println!("{} = {}", row.label, row.value);
        }
        ensure!(
            report
                .sections
                .iter()
                .flat_map(|s| &s.rows)
                .any(|r| r.label == "JDK" && r.value.starts_with("25.")),
            "Expected Java 25"
        );
        ensure!(
            report
                .sections
                .iter()
                .flat_map(|s| &s.rows)
                .any(|r| r.label == "G1 · used"),
            "Missing G1 usage"
        );
        println!("One direct child PID, one read-only jcmd request, no process discovery");
        Ok(())
    }
}
