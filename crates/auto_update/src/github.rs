use anyhow::{Context as _, Result, ensure};
use http_client::{
    AsyncBody, HttpClient, HttpRequestExt as _, RedirectPolicy, Request, Response, StatusCode, Url,
    http::header::LOCATION,
};
use semver::Version;
use serde::Deserialize;
use smol::io::AsyncReadExt as _;
use std::time::Duration;

pub(super) const LATEST: &str = "https://api.github.com/repos/Refinex-Space/luma/releases/latest";
const MAX_METADATA_BYTES: u64 = 1024 * 1024;
const MAX_INSTALLER_BYTES: u64 = 2 * 1024 * 1024 * 1024;

pub(super) struct Installer {
    pub version: String,
    pub url: String,
    pub size: u64,
    pub digest: String,
}

#[derive(Deserialize)]
struct Release {
    tag_name: String,
    draft: bool,
    prerelease: bool,
    assets: Vec<Asset>,
}

#[derive(Deserialize)]
struct Asset {
    name: String,
    state: String,
    browser_download_url: String,
    size: u64,
    digest: Option<String>,
}

pub(super) fn filename(os: &str, arch: &str) -> Result<String> {
    ensure!(
        matches!(arch, "aarch64" | "x86_64"),
        "Unsupported architecture"
    );
    match os {
        "macos" => Ok(format!("Luma-{arch}.dmg")),
        "linux" => Ok(format!("luma-linux-{arch}.tar.gz")),
        "windows" => Ok(format!("Luma-{arch}.exe")),
        _ => anyhow::bail!("Unsupported platform"),
    }
}

impl Release {
    fn installer(self, filename: &str) -> Result<Installer> {
        ensure!(
            !self.draft && !self.prerelease,
            "Expected a published stable release"
        );
        let version = self
            .tag_name
            .strip_prefix('v')
            .context("Expected a version tag")?;
        let parsed = Version::parse(version)?;
        ensure!(
            parsed.pre.is_empty() && parsed.build.is_empty(),
            "Expected a stable version"
        );
        let mut matches = self
            .assets
            .into_iter()
            .filter(|asset| asset.name == filename);
        let asset = matches.next().context("No matching Luma installer")?;
        ensure!(
            matches.next().is_none() && asset.state == "uploaded",
            "Invalid installer entry"
        );
        let url = format!(
            "{}/download/{}/{filename}",
            release_channel::RELEASES_URL,
            self.tag_name
        );
        ensure!(asset.browser_download_url == url, "Unexpected release URL");
        ensure!(
            (1..=MAX_INSTALLER_BYTES).contains(&asset.size),
            "Invalid installer size"
        );
        let digest = asset.digest.context("Missing installer digest")?;
        ensure!(
            digest.strip_prefix("sha256:").is_some_and(|hash| {
                hash.len() == 64 && hash.bytes().all(|byte| byte.is_ascii_hexdigit())
            }),
            "Invalid installer digest"
        );
        Ok(Installer {
            version: version.to_owned(),
            url,
            size: asset.size,
            digest,
        })
    }
}

pub(super) async fn latest(client: &dyn HttpClient) -> Result<Installer> {
    let request = Request::get(LATEST)
        .follow_redirects(RedirectPolicy::NoFollow)
        .timeout(Duration::from_secs(30))
        .body(AsyncBody::default())?;
    let response = client.send(request).await?;
    ensure!(
        response.status() == StatusCode::OK,
        "GitHub release check failed ({})",
        response.status()
    );
    let mut body = Vec::new();
    response
        .into_body()
        .take(MAX_METADATA_BYTES + 1)
        .read_to_end(&mut body)
        .await?;
    ensure!(
        body.len() as u64 <= MAX_METADATA_BYTES,
        "Release metadata too large"
    );
    let release: Release = serde_json::from_slice(&body)?;
    release.installer(&filename(std::env::consts::OS, std::env::consts::ARCH)?)
}

