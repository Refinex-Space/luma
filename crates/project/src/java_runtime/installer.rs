use anyhow::{Context as _, Result, bail, ensure};
use async_compression::futures::bufread::GzipDecoder;
use futures::{AsyncRead, AsyncReadExt as _, StreamExt as _, io::BufReader};
use http_client::{
    AsyncBody, HttpClient, HttpRequestExt as _, RedirectPolicy, Request, StatusCode,
};
use serde::Deserialize;
use sha2::{Digest as _, Sha256};
use std::{
    env, fs,
    io::{Read as _, Seek as _, SeekFrom, Write as _},
    path::{Component, Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use url::Url;
use util::paths::SanitizedPath;

const MAX_DOWNLOAD: u64 = 512 * 1024 * 1024;
const MAX_EXPANDED: u64 = 1536 * 1024 * 1024;
const MAX_ENTRIES: usize = 20_000;
const MAX_METADATA: u64 = 256 * 1024;
const RECEIPT: &str = ".luma-sha256";

#[derive(Clone, Debug)]
pub struct JdkDownload {
    pub major: u32,
    pub version: String,
    pub size: u64,
    url: Url,
    checksum: String,
}

#[derive(Deserialize)]
struct Asset {
    vendor: String,
    release_name: String,
    binary: Binary,
    version: Version,
}

#[derive(Deserialize)]
struct Version {
    major: u32,
    openjdk_version: String,
}

#[derive(Deserialize)]
struct Binary {
    architecture: String,
    os: String,
    image_type: String,
    jvm_impl: String,
    package: Package,
}

#[derive(Deserialize)]
struct Package {
    link: String,
    name: String,
    checksum: String,
    size: u64,
}

fn platform() -> Result<(&'static str, &'static str)> {
    let os = match env::consts::OS {
        "macos" => "mac",
        "linux" => "linux",
        "windows" => "windows",
        other => bail!("Unsupported operating system for Temurin: {other}"),
    };
    let architecture = match env::consts::ARCH {
        "x86_64" => "x64",
        "aarch64" => "aarch64",
        other => bail!("Unsupported architecture for Temurin: {other}"),
    };
    Ok((os, architecture))
}

async fn request(
    client: &dyn HttpClient,
    url: &Url,
    seconds: u64,
) -> Result<http_client::Response<AsyncBody>> {
    let request = Request::get(url.as_str())
        .follow_redirects(RedirectPolicy::NoFollow)
        .timeout(Duration::from_secs(seconds))
        .body(AsyncBody::empty())?;
    // GitHub release redirects carry temporary credentials in the query string.
    client
        .send(request)
        .await
        .map_err(|_| anyhow::anyhow!("Unable to reach the JDK download service"))
}

pub async fn latest(client: Arc<dyn HttpClient>, major: u32) -> Result<JdkDownload> {
    ensure!(
        matches!(major, 8 | 11 | 17 | 21 | 25),
        "Unsupported Temurin JDK {major}"
    );
    let (os, architecture) = platform()?;
    let url = Url::parse(&format!(
        "https://api.adoptium.net/v3/assets/latest/{major}/hotspot?architecture={architecture}&image_type=jdk&os={os}&vendor=eclipse"
    ))?;
    let response = request(client.as_ref(), &url, 30).await?;
    ensure!(
        response.status() == StatusCode::OK,
        "Adoptium returned HTTP {}",
        response.status()
    );
    let mut bytes = Vec::new();
    response
        .into_body()
        .take(MAX_METADATA + 1)
        .read_to_end(&mut bytes)
        .await?;
    ensure!(
        bytes.len() as u64 <= MAX_METADATA,
        "Adoptium metadata is too large"
    );
    let assets: Vec<Asset> = serde_json::from_slice(&bytes).context("Invalid Adoptium response")?;
    let asset = assets
        .into_iter()
        .find(|asset| {
            asset.vendor == "eclipse"
                && asset.version.major == major
                && asset.binary.os == os
                && asset.binary.architecture == architecture
                && asset.binary.image_type == "jdk"
                && asset.binary.jvm_impl == "hotspot"
        })
        .with_context(|| format!("No Temurin JDK {major} for {os} {architecture}"))?;
    let package = asset.binary.package;
    let version = asset
        .version
        .openjdk_version
        .split(['+', '-'])
        .next()
        .context("Missing JDK version")?;
    let tag = asset.release_name;
    let extension = if os == "windows" { ".zip" } else { ".tar.gz" };
    ensure!(
        (tag.starts_with(&format!("jdk-{major}."))
            || tag.starts_with(&format!("jdk-{major}+"))
            || (major == 8 && tag.starts_with("jdk8u")))
            && !tag.contains("ea")
            && tag
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b".+-".contains(&byte))
            && package
                .name
                .starts_with(&format!("OpenJDK{major}U-jdk_{architecture}_{os}_hotspot_"))
            && package.name.ends_with(extension)
            && package
                .name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
            && package.link
                == format!(
                    "https://github.com/adoptium/temurin{major}-binaries/releases/download/{}/{}",
                    tag.replace('+', "%2B"),
                    package.name
                ),
        "Unexpected Temurin release source"
    );
    ensure!(
        package.checksum.len() == 64
            && package
                .checksum
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit()),
        "Invalid Temurin SHA-256 checksum"
    );
    let download = JdkDownload {
        major,
        version: version.to_owned(),
        size: package.size,
        checksum: package.checksum.to_ascii_lowercase(),
        url: Url::parse(&package.link)?,
    };
    download.validate()?;
    Ok(download)
}

