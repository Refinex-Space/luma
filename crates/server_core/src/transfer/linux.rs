use super::*;

struct Linux {
    root: PathBuf,
    port: u16,
}

impl Linux {
    fn fixture(variable: &str) -> Result<Self> {
        let root = PathBuf::from(
            std::env::var_os(variable).context("Start script/ssh-fixture.mjs first")?,
        );
        let suffix = root
            .file_name()
            .and_then(OsStr::to_str)
            .and_then(|name| name.strip_prefix("luma-ssh-"))
            .context("Expected a generated SSH fixture")?;
        ensure!(
            root.parent() == Some(Path::new("/tmp"))
                && suffix.len() == 6
                && suffix.bytes().all(|byte| byte.is_ascii_alphanumeric())
                && root.symlink_metadata()?.is_dir(),
            "Unexpected SSH fixture directory"
        );
        let config: serde_json::Value =
            serde_json::from_slice(&fs::read(root.join("fixture.json"))?)?;
        ensure!(
            matches!(config["mode"].as_str(), Some("full" | "sftp")),
            "Fixture must have SFTP"
        );
        let port = fs::read_to_string(root.join("port"))?.trim().parse()?;
        ensure!(port != 0, "Invalid fixture port");
        Ok(Self { root, port })
    }

    async fn connect(&self, account: &str) -> Result<Endpoint> {
        ensure!(matches!(account, "deploy" | "archive"));
        let mut command = tokio::process::Command::new("ssh");
        command
            .args([
                "-F",
                "/dev/null",
                "-o",
                "BatchMode=yes",
                "-o",
                "ConnectTimeout=5",
                "-o",
                "IdentitiesOnly=yes",
                "-o",
                "IdentityAgent=none",
                "-o",
                "StrictHostKeyChecking=yes",
                "-o",
                "GlobalKnownHostsFile=/dev/null",
                "-o",
                "UpdateHostKeys=no",
                "-o",
                "ClearAllForwardings=yes",
                "-o",
            ])
            .arg(format!(
                "UserKnownHostsFile={}",
                self.root.join("known_hosts").display()
            ))
            .arg("-i")
            .arg(self.root.join("client"))
            .arg("-p")
            .arg(self.port.to_string())
            .arg("-s")
            .arg(format!("{account}@127.0.0.1"))
            .arg("sftp");
        let endpoint =
            Endpoint::connect(command, format!("{account}:{}", self.port), account.into()).await?;
        ensure!(
            endpoint.home() == Path::new("/home").join(account),
            "Unexpected fixture account"
        );
        Ok(endpoint)
    }
}

async fn plan(source: &Endpoint, path: &Path, target: &Endpoint, folder: &Path) -> Result<Batch> {
    let plan = Plan::scan(
        source,
        vec![current(source, path).await?],
        target,
        folder.to_owned(),
        Options::default(),
        &Control::default(),
    )
    .await?;
    Ok(Batch::new(Arc::new(plan)))
}

async fn relay(deploy: &Endpoint, archive: &Endpoint, folder: &Path) -> Result<()> {
    let fixture = Fixture::new()?;
    let name = "部署说明.txt";
    let source = archive.home().join(name);
    let mut relay = plan(archive, &source, deploy, folder).await?;
    relay
        .run(archive, deploy, None, &Control::default())
        .await?;
    assert_eq!(
        relay.results.first().context("relay")?.outcome,
        Outcome::Verified
    );
    let mut download = plan(deploy, &folder.join(name), &fixture.local, &fixture.target).await?;
    download
        .run(deploy, &fixture.local, None, &Control::default())
        .await?;
    assert_eq!(
        download.results.first().context("download")?.outcome,
        Outcome::Verified
    );
    assert_eq!(
        fs::read_to_string(fixture.target.join(name))?,
        "这是只读部署说明。\n"
    );
    let conflict = plan(archive, &source, deploy, folder).await?;
    assert_eq!(
        conflict.results.first().context("conflict")?.outcome,
        Outcome::Skipped(Skip::Exists)
    );
    let private = fixture.source.join("auth.json");
    fs::write(&private, b"synthetic")?;
    let blocked = plan(&fixture.local, &private, deploy, folder).await?;
    assert_eq!(
        blocked.results.first().context("privacy")?.outcome,
        Outcome::Skipped(Skip::Sensitive)
    );
    assert!(deploy.stat(&folder.join("auth.json")).await?.is_none());
    let link = fixture.source.join("link");
    std::os::unix::fs::symlink(&private, &link)?;
    let blocked = plan(&fixture.local, &link, deploy, folder).await?;
    assert_eq!(
        blocked.results.first().context("link")?.outcome,
        Outcome::Skipped(Skip::Special)
    );
    let upload = fixture.source.join("受限 目录.txt");
    fs::write(&upload, b"cannot write yet")?;
    deploy.chmod(folder, 0o500).await?;
    let mut denied = plan(&fixture.local, &upload, deploy, folder).await?;
    denied
        .run(&fixture.local, deploy, None, &Control::default())
        .await?;
    assert_eq!(
        denied.results.first().context("permission")?.outcome,
        Outcome::Failed
    );
    assert!(deploy.stat(&folder.join("受限 目录.txt")).await?.is_none());
    deploy.chmod(folder, 0o700).await?;
    denied
        .retry_failed(&fixture.local, deploy, None, &Control::default())
        .await?;
    assert_eq!(
        denied.results.first().context("retry")?.outcome,
        Outcome::Verified
    );
    println!(
        "F01 relay, download, collision, privacy, symlink, permission failure and explicit retry verified"
    );
    Ok(())
}