pub(super) async fn download(client: &dyn HttpClient, url: &str) -> Result<Response<AsyncBody>> {
    let mut url = Url::parse(url)?;
    for _ in 0..=3 {
        let request = Request::get(url.as_str())
            .follow_redirects(RedirectPolicy::NoFollow)
            .timeout(Duration::from_secs(60 * 60))
            .body(AsyncBody::default())?;
        let response = client
            .send(request)
            .await
            .map_err(|_| anyhow::anyhow!("Could not connect to GitHub Releases"))?;
        if !response.status().is_redirection() {
            ensure!(
                response.status() == StatusCode::OK,
                "Installer download failed ({})",
                response.status()
            );
            return Ok(response);
        }
        let location = response
            .headers()
            .get(LOCATION)
            .context("Missing release redirect")?;
        url = Url::parse(location.to_str()?)?;
        ensure!(
            url.scheme() == "https"
                && url.username().is_empty()
                && url.password().is_none()
                && url.port().is_none()
                && matches!(
                    url.host_str(),
                    Some("release-assets.githubusercontent.com" | "objects.githubusercontent.com")
                ),
            "Untrusted release redirect"
        );
    }
    anyhow::bail!("Too many release redirects")
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use serde_json::{Value, json};
    use sha2::{Digest as _, Sha256};
    use std::env::consts::{ARCH, OS};

    pub(crate) fn fixture(version: &str, bytes: &[u8]) -> Value {
        let name = filename(OS, ARCH).expect("supported test platform");
        json!({
            "tag_name": format!("v{version}"),
            "draft": false,
            "prerelease": false,
            "assets": [{
                "name": name,
                "state": "uploaded",
                "size": bytes.len(),
                "digest": format!("sha256:{:x}", Sha256::digest(bytes)),
                "browser_download_url": format!("https://github.com/Refinex-Space/luma/releases/download/v{version}/{name}")
            }]
        })
    }

    #[test]
    fn platform_names_match_release_workflow() -> Result<()> {
        for arch in ["aarch64", "x86_64"] {
            assert_eq!(filename("macos", arch)?, format!("Luma-{arch}.dmg"));
            assert_eq!(filename("windows", arch)?, format!("Luma-{arch}.exe"));
            assert_eq!(
                filename("linux", arch)?,
                format!("luma-linux-{arch}.tar.gz")
            );
        }
        assert!(filename("macos", "arm").is_err());
        assert!(filename("unknown", "x86_64").is_err());
        Ok(())
    }

    #[test]
    fn only_accept_published_matching_installers() -> Result<()> {
        let name = filename(OS, ARCH)?;
        let valid = fixture("1.2.3", b"installer");
        let parse = |json| serde_json::from_value::<Release>(json)?.installer(&name);
        assert_eq!(parse(valid.clone())?.version, "1.2.3");
        for (path, replacement) in [
            ("/draft", json!(true)),
            ("/prerelease", json!(true)),
            ("/tag_name", json!("v1.2.3-beta")),
            ("/assets/0/name", json!("Zed-aarch64.dmg")),
            ("/assets/0/state", json!("open")),
            ("/assets/0/size", json!(0)),
            ("/assets/0/size", json!(MAX_INSTALLER_BYTES + 1)),
            ("/assets/0/digest", Value::Null),
            ("/assets/0/digest", json!("sha256:malformed")),
            (
                "/assets/0/browser_download_url",
                json!("https://example.com/installer"),
            ),
            ("/assets", json!([valid["assets"][0], valid["assets"][0]])),
        ] {
            let mut invalid = valid.clone();
            *invalid.pointer_mut(path).expect("fixture field") = replacement;
            assert!(parse(invalid).is_err(), "accepted {path}");
        }
        assert!(parse(fixture("1.2.3+build", b"installer")).is_err());
        Ok(())
    }
}