impl JdkDownload {
    fn validate(&self) -> Result<()> {
        ensure!(
            (1..=MAX_DOWNLOAD).contains(&self.size),
            "Invalid Temurin archive size"
        );
        ensure!(
            !self.version.is_empty()
                && self.version.len() <= 64
                && self
                    .version
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || b"._".contains(&byte))
                && super::major(&self.version) == Some(self.major),
            "Invalid Temurin JDK version"
        );
        Ok(())
    }

    fn destination(&self, root: &Path) -> PathBuf {
        root.join(format!(
            "temurin-{}-{}-{:.16}",
            self.version,
            env::consts::ARCH,
            self.checksum
        ))
    }

    fn inspect(&self, directory: &Path) -> Result<PathBuf> {
        let home = jdk_home(directory);
        ensure!(
            SanitizedPath::new(&home.canonicalize()?).as_path() == home,
            "Unexpected JDK directory link"
        );
        let installation = super::inspect_jdk(&home, &[])?;
        super::check_compatibility(&installation, super::JdkRole::Project, None)?;
        ensure!(
            installation.home == home
                && installation.major == self.major
                && installation.version == self.version
                && installation.architecture == env::consts::ARCH,
            "Downloaded JDK does not match the expected home, version or architecture"
        );
        Ok(home)
    }

    fn existing(&self, directory: &Path) -> Result<PathBuf> {
        let receipt = directory.join(RECEIPT);
        ensure!(
            directory.symlink_metadata()?.is_dir()
                && receipt
                    .symlink_metadata()
                    .is_ok_and(|metadata| metadata.is_file() && metadata.len() == 64)
                && fs::read_to_string(receipt)? == self.checksum,
            "JDK destination already exists and cannot be replaced"
        );
        self.inspect(directory)
    }

    async fn fetch(
        &self,
        client: &dyn HttpClient,
        path: &Path,
        progress: impl Fn(u64, u64),
    ) -> Result<()> {
        let mut response = request(client, &self.url, 1200).await?;
        if response.status().is_redirection() {
            let location = response
                .headers()
                .get("location")
                .context("Missing GitHub release location")?
                .to_str()?;
            let url = Url::parse(location)?;
            ensure!(
                url.scheme() == "https"
                    && url.port().is_none()
                    && url.username().is_empty()
                    && url.password().is_none()
                    && matches!(
                        url.host_str(),
                        Some(
                            "release-assets.githubusercontent.com"
                                | "objects.githubusercontent.com"
                        )
                    ),
                "Unexpected GitHub release redirect"
            );
            response = request(client, &url, 1200).await?;
        }
        ensure!(
            response.status() == StatusCode::OK,
            "JDK download returned HTTP {}",
            response.status()
        );
        if let Some(size) = response.headers().get("content-length") {
            ensure!(
                size.to_str()?.parse::<u64>()? == self.size,
                "JDK archive length mismatch"
            );
        }

        let mut file = fs::File::create_new(path)?;
        let mut hash = Sha256::new();
        let mut buffer = vec![0; 128 * 1024];
        let mut total = 0;
        let mut reported = 0;
        progress(0, self.size);
        loop {
            let count = response
                .body_mut()
                .read(&mut buffer)
                .await
                .map_err(|_| anyhow::anyhow!("JDK download interrupted"))?;
            if count == 0 {
                break;
            }
            total += count as u64;
            ensure!(total <= self.size, "JDK archive exceeds expected length");
            let chunk = &buffer[..count];
            file.write_all(chunk)?;
            hash.update(chunk);
            if total - reported >= 1024 * 1024 || total == self.size {
                progress(total, self.size);
                reported = total;
                smol::future::yield_now().await;
            }
        }
        ensure!(total == self.size, "Incomplete JDK archive");
        ensure!(
            format!("{:x}", hash.finalize()) == self.checksum,
            "JDK archive SHA-256 mismatch"
        );
        Ok(())
    }
}

