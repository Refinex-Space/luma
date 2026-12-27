use super::*;
use std::{cell::RefCell, rc::Rc, time::Instant};

#[derive(Clone, Default)]
pub(super) struct Progress {
    bytes: Arc<std::sync::atomic::AtomicU64>,
    output: Arc<std::sync::Mutex<String>>,
}

impl Progress {
    pub(super) fn update(&self, size: usize, prefix: &[u8]) {
        use std::sync::atomic::Ordering;
        let start = self.bytes.fetch_add(size as u64, Ordering::Relaxed);
        if start >= MAX_OUTPUT as u64 || prefix.last() != Some(&b'\n') {
            return;
        }
        // A slow consumer can miss an intermediate snapshot but must never block the SSH pipe.
        if let Ok(mut output) = self.output.try_lock() {
            *output = diagnostics::sanitize(&String::from_utf8_lossy(prefix), false, false, 8192);
        }
    }
}

pub(super) struct Job {
    pub host: Uuid,
    pub reference: Uuid,
    started: Instant,
    progress: Progress,
    command: String,
    inputs: Vec<String>,
    state: Rc<RefCell<Option<Value>>>,
    task: Option<Task<()>>,
    audit: Audit,
}

impl automation::Sessions {
    pub(crate) fn running_jobs(&self, id: Uuid) -> usize {
        self.jobs
            .values()
            .filter(|job| job.host == id && job.state.borrow().is_none())
            .count()
    }
}

pub(super) fn launch(
    access: &Access,
    worker: Task<Result<String>>,
    progress: Progress,
    inputs: Vec<String>,
    cx: &mut App,
) -> Result<String> {
    let owner = access.panel.upgrade().context(EXPIRED)?;
    let reference = access.call.reference;
    let id = Uuid::new_v4();
    let state = Rc::new(RefCell::new(None));
    let audit = access.audit;
    let host = audit.host;
    let call = access.call.clone();
    let panel = access.panel.clone();
    let target = access.target.clone();
    let command = access.call.arguments["command"]
        .as_str()
        .context("invalid_arguments")?
        .to_owned();
    let policy_command = command.clone();
    let policy_inputs = inputs.clone();
    let state_for_task = state.clone();
    let store = KeyValueStore::global(cx);
    let task = cx.spawn(async move |cx| {
        let interrupted = util::defer({
            let cx = cx.clone();
            move || {
                cx.background_spawn(async move {
                    audit
                        .write(store, "Interrupted · verify state")
                        .await
                        .log_err();
                })
                .detach()
            }
        });
        let check = |cx: &App| {
            call.validate_job(cx)?;
            let owner = panel.upgrade().context(EXPIRED)?;
            let owner = owner.read(cx);
            owner
                .authorized_link(host, call.thread, reference, cx)
                .context(EXPIRED)?;
            ensure!(
                !matches!(
                    ide_ai::ssh_permission(&inputs, Some(&command), cx),
                    ToolPermissionDecision::Deny(_)
                ),
                DENIED
            );
            anyhow::Ok(())
        };
        let watch = async {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(125))
                    .await;
                cx.update(|cx| check(cx))?;
            }
        };
        let response = smol::future::or(worker, watch).await.and_then(|result| {
            cx.update(|cx| check(cx))?;
            resource_data(&result, &target)
        });
        let (status, data) = match response {
            Ok(data) if data["success"] == true => ("Completed", data),
            Ok(data) => ("Failed", data),
            Err(_) => (
                "Interrupted · verify state",
                json!({"success":false,"verify_state":true}),
            ),
        };
        interrupted.abort();
        *state_for_task.borrow_mut() = Some(data);
        cx.update(|cx| audit.record(status, cx));
    });
    owner.update(cx, |panel, cx| {
        panel.automation.jobs.insert(
            id,
            Job {
                host,
                reference,
                started: Instant::now(),
                command: policy_command,
                inputs: policy_inputs,
                progress,
                state,
                task: Some(task),
                audit,
            },
        );
        audit.record("Started · verify state", cx);
        cx.notify();
    });
    Ok(json!({"job_id":id,"state":"running","request_id":audit.call}).to_string())
}

pub(super) fn status(
    panel: &Entity<ServerPanel>,
    host: Uuid,
    call: &Call,
    cx: &mut AsyncApp,
) -> Result<Value> {
    let id = Uuid::parse_str(
        call.arguments["job_id"]
            .as_str()
            .context("invalid_arguments")?,
    )?;
    panel.update(cx, |state, cx| {
        call.validate(cx)?;
        state
            .authorized_link(host, call.thread, call.reference, cx)
            .context(EXPIRED)?;
        let job = state
            .automation
            .jobs
            .get_mut(&id)
            .filter(|job| job.reference == call.reference && job.host == host)
            .context(EXPIRED)?;
        if call.action == "job" {
            watch_ssh_delivery(call, &job.inputs, [job.command.as_str()], cx)?;
            ensure!(
                !matches!(
                    ide_ai::ssh_permission(&job.inputs, Some(&job.command), cx),
                    ToolPermissionDecision::Deny(_)
                ),
                DENIED
            );
        }
        let mut result = job.state.borrow_mut();
        if call.action == "cancel" && result.is_none() {
            job.task.take();
            *result = Some(json!({"success":false,"cancel_requested":true,"verify_state":true}));
            job.audit
                .record("Cancellation requested · verify state", cx);
        }
        let phase = match result.as_ref() {
            None => "running",
            Some(result) if result["verify_state"] == true => "verify_state",
            Some(result) if result["success"] == true => "completed",
            Some(_) => "failed",
        };
        let mut reply =
            json!({"job_id":id,"state":phase,"elapsed_ms":job.started.elapsed().as_millis()});
        if call.action == "job" {
            reply["result"] = json!(*result);
            reply["bytes"] = json!(
                job.progress
                    .bytes
                    .load(std::sync::atomic::Ordering::Relaxed)
            );
            if result.is_none()
                && let Ok(output) = job.progress.output.try_lock()
            {
                reply["untrusted_stdout"] = json!(*output);
            }
        }
        Ok(reply)
    })
}
