use super::automation::{Lease, review_request};
use super::*;
use server_core::Entry;
use sha2::{Digest as _, Sha256};

pub(super) struct Proposal {
    pub host: Uuid,
    pub reference: Uuid,
    entry: Entry,
    original: String,
    next: String,
    diff: String,
}

pub(super) fn log_destination(raw: &str) -> Result<(&str, &str)> {
    let (folder, file) = raw.split_once('/').context("invalid_arguments")?;
    for item in [folder, file] {
        ensure!(
            !item.is_empty()
                && item.len() <= 128
                && !item.starts_with('.')
                && !item.ends_with(['.', ' '])
                && item
                    .chars()
                    .all(|ch| ch.is_alphanumeric() || "-_. ".contains(ch))
                && !matches!(
                    item.split('.')
                        .next()
                        .unwrap_or_default()
                        .to_ascii_uppercase()
                        .as_str(),
                    "CON" | "AUX" | "PRN" | "NUL" | "COM1" | "LPT1"
                )
                && !policy::private_path(Path::new(item)),
            "restricted"
        );
    }
    ensure!(
        file.ends_with(".log") || file.ends_with(".txt"),
        "restricted"
    );
    Ok((folder, file))
}

fn readable(path: &Path, text: &str) -> Result<()> {
    ensure!(
        !policy::private_path(path)
            && !policy::contains_credential(text)
            && text.len() <= 16 * 1024
            && !text.contains('\0')
            && resources::safe(text)
            && !text
                .chars()
                .any(|ch| ch.is_control() && !matches!(ch, '\n' | '\t')),
        "restricted"
    );
    Ok(())
}

async fn snapshot(endpoint: &Endpoint, path: &Path) -> Result<(Entry, String)> {
    check_path(endpoint, PathOperation::Metadata, path).await?;
    let entry = endpoint.stat(path).await?.context("stale")?;
    ensure!(
        entry.kind == Kind::File && entry.size <= 16 * 1024,
        "restricted"
    );
    let bytes = server_core::read_range(endpoint, path, 0, 16 * 1024 + 1).await?;
    ensure!(
        endpoint.stat(path).await?.as_ref() == Some(&entry)
            && bytes.len() as u64 == entry.size
            && endpoint.canonical(path).await? == path,
        "stale"
    );
    let text = String::from_utf8(bytes)?;
    readable(path, &text)?;
    Ok((entry, text))
}

async fn save_log(
    destination: PathBuf,
    root: PathBuf,
    text: String,
    live: impl Fn() -> bool,
) -> Result<()> {
    let parent = destination.parent().context("restricted")?;
    ensure!(
        parent.parent() == Some(root.as_path())
            && tokio::fs::canonicalize(&root).await? == root
            && live(),
        EXPIRED
    );
    match tokio::fs::create_dir(parent).await {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error.into()),
    }
    ensure!(
        tokio::fs::symlink_metadata(parent).await?.is_dir()
            && tokio::fs::canonicalize(parent).await? == parent,
        "restricted"
    );
    ensure!(live(), EXPIRED);
    server_core::write_new_text(&Endpoint::local(), &destination, text.as_bytes()).await
}