fn jdk_home(directory: &Path) -> PathBuf {
    let directory = SanitizedPath::new(directory).as_path();
    if cfg!(target_os = "macos") {
        directory.join("Contents/Home")
    } else {
        directory.to_owned()
    }
}

/// Run on a background executor. The future owns all staging files until the atomic rename.
pub async fn install(
    client: Arc<dyn HttpClient>,
    download: JdkDownload,
    progress: impl Fn(u64, u64) + Send + Sync + 'static,
) -> Result<PathBuf> {
    install_in(&paths::data_dir().join("jdks"), client, download, progress).await
}

async fn install_in(
    root: &Path,
    client: Arc<dyn HttpClient>,
    download: JdkDownload,
    progress: impl Fn(u64, u64),
) -> Result<PathBuf> {
    download.validate()?;
    fs::create_dir_all(root).context("Cannot create the JDK installation directory")?;
    ensure!(
        root.symlink_metadata()?.is_dir(),
        "Invalid JDK installation directory"
    );
    let root = root.canonicalize()?;
    let destination = download.destination(&root);
    match destination.symlink_metadata() {
        Ok(_) => return download.existing(&destination),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    #[cfg(unix)]
    if root.metadata()?.permissions().readonly() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "The JDK installation directory is read-only",
        )
        .into());
    }
    let mut staging = tempfile::Builder::new();
    staging.prefix(".temurin-");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        staging.permissions(fs::Permissions::from_mode(0o700));
    }
    let staging = staging
        .tempdir_in(&root)
        .context("Cannot create a private JDK staging directory")?;
    let archive = staging.path().join("archive");
    download.fetch(client.as_ref(), &archive, progress).await?;
    let unpacked = staging.path().join("unpacked");
    fs::create_dir(&unpacked)?;
    if download.url.path().ends_with(".zip") {
        unpack_zip(&archive, &unpacked).await?;
    } else {
        unpack_tar(&archive, &unpacked).await?;
    }
    let mut roots = fs::read_dir(&unpacked)?;
    let directory = roots.next().context("Empty JDK archive")??.path();
    ensure!(
        roots.next().is_none() && directory.is_dir(),
        "Expected one JDK directory"
    );
    download.inspect(&directory)?;
    fs::File::create_new(directory.join(RECEIPT))?.write_all(download.checksum.as_bytes())?;
    smol::future::yield_now().await;
    match publish(&directory, &destination) {
        Ok(()) => Ok(jdk_home(&destination)),
        Err(_) if destination.symlink_metadata().is_ok() => download.existing(&destination),
        Err(error) => Err(error).context("Cannot publish the verified JDK"),
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn publish(directory: &Path, destination: &Path) -> std::io::Result<()> {
    use rustix::fs::{CWD, RenameFlags, renameat_with};
    Ok(renameat_with(
        CWD,
        directory,
        CWD,
        destination,
        RenameFlags::NOREPLACE,
    )?)
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn publish(directory: &Path, destination: &Path) -> std::io::Result<()> {
    fs::rename(directory, destination)
}

fn checked_path(root: &Path, name: &str) -> Result<PathBuf> {
    ensure!(
        !name.is_empty()
            && name.len() <= 1024
            && !name.contains(['\\', ':', '\0'])
            && name.split('/').count() <= 32
            && Path::new(name)
                .components()
                .all(|component| matches!(component, Component::Normal(_))),
        "Unsafe JDK archive path"
    );
    for part in name.trim_end_matches('/').split('/') {
        let stem = part
            .split('.')
            .next()
            .unwrap_or_default()
            .trim_end()
            .to_ascii_uppercase();
        ensure!(
            !part.is_empty()
                && !part.ends_with(['.', ' '])
                && !matches!(
                    stem.as_str(),
                    "CON" | "NUL" | "PRN" | "AUX" | "CONIN$" | "CONOUT$"
                )
                && !["COM", "LPT"]
                    .iter()
                    .any(|prefix| stem.strip_prefix(prefix).is_some_and(|suffix| {
                        matches!(
                            suffix,
                            "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
                        )
                    })),
            "Unsafe JDK archive filename"
        );
    }
    Ok(root.join(name))
}

async fn extract_file(
    path: &Path,
    reader: impl AsyncRead + Unpin,
    size: u64,
    remaining: &mut u64,
    executable: bool,
) -> Result<()> {
    ensure!(
        size <= *remaining && size <= MAX_DOWNLOAD,
        "JDK archive expands beyond the allowed size"
    );
    *remaining -= size;
    fs::create_dir_all(path.parent().context("Invalid archive path")?)?;
    let mut file = fs::File::create_new(path)?;
    let mut reader = reader.take(size + 1);
    let mut buffer = vec![0; 128 * 1024];
    let mut written = 0;
    loop {
        let count = reader.read(&mut buffer).await?;
        if count == 0 {
            break;
        }
        written += count as u64;
        ensure!(written <= size, "Oversized JDK archive entry");
        file.write_all(&buffer[..count])?;
        smol::future::yield_now().await;
    }
    ensure!(written == size, "Incomplete JDK archive entry");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(fs::Permissions::from_mode(if executable {
            0o700
        } else {
            0o600
        }))?;
    }
    #[cfg(not(unix))]
    let _ = executable;
    Ok(())
}

async fn unpack_tar(archive: &Path, root: &Path) -> Result<()> {
    let reader = GzipDecoder::new(BufReader::new(smol::fs::File::open(archive).await?));
    let archive = async_tar::Archive::new(reader.take(MAX_EXPANDED + 1));
    let mut entries = archive.clone().entries()?.enumerate();
    let mut remaining = MAX_EXPANDED;
    let mut licenses = Vec::new();
    while let Some((index, entry)) = entries.next().await {
        ensure!(index < MAX_ENTRIES, "Too many JDK archive entries");
        let mut entry = entry?;
        let path = checked_path(root, std::str::from_utf8(&entry.path_bytes())?)?;
        let kind = entry.header().entry_type();
        let size = entry.header().size()?;
        if kind.is_dir() && size == 0 {
            fs::create_dir_all(path)?;
        } else if kind.is_file() {
            let executable = entry.header().mode()? & 0o111 != 0;
            extract_file(&path, &mut entry, size, &mut remaining, executable).await?;
        } else if kind.is_symlink() && size == 0 {
            // Linux Temurin shares license texts across modules. Materialize only those texts
            // after reading every entry, so extraction never follows a link from the archive.
            let legal = path
                .parent()
                .and_then(Path::parent)
                .context("Invalid license path")?;
            let filename = path.file_name().context("Invalid license filename")?;
            ensure!(
                legal.starts_with(root)
                    && legal.ends_with("legal")
                    && entry.link_name()?.as_deref()
                        == Some(Path::new("../java.base").join(filename).as_path()),
                "Unsafe JDK archive link"
            );
            licenses.push((legal.join("java.base").join(filename), path));
        } else {
            bail!("Unsupported JDK archive entry");
        }
    }
    drop(entries);
    // TAR can finish before gzip validates the stream trailer.
    let mut remainder = archive
        .into_inner()
        .map_err(|_| anyhow::anyhow!("JDK archive is still in use"))?;
    futures::io::copy(&mut remainder, &mut futures::io::sink()).await?;
    ensure!(
        remainder.limit() > 0,
        "JDK TAR expands beyond the allowed size"
    );
    for (source, path) in licenses {
        let file = smol::fs::File::open(source).await?;
        let size = file.metadata().await?.len();
        extract_file(&path, file, size, &mut remaining, false).await?;
    }
    Ok(())
}

async fn unpack_zip(archive: &Path, root: &Path) -> Result<()> {
    // The seek reader allocates its entire index from the declared entry count. Temurin
    // uses standard ZIP without a comment, so reject ZIP64 before allocating that index.
    let mut file = fs::File::open(archive)?;
    let mut footer = [0u8; 42];
    file.seek(SeekFrom::End(-42))?;
    file.read_exact(&mut footer)?;
    ensure!(
        footer[20..].starts_with(b"PK\x05\x06")
            && footer.ends_with(&[0, 0])
            && !footer.starts_with(b"PK\x06\x07")
            && usize::from(u16::from_le_bytes([footer[30], footer[31]])) <= MAX_ENTRIES,
        "Invalid or oversized JDK ZIP directory"
    );
    let mut archive =
        async_zip::base::read::seek::ZipFileReader::new(BufReader::new(smol::fs::File::from(file)))
            .await?;
    let mut remaining = MAX_EXPANDED;
    for index in 0..archive.file().entries().len() {
        let mut reader = archive.reader_with_entry(index).await?;
        let entry = reader.entry();
        let path = checked_path(root, entry.filename().as_str()?)?;
        let mode = entry.external_file_attribute() >> 16;
        let kind = mode & 0o170000;
        let size = entry.uncompressed_size();
        let checksum = entry.crc32();
        ensure!(
            entry.external_file_attribute() & 0x400 == 0,
            "Unsupported JDK reparse point"
        );
        if entry.dir()? {
            ensure!(
                matches!(kind, 0 | 0o040000) && size == 0,
                "Invalid JDK ZIP directory"
            );
            fs::create_dir_all(path)?;
        } else {
            ensure!(matches!(kind, 0 | 0o100000), "Unsafe JDK ZIP link");
            extract_file(&path, &mut reader, size, &mut remaining, mode & 0o111 != 0).await?;
            ensure!(
                reader.compute_hash() == checksum,
                "JDK ZIP entry checksum mismatch"
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_zip::{Compression, ZipEntryBuilder, base::write::ZipFileWriter};
    use http_client::{FakeHttpClient, Response};
    use serde_json::json;

    fn client(bytes: Vec<u8>) -> Arc<dyn HttpClient> {
        FakeHttpClient::create(move |_| {
            let body = bytes.clone().into();
            async move { Ok(Response::new(body)) }
        })
    }

    fn package(bytes: &[u8], version: &str) -> Result<JdkDownload> {
        Ok(JdkDownload {
            major: 21,
            version: version.to_owned(),
            size: bytes.len() as u64,
            url: Url::parse(
                "https://github.com/adoptium/temurin21-binaries/releases/download/jdk-21%2B1/test.zip",
            )?,
            checksum: format!("{:x}", Sha256::digest(bytes)),
        })
    }

    async fn fixture(version: &str) -> Result<(Arc<dyn HttpClient>, JdkDownload)> {
        let mut zip = ZipFileWriter::new(Vec::new());
        let root = if cfg!(target_os = "macos") {
            "jdk/Contents/Home"
        } else {
            "jdk"
        };
        let release = format!(
            "JAVA_VERSION=\"{version}\"\nIMPLEMENTOR=\"Eclipse Adoptium\"\nOS_ARCH=\"{}\"\n",
            env::consts::ARCH
        );
        for (name, data, mode) in [
            (
                format!("bin/java{}", env::consts::EXE_SUFFIX),
                "java",
                0o107777,
            ),
            (
                format!("bin/javac{}", env::consts::EXE_SUFFIX),
                "javac",
                0o100755,
            ),
            ("release".to_owned(), release.as_str(), 0o100644),
            ("lib/modules".to_owned(), "modules", 0o100644),
        ] {
            let entry = ZipEntryBuilder::new(format!("{root}/{name}").into(), Compression::Deflate)
                .external_file_attribute(mode << 16);
            zip.write_entry_whole(entry, data.as_bytes()).await?;
        }
        let bytes = zip.close().await?;
        let download = package(&bytes, version)?;
        Ok((client(bytes), download))
    }

    #[test]
    fn checks_release_metadata_and_redirects_before_downloading() -> Result<()> {
        smol::block_on(async {
            let (os, architecture) = platform()?;
            let extension = if os == "windows" { "zip" } else { "tar.gz" };
            let filename =
                format!("OpenJDK21U-jdk_{architecture}_{os}_hotspot_21.0.2_7.{extension}");
            let metadata = json!([{
                "vendor": "eclipse", "release_name": "jdk-21.0.2+7",
                "version": {"major": 21, "openjdk_version": "21.0.2+7-LTS"},
                "binary": {
                    "architecture": architecture, "os": os, "jvm_impl": "hotspot", "image_type": "jdk",
                    "package": {
                        "size": 42, "name": filename,
                        "link": format!("https://github.com/adoptium/temurin21-binaries/releases/download/jdk-21.0.2%2B7/{filename}"),
                        "checksum": "ab".repeat(32)
                    }
                }
            }]);
            let download = latest(client(serde_json::to_vec(&metadata)?), 21).await?;
            assert_eq!(download.version, "21.0.2");
            assert_eq!(download.size, 42);
            assert!(latest(client(Vec::new()), 22).await.is_err());
            for (pointer, value) in [
                (
                    "/0/binary/package/link",
                    json!("https://example.com/fake.zip"),
                ),
                ("/0/binary/package/checksum", json!("x".repeat(64))),
                ("/0/binary/package/size", json!(MAX_DOWNLOAD + 1)),
                ("/0/binary/architecture", json!("other")),
                ("/0/vendor", json!("other")),
                ("/0/binary/image_type", json!("jre")),
            ] {
                let mut invalid = metadata.clone();
                *invalid.pointer_mut(pointer).context("Invalid test field")? = value;
                assert!(
                    latest(client(serde_json::to_vec(&invalid)?), 21)
                        .await
                        .is_err(),
                    "{pointer}"
                );
            }
            let root = tempfile::tempdir()?;
            let redirect = FakeHttpClient::create(|_| async {
                Ok(Response::builder()
                    .status(302)
                    .header(
                        "location",
                        "https://release-assets.githubusercontent.com.example.com/file",
                    )
                    .body(AsyncBody::empty())?)
            });
            let error = install_in(root.path(), redirect, download, |_, _| {})
                .await
                .expect_err("redirect must be rejected");
            assert!(error.to_string().contains("redirect"));
            assert_eq!(root.path().read_dir()?.count(), 0);
            Ok(())
        })
    }

    #[test]
    fn refuses_unsafe_paths_links_and_oversized_entries() -> Result<()> {
        smol::block_on(async {
            let sandbox = tempfile::tempdir()?;
            let root = sandbox.path().join("staging");
            fs::create_dir(&root)?;
            for name in [
                "../escape",
                "/root",
                "jdk/../../escape",
                "C:/escape",
                "jdk\\..\\escape",
                "jdk/release:ads",
                "jdk/NUL.txt",
                "jdk/COM1",
                "jdk/.. /name",
            ] {
                assert!(checked_path(&root, name).is_err(), "{name}");
            }
            let archive = sandbox.path().join("archive");
            for (name, mode) in [("../escape", 0o100644u32), ("jdk/file", 0o120777)] {
                let mut writer = ZipFileWriter::new(Vec::new());
                let entry = ZipEntryBuilder::new(name.into(), Compression::Stored)
                    .external_file_attribute(mode << 16);
                writer.write_entry_whole(entry, b"../escape").await?;
                fs::write(&archive, writer.close().await?)?;
                assert!(unpack_zip(&archive, &root).await.is_err());
            }
            let mut header = async_tar::Header::new_gnu();
            header.set_entry_type(async_tar::EntryType::Symlink);
            header.set_size(0);
            header.set_link_name("../../escape")?;
            let mut tar = async_tar::Builder::new(Vec::new());
            tar.append_data(&mut header, "jdk/bin", &[][..]).await?;
            let mut compressed = Vec::new();
            async_compression::futures::bufread::GzipEncoder::new(futures::io::Cursor::new(
                tar.into_inner().await?,
            ))
            .read_to_end(&mut compressed)
            .await?;
            fs::write(&archive, compressed)?;
            let error = unpack_tar(&archive, &root)
                .await
                .expect_err("link must be rejected");
            assert!(error.to_string().contains("link"));
            assert!(!sandbox.path().join("escape").exists());
            let mut remaining = 10;
            let path = root.join("large");
            assert!(
                extract_file(&path, &[][..], 11, &mut remaining, false)
                    .await
                    .is_err()
            );
            assert!(!path.exists());
            assert!(
                extract_file(&path, &b"excess"[..], 2, &mut remaining, false)
                    .await
                    .is_err()
            );
            Ok(())
        })
    }

    #[test]
    fn duplicate_requests_and_upgrades_preserve_the_previous_jdk() -> Result<()> {
        smol::block_on(async {
            let root = tempfile::tempdir()?;
            let (http, download) = fixture("21.0.1").await?;
            let (first, concurrent) = futures::try_join!(
                install_in(root.path(), http.clone(), download.clone(), |_, _| {}),
                install_in(root.path(), http, download.clone(), |_, _| {}),
            )?;
            assert_eq!(first, concurrent);
            let repeat = install_in(
                root.path(),
                FakeHttpClient::with_404_response(),
                download,
                |_, _| {},
            )
            .await?;
            assert_eq!(repeat, first);
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                assert_eq!(
                    fs::metadata(first.join("bin/java"))?.permissions().mode() & 0o7777,
                    0o700
                );
            }
            let (http, upgrade) = fixture("21.0.2").await?;
            let original = fs::read(first.join("release"))?;
            let second = install_in(root.path(), http, upgrade, |_, _| {}).await?;
            assert_ne!(first, second);
            assert_eq!(fs::read(first.join("release"))?, original);
            assert_eq!(root.path().read_dir()?.count(), 2);
            Ok(())
        })
    }

    #[test]
    fn damaged_and_cancelled_downloads_leave_no_staging_files_and_can_retry() -> Result<()> {
        smol::block_on(async {
            let root = tempfile::tempdir()?;
            let (http, old) = fixture("21.0.1").await?;
            let previous = install_in(root.path(), http, old, |_, _| {}).await?;
            let (http, upgrade) = fixture("21.0.2").await?;
            let corrupt = package(b"archive", "21.0.2")?;
            for (bytes, expected) in [
                (&b"damaged"[..], "SHA-256"),
                (&b"short"[..], "Incomplete"),
                (&b"excessive"[..], "length"),
            ] {
                let error = install_in(
                    root.path(),
                    client(bytes.to_vec()),
                    corrupt.clone(),
                    |_, _| {},
                )
                .await
                .expect_err("should reject corrupt download");
                assert!(error.to_string().contains(expected));
            }
            assert!(
                install_in(root.path(), client(b"archive".to_vec()), corrupt, |_, _| {})
                    .await
                    .is_err()
            );
            let mut pending = Box::pin(install_in(
                root.path(),
                http.clone(),
                upgrade.clone(),
                |_, _| {},
            ));
            assert!(futures::poll!(pending.as_mut()).is_pending());
            assert_eq!(root.path().read_dir()?.count(), 2);
            drop(pending);
            assert_eq!(root.path().read_dir()?.count(), 1);
            assert!(previous.join("release").is_file());
            let retry = install_in(root.path(), http, upgrade, |_, _| {}).await?;
            assert_ne!(retry, previous);
            Ok(())
        })
    }

    #[test]
    fn never_replaces_an_unrecognized_destination() -> Result<()> {
        smol::block_on(async {
            let root = tempfile::tempdir()?;
            let (http, download) = fixture("21.0.2").await?;
            let destination = download.destination(root.path());
            fs::create_dir(&destination)?;
            assert!(
                install_in(root.path(), http, download, |_, _| {})
                    .await
                    .is_err()
            );
            assert!(destination.is_dir());
            assert_eq!(destination.read_dir()?.count(), 0);
            Ok(())
        })
    }

    #[cfg(unix)]
    #[test]
    fn refuses_linked_and_non_writable_installation_roots() -> Result<()> {
        use std::os::unix::fs::{PermissionsExt, symlink};
        smol::block_on(async {
            let sandbox = tempfile::tempdir()?;
            let root = sandbox.path().join("jdks");
            let linked = sandbox.path().join("link");
            fs::create_dir(&root)?;
            symlink(&root, &linked)?;
            let (http, download) = fixture("21.0.2").await?;
            assert!(
                install_in(&linked, http.clone(), download.clone(), |_, _| {})
                    .await
                    .is_err()
            );
            fs::set_permissions(&root, fs::Permissions::from_mode(0o500))?;
            let result = install_in(&root, http, download, |_, _| {}).await;
            fs::set_permissions(&root, fs::Permissions::from_mode(0o700))?;
            let error = result.expect_err("read-only directory should fail");
            assert_eq!(
                error
                    .downcast_ref::<std::io::Error>()
                    .map(std::io::Error::kind),
                Some(std::io::ErrorKind::PermissionDenied)
            );
            assert_eq!(root.read_dir()?.count(), 0);
            Ok(())
        })
    }

    async fn verify_real_jdk(client: Arc<dyn HttpClient>, download: JdkDownload) -> Result<()> {
        let sandbox = tempfile::tempdir()?;
        let version = download.version.clone();
        let home = install_in(sandbox.path(), client, download.clone(), |_, _| {}).await?;
        ensure!(home.starts_with(SanitizedPath::new(&sandbox.path().canonicalize()?).as_path()));
        for tool in ["java", "javac"] {
            let executable = home.join(format!("bin/{tool}{}", env::consts::EXE_SUFFIX));
            let result = smol::process::Command::new(executable)
                .env_clear()
                .env("HOME", sandbox.path())
                .current_dir(sandbox.path())
                .arg("-version")
                .output()
                .await?;
            ensure!(result.status.success(), "{tool} failed");
            let output = format!(
                "{}{}",
                String::from_utf8_lossy(&result.stdout),
                String::from_utf8_lossy(&result.stderr)
            );
            assert!(output.contains(&version));
        }
        assert_eq!(
            install_in(
                sandbox.path(),
                FakeHttpClient::with_404_response(),
                download,
                |_, _| {}
            )
            .await?,
            home
        );
        Ok(())
    }

    fn cached_archive(target: &str) -> Result<(Arc<dyn HttpClient>, JdkDownload)> {
        let manifest: serde_json::Value = serde_json::from_str(include_str!(
            "../../../../tooling/code_quality/jdtls-runtimes.json"
        ))?;
        let entry = manifest.get(target).context("Missing JDK platform")?;
        let checksum = entry["sha256"]
            .as_str()
            .context("Missing checksum")?
            .to_owned();
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/code-quality-cache")
            .join(&checksum);
        let download = JdkDownload {
            major: 25,
            version: "25.0.5.1".to_owned(),
            size: fs::metadata(&path)?.len(),
            url: Url::parse(entry["url"].as_str().context("Missing JDK URL")?)?,
            checksum,
        };
        let client = FakeHttpClient::create(move |_| {
            let path = path.clone();
            async move {
                Ok(Response::new(AsyncBody::from_reader(
                    smol::fs::File::open(path).await?,
                )))
            }
        });
        Ok((client, download))
    }

    #[test]
    #[ignore = "Requires the tooling code quality JDK archive cache"]
    fn install_cached_temurin_jdk() -> Result<()> {
        let platform = match env::consts::OS {
            "macos" => "apple-darwin",
            "linux" => "unknown-linux-gnu",
            "windows" => "pc-windows-msvc",
            other => bail!("Unsupported platform: {other}"),
        };
        let (client, download) = cached_archive(&format!("{}-{platform}", env::consts::ARCH))?;
        smol::block_on(verify_real_jdk(client, download))
    }

    #[test]
    #[ignore = "Requires cached Linux and Windows x86_64 Temurin archives"]
    fn unpack_cached_temurin_linux_and_windows() -> Result<()> {
        smol::block_on(async {
            for target in ["x86_64-unknown-linux-gnu", "x86_64-pc-windows-msvc"] {
                let (client, download) = cached_archive(target)?;
                let sandbox = tempfile::tempdir()?;
                let archive = sandbox.path().join("archive");
                let root = sandbox.path().join("extracted");
                fs::create_dir(&root)?;
                download.fetch(client.as_ref(), &archive, |_, _| {}).await?;
                if target.contains("windows") {
                    unpack_zip(&archive, &root).await?;
                    assert!(root.join("jdk-25.0.5.1+2/bin/javac.exe").is_file());
                } else {
                    unpack_tar(&archive, &root).await?;
                    let license = root.join("jdk-25.0.5.1+2/legal/jdk.jlink/LICENSE");
                    assert!(license.symlink_metadata()?.is_file());
                    assert_eq!(
                        fs::read(license)?,
                        fs::read(root.join("jdk-25.0.5.1+2/legal/java.base/LICENSE"))?
                    );
                }
            }
            Ok(())
        })
    }

    #[test]
    #[ignore = "Explicitly downloads a Temurin JDK into a temporary directory"]
    fn install_live_temurin_jdk() -> Result<()> {
        smol::block_on(async {
            let client: Arc<dyn HttpClient> = Arc::new(reqwest_client::ReqwestClient::user_agent(
                "Luma JDK installer test",
            )?);
            let download = latest(client.clone(), 21).await?;
            verify_real_jdk(client, download).await
        })
    }
}
