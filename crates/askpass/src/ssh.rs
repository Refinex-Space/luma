use anyhow::{Context as _, Result, ensure};
use std::path::{Path, PathBuf};

/// One OpenSSH process in a private session directory. A terminal's output and
/// server banners are untrusted. Only inspect the client's separate -E stream.
#[derive(Clone)]
pub struct SshAuthentication {
    path: PathBuf,
}

impl SshAuthentication {
    pub fn new(directory: &Path) -> Self {
        Self {
            path: directory.join("authentication.log"),
        }
    }

    pub fn arguments(&self) -> Result<Vec<String>> {
        Ok(vec![
            "-E".into(),
            self.path
                .to_str()
                .context("Invalid SSH session directory")?
                .to_owned(),
            "-oLogLevel=VERBOSE".into(),
            // Older clients can still connect. Without a method marker automatic
            // authentication must fall back to a manual response.
            "-oIgnoreUnknown=LogVerbose".into(),
            "-oLogVerbose=*:authmethod_get():*".into(),
        ])
    }

    async fn read(&self) -> Result<String> {
        use smol::io::AsyncReadExt as _;
        const LIMIT: u64 = 64 * 1024;
        let file = smol::fs::File::open(&self.path).await?;
        let mut contents = String::new();
        let size = file.take(LIMIT + 1).read_to_string(&mut contents).await?;
        ensure!(
            size as u64 <= LIMIT && contents.ends_with('\n'),
            "Incomplete SSH authentication record"
        );
        Ok(contents)
    }

    pub async fn requesting_password(&self) -> bool {
        self.read()
            .await
            .is_ok_and(|contents| password_method(&contents))
    }

    pub async fn subsystem_unavailable(&self) -> bool {
        self.read()
            .await
            .is_ok_and(|contents| subsystem_rejected(&contents))
    }

    pub async fn tunnel_ready(&self) -> bool {
        self.read().await.is_ok_and(|contents| {
            contents.lines().any(|line| {
                line == "debug1: Entering interactive session."
                    || line
                        == "debug1: forwarding_success: all expected forwarding replies received"
            })
        })
    }

    pub async fn authenticated(&self, host: &str, port: Option<u16>) -> bool {
        self.read()
            .await
            .is_ok_and(|contents| password_success(&contents, host, port))
    }
}

fn subsystem_rejected(contents: &str) -> bool {
    // A cancelled login, a timeout and a missing subsystem all close the SFTP
    // pipe. Only the last one may fall back to a separate command connection.
    let mut lines = contents.lines();
    lines.any(|line| line.starts_with("Authenticated to ") && line.ends_with("\"."))
        && lines.any(|line| {
            line.strip_prefix("subsystem request failed on channel ")
                .is_some_and(|number| number.parse::<u32>().is_ok())
        })
}

fn partial_success(contents: &str) -> bool {
    contents.lines().any(|line| {
        line.starts_with("Authenticated using ") && line.ends_with(" with partial success.")
    })
}

fn password_method(contents: &str) -> bool {
    if partial_success(contents) {
        return false;
    }
    contents
        .lines()
        .rev()
        .find_map(|line| {
            if line.starts_with("Authenticated ") {
                return Some(false);
            }
            let line = line.strip_prefix("debug1: ")?;
            let (_, method) = line.split_once(": Next authentication method: ")?;
            Some(line.contains(":authmethod_get():") && method == "password")
        })
        .unwrap_or(false)
}

fn password_success(contents: &str, host: &str, port: Option<u16>) -> bool {
    let mut results = contents
        .lines()
        .filter(|line| line.starts_with("Authenticated to "));
    let Some((target, peer)) = results
        .next()
        .and_then(|line| line.strip_prefix("Authenticated to "))
        .and_then(|line| line.strip_suffix(") using \"password\"."))
        .and_then(|line| line.split_once(" (["))
    else {
        return false;
    };
    results.next().is_none()
        && !partial_success(contents)
        && target.eq_ignore_ascii_case(host)
        && peer.rsplit_once("]:").is_some_and(|(address, number)| {
            address.parse::<std::net::IpAddr>().is_ok()
                && number
                    .parse::<u16>()
                    .is_ok_and(|parsed| parsed != 0 && port.is_none_or(|port| parsed == port))
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    const METHOD: &str = "debug1: sshconnect2.c:authmethod_get():2355 (bin=ssh, pid=100): Next authentication method: password\r\n";
    const SUCCESS: &str = "Authenticated to DEV.example ([::1]:2200) using \"password\".\r\n";

    #[test]
    fn command_probe_requires_authenticated_subsystem_rejection() {
        let rejected = "subsystem request failed on channel 0\r\n";
        assert!(subsystem_rejected(&format!("{SUCCESS}{rejected}")));
        assert!(!subsystem_rejected(&format!("{METHOD}{rejected}")));
        assert!(!subsystem_rejected(&format!(
            "{SUCCESS}Connection timed out\n"
        )));
        assert!(!subsystem_rejected(&format!("{METHOD}Permission denied\n")));
        let partial = "Authenticated using \"keyboard-interactive\" with partial success.\n";
        assert!(!password_method(&format!("{partial}{METHOD}")));
        assert!(!password_success(
            &format!("{partial}{SUCCESS}"),
            "dev.example",
            Some(2200)
        ));
    }

    #[test]
    fn only_the_active_password_method_and_matching_complete_login_are_accepted() -> Result<()> {
        assert!(password_method(METHOD));
        assert!(password_method(
            &METHOD.replace("sshconnect2.c", r"..\sshconnect2.c")
        ));
        assert!(!password_method(&format!(
            "{METHOD}{}",
            METHOD.replace("password", "keyboard-interactive")
        )));
        assert!(!password_method(&format!("{METHOD}{SUCCESS}")));
        assert!(!password_method(
            "debug1: server: Next authentication method: password\n"
        ));
        assert!(password_success(SUCCESS, "dev.example", Some(2200)));
        assert!(!password_success(SUCCESS, "dev.example", Some(22)));
        assert!(!password_success(SUCCESS, "other.example", Some(2200)));
        for invalid in [
            format!("banner: {SUCCESS}"),
            SUCCESS.replace("password", "keyboard-interactive"),
            SUCCESS.replace("password", "publickey"),
            SUCCESS.replace("[::1]:2200", "via proxy"),
            format!("{SUCCESS}{SUCCESS}"),
        ] {
            assert!(!password_success(&invalid, "dev.example", None));
        }
        let folder = tempfile::tempdir()?;
        let auth = SshAuthentication::new(folder.path());
        for invalid in [
            METHOD.trim_end().to_owned(),
            format!("{}\n{METHOD}", "x".repeat(65536)),
        ] {
            std::fs::write(&auth.path, invalid)?;
            assert!(!smol::block_on(auth.requesting_password()));
        }
        Ok(())
    }
}