async fn interrupt(linux: &Linux, archive: &Endpoint, folder: &Path, changed: bool) -> Result<()> {
    let fixture = Fixture::new()?;
    let deploy = linux.connect("deploy").await?;
    let name = if changed {
        "变更 版本.bin"
    } else {
        "完整 版本.bin"
    };
    let source = fixture.source.join(name);
    let target = folder.join(name);
    let mut payload = vec![0x63; 3 * 1024 * 1024 + 71];
    fs::write(&source, &payload)?;
    let modified = fs::metadata(&source)?.modified()?;
    let mut batch = plan(&fixture.local, &source, &deploy, folder).await?;
    let control = Control::default();
    {
        let transfer = batch.run(&fixture.local, &deploy, Some(&fixture.recovery), &control);
        tokio::pin!(transfer);
        tokio::select! {
            result = &mut transfer => {
                result?;
                bail!("transfer completed before disconnect");
            }
            _ = async {
                while control.confirmed.load(Ordering::Relaxed) == 0 {
                    tokio::task::yield_now().await;
                }
            } => {
                deploy.close();
                transfer.await?;
            }
        }
    }
    let confirmed = batch.confirmed();
    assert!(confirmed > 0 && confirmed < batch.plan.bytes);
    drop(batch);
    let mut recovered = fixture.recover().await?;
    assert_eq!(recovered.confirmed(), confirmed);
    assert!(
        recovered
            .run(&fixture.local, archive, None, &Control::default())
            .await
            .is_err()
    );
    let deploy = linux.connect("deploy").await?;
    assert!(deploy.stat(&target).await?.is_none());
    if changed {
        *payload.last_mut().context("last byte")? = 0x00;
        fs::write(&source, &payload)?;
        fs::File::options()
            .write(true)
            .open(&source)?
            .set_modified(modified)?;
        assert_eq!(
            current(&fixture.local, &source).await?,
            recovered.plan.items.first().context("source item")?.source
        );
    }
    recovered
        .run(
            &fixture.local,
            &deploy,
            Some(&fixture.recovery),
            &Control::default(),
        )
        .await?;
    let row = recovered.results.first().context("resumed row")?;
    if changed {
        assert_eq!(row.outcome, Outcome::Failed);
        assert_eq!(row.error.as_deref(), Some(CHANGED));
        assert_eq!(row.confirmed, confirmed);
        assert!(deploy.stat(&target).await?.is_none());
        println!("F02 same-length same-mtime source change rejected at {confirmed} bytes");
    } else {
        assert_eq!(row.outcome, Outcome::Verified);
        assert!(row.resumed_at >= confirmed && row.resumed_at < row.confirmed);
        let digest = hex::encode(Sha256::digest(&payload));
        assert_eq!(row.digest.as_deref(), Some(digest.as_str()));
        assert_eq!(
            hash(
                &deploy,
                &current(&deploy, &target).await?,
                &Control::default()
            )
            .await?,
            digest
        );
        println!(
            "F02 durable={confirmed} resumed={} remaining={} total={} sha256={digest}",
            row.resumed_at,
            row.confirmed - row.resumed_at,
            row.confirmed
        );
    }
    recovered.forget().await?;
    deploy.close();
    Ok(())
}

#[tokio::test]
#[ignore = "requires a disposable Linux loopback sshd from script/ssh-fixture.mjs"]
async fn isolated_linux_sftp_relay_and_recovery() -> Result<()> {
    tokio::time::timeout(Duration::from_secs(120), async {
        let linux = Linux::fixture("LUMA_SSH_FIXTURE_DIR")?;
        let second = std::env::var_os("LUMA_SSH_RELAY_FIXTURE_DIR")
            .map(|_| Linux::fixture("LUMA_SSH_RELAY_FIXTURE_DIR"))
            .transpose()?;
        if let Some(second) = &second {
            ensure!(
                second.port != linux.port,
                "Relay fixture must be a different sshd"
            );
        }
        let deploy = linux.connect("deploy").await?;
        let archive = second.as_ref().unwrap_or(&linux).connect("archive").await?;
        println!(
            "F01 independent sshd instances: {}",
            if second.is_some() { 2 } else { 1 }
        );
        let folder = deploy.home().join(format!("transfer-{}", Uuid::new_v4()));
        deploy.mkdir(&folder).await?;
        relay(&deploy, &archive, &folder).await?;
        interrupt(&linux, &archive, &folder, false).await?;
        interrupt(&linux, &archive, &folder, true).await?;
        for entry in deploy.list(&folder).await? {
            ensure!(
                entry.path.parent() == Some(folder.as_path())
                    && entry.kind == Kind::File
                    && (crate::policy::is_staging_path(&entry.path)
                        || matches!(
                            entry.path.file_name().and_then(OsStr::to_str),
                            Some("部署说明.txt" | "完整 版本.bin" | "受限 目录.txt")
                        )),
                "unexpected fixture artifact"
            );
            deploy.remove(&entry.path, false).await?;
        }
        deploy.remove(&folder, true).await?;
        archive.close();
        deploy.close();
        Ok(())
    })
    .await?
}