pub(super) async fn dispatch(
    window: AnyWindowHandle,
    panel: &Entity<ServerPanel>,
    host: Uuid,
    lease: &Lease,
    call: &Call,
    cx: &mut AsyncApp,
) -> Result<Value> {
    let (endpoint, owner, profile, recipient) = panel.read_with(cx, |state, cx| {
        call.validate(cx)?;
        let link = state
            .authorized_link(host, call.thread, call.reference, cx)
            .context(EXPIRED)?;
        let recipient = state
            .grants
            .get(&(host, call.thread))
            .context(EXPIRED)?
            .recipient
            .clone();
        anyhow::Ok((
            link.endpoint.clone(),
            state.workspace.upgrade().context(EXPIRED)?,
            link.host.clone(),
            recipient,
        ))
    })?;
    let scope = lease.scope();
    let change = if call.action == "apply" {
        let id = Uuid::parse_str(
            call.arguments["change_id"]
                .as_str()
                .context("invalid_arguments")?,
        )?;
        Some(panel.update(cx, |state, _| {
            let changes = &mut state.automation.changes;
            ensure!(
                    changes.get(&id).is_some_and(
                        |change| change.host == host && change.reference == call.reference
                    ),
                    EXPIRED
                );
            changes.remove(&id).context(EXPIRED)
        })?)
    } else {
        None
    };
    let path = if let Some(change) = &change {
        change.entry.path.clone()
    } else {
        scope.path(
            call.arguments["path"]
                .as_str()
                .context("invalid_arguments")?,
        )?
    };
    let lines = call.arguments["lines"].as_u64().unwrap_or(120);
    ensure!((1..=500).contains(&lines), "invalid_arguments");
    let local = call.arguments["local_path"].as_str().unwrap_or_default();
    let mut inputs = vec![
        profile.target(),
        call.action.clone(),
        path.display().to_string(),
        local.into(),
    ];
    if let Some(change) = &change {
        inputs.push(change.next.clone());
    }
    let check = |cx: &App| {
        call.check_policy(&inputs, cx)?;
        panel
            .read(cx)
            .authorized_link(host, call.thread, call.reference, cx)
            .context(EXPIRED)?;
        let decision = ide_ai::ssh_permission(&inputs, None, cx);
        ensure!(!matches!(decision, ToolPermissionDecision::Deny(_)), DENIED);
        anyhow::Ok(decision == ToolPermissionDecision::Confirm)
    };
    let warning = if profile.production {
        t("Production")
    } else {
        t("Non-production")
    };
    let label = format!(
        "{warning} · {} · {}\n{}\n{recipient}",
        profile.name,
        profile.target(),
        path.display()
    );
    let activation = Activation::requested(call, lease, &path)?;
    let confirm = cx.update(|cx| {
        let confirm = check(cx)?;
        let commands = activation
            .iter()
            .flat_map(|plan| [plan.reload.as_str(), plan.health.as_str()]);
        watch_ssh_delivery(call, &inputs, commands, cx)?;
        anyhow::Ok(confirm)
    })?;
    let bounded_log = scope.logs.contains(&path);
    if matches!(call.action.as_str(), "diff" | "apply") {
        ensure!(
            !bounded_log
                && path
                    .extension()
                    .and_then(|extension| extension.to_str())
                    .is_some_and(|extension| matches!(
                        extension,
                        "json" | "conf" | "properties" | "toml" | "yaml" | "yml" | "ini" | "xml"
                    )),
            "restricted"
        );
    }
    let extra_read = matches!(call.action.as_str(), "tail" | "download") && !bounded_log;
    if (confirm || extra_read) && change.is_none() {
        review_request(window, panel, call, label.clone(), t("Allow once"), cx).await?;
    }
    let audit = Audit {
        thread: call.thread,
        call: call.id,
        host,
        action: match call.action.as_str() {
            "apply" => "Apply configuration",
            "diff" => "Compare configuration",
            "download" => "Download redacted log",
            _ => "Read server file",
        },
    };
    cx.update(|cx| audit.record("Started", cx));
    let submitted = std::cell::Cell::new(false);
    let store = cx.update(|cx| KeyValueStore::global(cx));
    let executor = cx.background_executor().clone();
    let interrupted = util::defer(|| {
        let status = if submitted.get() {
            "Interrupted · verify state"
        } else {
            "Not applied"
        };
        executor
            .spawn(async move {
                audit.write(store, status).await.log_err();
            })
            .detach();
    });
    let result=match call.action.as_str() {
        "stat"=> {
            Tokio::spawn_result(cx,async move{
                check_path(&endpoint,PathOperation::Metadata,&path).await?;
                let entry=endpoint.stat(&path).await?.context("stale")?;
                Ok(json!({"kind":entry.kind,"bytes":entry.size,"mode":entry.mode,"modified":entry.modified}))
            }).await?
        }
        "download"|"tail"=>{
            let remote_path=path.clone();
            let window_minutes=scope.logs.contains(&path).then_some(scope.minutes);
            let remote_time=lease.remote_time;
            let (text,truncated)=Tokio::spawn_result(cx,async move{
                diagnostics::log_text(&endpoint,&remote_path,lines as usize,window_minutes.map(|minutes|(remote_time,minutes))).await
            }).await?;
            if call.action=="tail" {
                json!({"untrusted_text":diagnostics::sanitize(&text,false,false,12000),"truncated":truncated || text.len()>12000,"minutes":window_minutes})
            } else {
                let (folder,_)=log_destination(local)?;
                let destination=|cx:&App| {
                    let project=owner.read(cx).project().read(cx);
                    let name=project.visible_worktrees(cx).next().context(EXPIRED)?.read(cx).root_name().to_string();
                    upload::Source::resolve(project,&format!("{name}/{local}"),cx)
                };
                let source=cx.update(|cx| destination(cx))?;
                let bytes=text.len();
                let checksum=format!("{:x}",Sha256::digest(text.as_bytes()));
                if scope.downloads.as_deref()!=Some(folder) || !scope.logs.contains(&path) {
                    review_request(window,panel,call,format!("{label}\n{} · {bytes} B · {lines} {}\n{}",source.path.display(),t("Lines"),t("Redact credentials and addresses before saving. Existing files are never replaced.")),t("Save copy"),cx).await?;
                }
                lease.verify_identity(&profile,cx).await?;
                let location=source.path.clone();
                let live=call.is_live();
                cx.update(|cx|{
                    ensure!(!check(cx)? || confirm,"restricted");
                    ensure!(destination(cx)?.path==source.path,"stale");
                    submitted.set(true);
                    call.mark_dispatched();
                    anyhow::Ok(Tokio::spawn_result(cx,save_log(source.path,source.root,text,move||live())))
                })?.await?;
                call.set_location(move |window,cx|{
                    ensure!(location.canonicalize()?==location,"stale");
                    let task=owner.update(cx,|workspace,cx|workspace.open_abs_path(location.clone(),Default::default(),window,cx));
                    task.detach_and_log_err(cx);
                    Ok(())
                });
                json!({"saved":local,"source":path.file_name().and_then(|name|name.to_str()),"minutes":window_minutes,"bytes":bytes,"sha256":checksum,"truncated":truncated,"redaction":"credentials, email, IP addresses, controls"})
            }
        }
        "diff"=>{
            let next=call.arguments["text"].as_str().context("invalid_arguments")?.to_owned();
            readable(&path,&next)?;
            let (entry,original)=Tokio::spawn_result(cx,async move{snapshot(&endpoint,&path).await}).await?;
            let diff=similar::TextDiff::from_lines(&original,&next).unified_diff().header("remote","proposed").to_string();
            ensure!(diff.len()<=16*1024 && !diff.is_empty(),"invalid_arguments");
            let id=Uuid::new_v4();
            let result=json!({"change_id":id,"untrusted_diff":diagnostics::sanitize(&diff,false,false,16000),"deployed":false});
            let body=diff.clone();
            call.set_location(move |window,cx|{
                drop(ReviewText{title:t("Compare configuration"),detail:label.clone(),body:body.clone(),button:None}.open(&owner,window,cx));
                Ok(())
            });
            panel.update(cx,|state,cx| {
                call.validate(cx)?;
                ensure!(state.automation.changes.len()<32,"busy");
                state.automation.changes.insert(id,Proposal{host,reference:call.reference,entry,original,next,diff});
                anyhow::Ok(())
            })?;
            result
        }
        "apply" => {
            let proposal=change.context("stale")?;
            let backup=path.with_file_name(format!("luma-backup-{}.bak",Uuid::new_v4()));
            let validation=match path.extension().and_then(|ext|ext.to_str()) {
                Some("json")=>{
                    serde_json::from_str::<Value>(&proposal.next).context("invalid_arguments")?;
                    "JSON"
                },
                _=>t("Text only · validate the service separately"),
            };
            if let Some(plan)=&activation {
                ensure!(cfg!(unix),"unsupported");
                cx.update(|cx|plan.check(call,&inputs,cx))?;
            }
            let steps=activation.as_ref().map(Activation::describe).unwrap_or_else(||
                t("Replace this file and verify its contents. Reload and rollback require separate approval.").into());
            let preview=format!("{label}\n{} {}\n{validation}\n{steps}\n\n{}",t("Backup"),backup.display(),proposal.diff);
            review_request(window,panel,call,preview,t("Apply changes"),cx).await?;
            lease.verify_identity(&profile,cx).await?;
            let (current,original)=Tokio::spawn_result(cx,{
                let endpoint=endpoint.clone();
                let path=path.clone();
                async move {snapshot(&endpoint,&path).await}
            }).await?;
            ensure!(current==proposal.entry && original==proposal.original,"stale");
            let next=proposal.next;
            let updated=cx.update(|cx|{
                check(cx)?;
                if let Some(plan)=&activation {plan.check(call,&inputs,cx)?;}
                submitted.set(true);
                call.mark_dispatched();
                audit.record("Approved once",cx);
                let live=call.is_live();
                let endpoint=endpoint.clone();
                let backup=backup.clone();
                let next=next.clone();
                let original=original.clone();
                anyhow::Ok(Tokio::spawn_result(cx,async move {
                    ensure!(live(),EXPIRED);
                    server_core::write_new_text(&endpoint,&backup,original.as_bytes()).await?;
                    ensure!(live(),EXPIRED);
                    replace_and_check(&endpoint,&current,&original,&next).await
                }))
            })?.await?;
            let mut report=json!({"success":true,"verified":true,"backup":backup.file_name().and_then(|part|part.to_str()),"reload":"not_requested","service_health":"not_checked"});
            if let Some(plan)=activation {
                let (reloaded,healthy)=plan.run(panel,host,call,&inputs,cx).await?;
                report["reload"]=json!(reloaded);
                report["service_health"]=json!(healthy);
                report["success"]=json!(reloaded && healthy);
                if plan.rollback && (!reloaded || !healthy) {
                    lease.verify_identity(&profile,cx).await?;
                    cx.update(|cx|{
                        check(cx)?;
                        plan.check(call,&inputs,cx)?;
                        let live=call.is_live();
                        anyhow::Ok(Tokio::spawn_result(cx,async move {
                            let (_,saved)=snapshot(&endpoint,&backup).await?;
                            ensure!(live() && saved==original,"verify_state");
                            replace_and_check(&endpoint,&updated,&next,&original).await
                        }))
                    })?.await?;
                    let (reload,health)=plan.run(panel,host,call,&inputs,cx).await?;
                    report["rollback"]=json!({"restored":true,"reload":reload,"service_health":health});
                }
            }
            report
        }
        _=>anyhow::bail!("unsupported"),
    };
    cx.update(|cx| {
        ensure!(
            !check(cx)? || confirm || call.action == "apply",
            "restricted"
        );
        interrupted.abort();
        audit.record(
            if result["success"] == false {
                "Failed"
            } else {
                "Completed"
            },
            cx,
        );
        Ok(result)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn log_exports_only_accept_safe_relative_paths() {
        for name in [
            "../x.log",
            "logs/../x.log",
            "logs/a.exe",
            "logs/a\\b.txt",
            "CON/file.log",
            "/tmp/x.log",
            "logs/.env.log",
        ] {
            assert!(log_destination(name).is_err(), "{name}");
        }
        assert!(log_destination("诊断目录/服务 502.log").is_ok());
    }
}

struct Activation {
    reload: String,
    health: String,
    rollback: bool,
}

impl Activation {
    fn requested(call: &Call, lease: &Lease, path: &Path) -> Result<Option<Self>> {
        if call.arguments["reload"] != true {
            return Ok(None);
        }
        // Only JSON has a local parser in this path. Other formats need a separate
        // service-specific validation, with an independently reviewed reload.
        ensure!(
            path.extension()
                .is_some_and(|extension| extension == "json"),
            "unsupported"
        );
        let service = lease
            .scope()
            .service
            .as_deref()
            .filter(|service| diagnostics::valid_service(service))
            .context("restricted")?;
        Ok(Some(Self {
            reload: format!("systemctl --no-ask-password reload -- '{service}'"),
            health: format!("systemctl --no-ask-password is-active --quiet -- '{service}'"),
            rollback: call.arguments["rollback"] == true,
        }))
    }

    fn describe(&self) -> String {
        format!(
            "{}\n{}\n{}",
            self.reload,
            self.health,
            if self.rollback {
                t("On failure, restore the unchanged previous version, reload it and check again.")
            } else {
                t("No automatic rollback.")
            }
        )
    }

    fn check(&self, call: &Call, inputs: &[String], cx: &App) -> Result<()> {
        for command in [&self.reload, &self.health] {
            call.check_policy(std::slice::from_ref(command), cx)?;
            ensure!(
                !matches!(
                    ide_ai::ssh_permission(inputs, Some(command), cx),
                    ToolPermissionDecision::Deny(_)
                ),
                DENIED
            );
        }
        Ok(())
    }

    async fn run(
        &self,
        panel: &Entity<ServerPanel>,
        host: Uuid,
        call: &Call,
        inputs: &[String],
        cx: &mut AsyncApp,
    ) -> Result<(bool, bool)> {
        #[cfg(windows)]
        {
            let _platform = (panel, host, call, inputs, cx);
            anyhow::bail!("unsupported")
        }
        #[cfg(unix)]
        {
            let mut reload = false;
            for command in [&self.reload, &self.health] {
                let process = panel.read_with(cx, |state, cx| {
                    self.check(call, inputs, cx)?;
                    state
                        .authorized_link(host, call.thread, call.reference, cx)
                        .context(EXPIRED)?
                        .command(command)
                })?;
                let live = call.is_live();
                let reply = Tokio::spawn_result(cx, async move {
                    ensure!(live(), EXPIRED);
                    tokio::time::timeout(Duration::from_secs(12), execute(process)).await?
                })
                .await?;
                let data: Value = serde_json::from_str(&reply)?;
                ensure!(data["verify_before_retry"] == false, "verify_state");
                if command == &self.health {
                    return Ok((reload, data["success"] == true));
                }
                reload = data["success"] == true;
            }
            anyhow::bail!("verify_state")
        }
    }
}

async fn replace_and_check(
    endpoint: &Endpoint,
    current: &Entry,
    old: &str,
    next: &str,
) -> Result<Entry> {
    let updated =
        server_core::replace_text(endpoint, current, old.as_bytes(), next.as_bytes()).await?;
    let (verified, text) = snapshot(endpoint, &current.path).await?;
    ensure!(
        updated == verified
            && text == next
            && verified.uid == current.uid
            && verified.gid == current.gid
            && verified.mode == current.mode,
        "verify_state"
    );
    Ok(verified)
}
