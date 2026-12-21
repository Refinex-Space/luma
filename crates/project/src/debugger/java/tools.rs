use anyhow::{Context as _, Result, anyhow, ensure};
use async_zip::base::read::seek::ZipFileReader;
use futures::io::{AsyncReadExt as _, Cursor};
use http_client::{
    AsyncBody, HttpClient, HttpRequestExt as _, RedirectPolicy, Request, StatusCode,
};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use std::{
    fs,
    io::{self, Read as _, Write as _},
    path::{Component, Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use util::paths::SanitizedPath;

const VERSION: &str = "debug-0.60.1-test-0.47.0";

struct Jar {
    name: &'static str,
    size: u64,
    sha256: &'static str,
}

struct Package<'a> {
    url: &'static str,
    redirect: &'static str,
    size: u64,
    sha256: &'a str,
    jars: &'static [Jar],
}

// JDT loads these files as executable OSGi bundles. A local receipt cannot
// establish their provenance after installation.
const PACKAGES: &[Package<'static>] = &[
    Package {
        url: "https://open-vsx.org/api/vscjava/vscode-java-debug/0.60.1/file/vscjava.vscode-java-debug-0.60.1.vsix",
        redirect: "https://openvsx.eclipsecontent.org/vscjava/vscode-java-debug/0.60.1/vscjava.vscode-java-debug-0.60.1.vsix",
        size: 3_489_667,
        sha256: "358acd8d7fc78bbaeb0149098ebd312aa6b39a60b7fa4ead20f3b2f8d4b826b2",
        jars: &[Jar {
            name: "com.microsoft.java.debug.plugin-0.53.2.jar",
            size: 3_137_508,
            sha256: "de25928fb5524ffd3ed37467b43b3e7c8d87aa6dc7cdc46d0d84367ecd398de5",
        }],
    },
    Package {
        url: "https://open-vsx.org/api/vscjava/vscode-java-test/0.47.0/file/vscjava.vscode-java-test-0.47.0.vsix",
        redirect: "https://openvsx.eclipsecontent.org/vscjava/vscode-java-test/0.47.0/vscjava.vscode-java-test-0.47.0.vsix",
        size: 4_914_426,
        sha256: "0fba1ecd2913f40185a8a91c0e5f342418b67dbe0516d813e0ae6b514c1fff99",
        jars: &[
            Jar {
                name: "com.microsoft.java.test.plugin-0.43.1.jar",
                size: 108_192,
                sha256: "8b871197c44fc09fbd206b4cb48e9226f3b92a431ecf5a17cc5b7a145008b5ad",
            },
            Jar {
                name: "junit-jupiter-api_5.14.4.jar",
                size: 242_470,
                sha256: "aa1ae085fd92dfdbf85d867e60e59adc599bac183b46fc7e0698198bf426ad3f",
            },
            Jar {
                name: "junit-jupiter-api_6.0.1.jar",
                size: 250_699,
                sha256: "a3ca8c7e567436093e4a6703d5d4aac02dbea36106ea32fd1367b56de20d4e02",
            },
            Jar {
                name: "junit-jupiter-engine_5.14.4.jar",
                size: 344_015,
                sha256: "e1e35cf651ae1635638d431ea4412d5c65938be54150444f07ba659586042b11",
            },
            Jar {
                name: "junit-jupiter-engine_6.0.1.jar",
                size: 355_983,
                sha256: "7476a56f4aaab57fc2f459847cd6bfb712b3bd04a9ac0b89ed9573f7adc2c550",
            },
            Jar {
                name: "junit-jupiter-migrationsupport_5.14.4.jar",
                size: 28_150,
                sha256: "814dc0557337208a4bbc2450c49c04cd1d2127f8a642a524aa35d37d279a0496",
            },
            Jar {
                name: "junit-jupiter-params_5.14.4.jar",
                size: 663_088,
                sha256: "28f2a8dab5b9d259b18fa6b0ba5a6f302cbc70dd875f42032ea9e3afea09a870",
            },
            Jar {
                name: "junit-jupiter-params_6.0.1.jar",
                size: 296_555,
                sha256: "9566e249b4d4c7d53a6c8908f577885ce2d4c6313c916bdfbf7ffbc526b8a36f",
            },
            Jar {
                name: "junit-platform-commons_1.14.4.jar",
                size: 164_357,
                sha256: "55c8a0c069ac1bc4e1f8bbb26b5eae95cbd10e4ff1b23248441ab61a607381e1",
            },
            Jar {
                name: "junit-platform-commons_6.0.1.jar",
                size: 171_252,
                sha256: "f8853f45c10f380ddb157cf42abba9b073474f05cc40335b585055f85538dcad",
            },
            Jar {
                name: "junit-platform-engine_1.14.4.jar",
                size: 271_664,
                sha256: "3c7f3f84a6747aef0db6bd5fdd2a6c8fe37132e653c939bd67387377af66d91c",
            },
            Jar {
                name: "junit-platform-engine_6.0.1.jar",
                size: 277_685,
                sha256: "f49577073a7ae184c718d9b43ae0d8edcb8abfc5ac738735ee3339d4652e92bf",
            },
            Jar {
                name: "junit-platform-launcher_1.14.4.jar",
                size: 223_151,
                sha256: "768d62f1b2a523713b702db53609c230af62bbd645fc2c07a7d794df4da32228",
            },
            Jar {
                name: "junit-platform-launcher_6.0.1.jar",
                size: 246_127,
                sha256: "ee758ddb06fab1fd1a890c0bae4aacf8dc004c4f367e138dbffcb113cd09ebac",
            },
            Jar {
                name: "junit-platform-runner_1.14.4.jar",
                size: 16_799,
                sha256: "bd7f09d24666a7c87f10029832652f7b2bf2211d1e6e0e08cfb885de68e2ff8f",
            },
            Jar {
                name: "junit-platform-suite-api_1.14.4.jar",
                size: 26_107,
                sha256: "7297640fea76410a63b7fad20b349cf0f6c23c3e93ea704c4056a2beb6dfd0a4",
            },
            Jar {
                name: "junit-platform-suite-api_6.0.1.jar",
                size: 25_907,
                sha256: "d79605e890a0b63c628cd7157451edc0ff94edaa8f527dfe53efb9b0f03002b6",
            },
            Jar {
                name: "junit-platform-suite-commons_1.14.4.jar",
                size: 18_627,
                sha256: "8790c345a319a9ec5247cd38f36a1f67256d0bcd9c112af8daa235812e1876d8",
            },
            Jar {
                name: "junit-platform-suite-engine_1.14.4.jar",
                size: 33_399,
                sha256: "be9d3d460d5e88b4d53f1e2e62f1b47354e23106e2a4fa4050a724c5d705b4d3",
            },
            Jar {
                name: "junit-platform-suite-engine_6.0.1.jar",
                size: 45_044,
                sha256: "80258fc6dbc08a6145daf2db1c2bac9c0f4ec628afeb802d130cc218578acd6c",
            },
            Jar {
                name: "junit-vintage-engine_5.14.4.jar",
                size: 76_370,
                sha256: "76317ecb621922d4c1430342285e4f7a75f0bf93e2528a8cf5004964fe5f8f8f",
            },
            Jar {
                name: "org.apiguardian.api_1.1.2.jar",
                size: 6_806,
                sha256: "b509448ac506d607319f182537f0b35d71007582ec741832a1f111e5b5b70b38",
            },
            Jar {
                name: "org.eclipse.jdt.junit4.runtime_1.4.0.v20251113-1434.jar",
                size: 30_455,
                sha256: "7d4dc5f688dffd5918a92e70e26394cafd3c0c824926a9d3d167a46f930ee9ed",
            },
            Jar {
                name: "org.eclipse.jdt.junit5.runtime_1.2.0.v20251113-1434.jar",
                size: 30_399,
                sha256: "4ef5247c2db2b5b70ca4377e2eca559647a61f52b084427d6ecc2d6d9aa80c02",
            },
            Jar {
                name: "org.eclipse.jdt.junit6.runtime_1.0.0.v20251112-1701.jar",
                size: 29_727,
                sha256: "ea5c107999b64395fba3d88b50caa0945ca7ac13b5883bb1f79d289075c9523e",
            },
            Jar {
                name: "org.jacoco.core_0.8.15.202606040825.jar",
                size: 234_726,
                sha256: "ade1e0fdb4cd80d8537b57c6edb70a1360c47fdc518c20c65314517479bc4d0d",
            },
            Jar {
                name: "org.objectweb.asm.commons_9.10.1.jar",
                size: 74_840,
                sha256: "6d0abefb7cbf972ea16edb37ec14835372505063a45f976ab7ea889ed9497895",
            },
            Jar {
                name: "org.objectweb.asm.tree_9.10.1.jar",
                size: 51_958,
                sha256: "3dfb0d5b6a106cd40b5b250e39935fbf2f927f4477546a5369a3ac609cf0506b",
            },
            Jar {
                name: "org.objectweb.asm_9.10.1.jar",
                size: 126_151,
                sha256: "ed825d10ab1399c8c0cb669e688cf0c8c82629b4c8399b58352b68e92ca10fcb",
            },
            Jar {
                name: "org.opentest4j_1.3.0.jar",
                size: 14_304,
                sha256: "48e2df636cab6563ced64dcdff8abb2355627cb236ef0bf37598682ddf742f1b",
            },
        ],
    },
];

/// Call only for an explicit installation request, on a background executor.
pub async fn install(client: Arc<dyn HttpClient>, excluded_roots: Vec<PathBuf>) -> Result<usize> {
    install_in(
        &paths::debug_adapters_dir().join("java-jdt"),
        client.as_ref(),
        &excluded_roots,
        PACKAGES,
    )
    .await
}

/// Recheck the files on a background executor before each JDT initialization.
pub fn bundles(excluded_roots: &[PathBuf]) -> Result<Vec<String>> {
    bundles_in(
        &paths::debug_adapters_dir().join("java-jdt"),
        excluded_roots,
        PACKAGES,
    )
}

pub(crate) fn jdt_plugins(launcher: &Path, arguments: &[std::ffi::OsString]) -> Option<PathBuf> {
    if let Some(jar) = arguments.windows(2).find_map(|pair| match pair {
        [flag, jar] if flag == "-jar" => Some(Path::new(jar)),
        _ => None,
    }) {
        if !jar.is_absolute()
            || !jar
                .file_name()?
                .to_str()?
                .starts_with("org.eclipse.equinox.launcher_")
            || !jar.parent()?.ends_with("plugins")
        {
            return None;
        }
        let jar = jar.canonicalize().ok()?;
        return Some(SanitizedPath::new(&jar).as_path().parent()?.to_path_buf());
    }
    if !launcher.is_absolute() {
        return None;
    }
    let launcher = launcher.canonicalize().ok()?;
    let launcher = SanitizedPath::new(&launcher).as_path();
    if !matches!(launcher.file_name()?.to_str()?, "jdtls" | "jdtls.bat")
        || !launcher.parent()?.ends_with("bin")
    {
        return None;
    }
    let root = launcher.parent()?.parent()?;
    [root.join("plugins"), root.join("libexec/plugins")]
        .into_iter()
        .find(|path| path.is_dir())
}

// Reinstalling JDT's own ASM bundles from a second URL triggers an OSGi refresh
// of the running language server. Only omit byte-identical, pinned dependencies.
pub(crate) fn omit_provided_asm(
    bundles: &mut Vec<String>,
    plugins: &Path,
    excluded_roots: &[PathBuf],
) {
    if !matches!(checked_directory(plugins, false), Ok(true))
        || outside_worktrees(plugins, excluded_roots).is_err()
    {
        return;
    }
    for jar in PACKAGES.iter().flat_map(|package| package.jars) {
        if jar.name.starts_with("org.objectweb.asm") && jar.verify_file(plugins).is_ok() {
            bundles.retain(|path| !Path::new(path).ends_with(jar.name));
        }
    }
}

/// The caller must remove workspace overrides before passing adapter options.
pub fn merge(options: &mut Option<Value>, bundles: Vec<String>) {
    if bundles.is_empty() {
        return;
    }
    let options = options.get_or_insert_with(|| json!({}));
    let Some(object) = options.as_object_mut() else {
        *options = json!({"bundles": bundles});
        return;
    };
    let mut merged = Vec::new();
    if let Some(Value::Array(existing)) = object.remove("bundles") {
        merged.extend(existing.into_iter().filter(|item| {
            item.as_str().is_some_and(|path| {
                !PACKAGES
                    .iter()
                    .flat_map(|package| package.jars)
                    .any(|jar| bundle_id(jar.name) == bundle_id(path))
            })
        }));
    }
    merged.extend(bundles.into_iter().map(Value::String));
    object.insert("bundles".into(), Value::Array(merged));
}

fn bundle_id(path: &str) -> &str {
    let name = path.rsplit(['/', '\\']).next().unwrap_or(path);
    let stem = name.strip_suffix(".jar").unwrap_or(name);
    // The Microsoft plugins use a dash, their Eclipse dependencies an underscore.
    stem.split_once('_').map_or_else(
        || {
            stem.split_once('-')
                .filter(|(id, _)| id.starts_with("com.microsoft.java."))
                .map_or(stem, |(id, _)| id)
        },
        |(id, _)| id,
    )
}

async fn install_in(
    root: &Path,
    client: &dyn HttpClient,
    excluded_roots: &[PathBuf],
    packages: &[Package<'_>],
) -> Result<usize> {
    outside_worktrees(root, excluded_roots)?;
    let existing = bundles_in(root, excluded_roots, packages)?;
    if !existing.is_empty() {
        return Ok(existing.len());
    }

    // Both archives together expand to less than 8 MiB of selected files. Avoid
    // holding any installation paths across the network waits.
    let mut jars = Vec::new();
    for package in packages {
        let bytes = package.download(client).await?;
        package.extract(bytes, &mut jars).await?;
    }
    outside_worktrees(root, excluded_roots)?;
    checked_directory(root, true)?;
    let mut staging = tempfile::Builder::new();
    staging.prefix(".java-jdt-");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        staging.permissions(fs::Permissions::from_mode(0o700));
    }
    let mut staging = staging.tempdir_in(root)?;
    for (name, bytes) in jars {
        fs::File::create_new(staging.path().join(name))?.write_all(&bytes)?;
    }
    verify(staging.path(), packages)?;
    outside_worktrees(root, excluded_roots)?;
    let destination = root.join(VERSION);
    match publish(staging.path(), &destination) {
        Ok(()) => staging.disable_cleanup(true),
        // Another window may have installed the same release in the meantime.
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error).context("Cannot publish the Java debugging tools"),
    }
    let installed = bundles_in(root, excluded_roots, packages)?;
    ensure!(
        !installed.is_empty(),
        "Missing Java debugging tools after installation"
    );
    Ok(installed.len())
}

impl Package<'_> {
    async fn download(&self, client: &dyn HttpClient) -> Result<Vec<u8>> {
        let request = |url: &'static str| {
            Request::get(url)
                .follow_redirects(RedirectPolicy::NoFollow)
                .timeout(Duration::from_secs(90))
                .body(AsyncBody::empty())
        };
        let mut response = client
            .send(request(self.url)?)
            .await
            .map_err(|_| anyhow!("Cannot reach the Open VSX registry"))?;
        if response.status().is_redirection() {
            ensure!(
                response
                    .headers()
                    .get("location")
                    .is_some_and(|value| value == self.redirect),
                "Unexpected Open VSX download location"
            );
            response = client
                .send(request(self.redirect)?)
                .await
                .map_err(|_| anyhow!("Cannot reach the Open VSX download service"))?;
        }
        ensure!(
            response.status() == StatusCode::OK,
            "Open VSX returned HTTP {}",
            response.status()
        );
        if let Some(length) = response.headers().get("content-length") {
            ensure!(
                length.to_str()?.parse::<u64>()? == self.size,
                "Unexpected VSIX archive size"
            );
        }
        let mut bytes = Vec::new();
        response
            .into_body()
            .take(self.size + 1)
            .read_to_end(&mut bytes)
            .await
            .map_err(|_| anyhow!("Open VSX download interrupted"))?;
        ensure!(
            bytes.len() as u64 == self.size
                && format!("{:x}", Sha256::digest(&bytes)) == self.sha256,
            "VSIX archive length or SHA-256 mismatch"
        );
        Ok(bytes)
    }

    async fn extract(&self, bytes: Vec<u8>, jars: &mut Vec<(&'static str, Vec<u8>)>) -> Result<()> {
        // Only the pinned archive reaches the ZIP parser. Paths on disk come
        // exclusively from the compiled manifest, never from a ZIP entry.
        let mut archive = ZipFileReader::new(Cursor::new(bytes)).await?;
        for jar in self.jars {
            let expected = format!("extension/server/{}", jar.name);
            let mut matching = archive
                .file()
                .entries()
                .iter()
                .enumerate()
                .filter(|(_, entry)| entry.filename().as_bytes() == expected.as_bytes());
            let (index, entry) = matching.next().context("Missing Java server bundle")?;
            let attributes = entry.external_file_attribute();
            ensure!(
                matching.next().is_none()
                    && entry.uncompressed_size() == jar.size
                    && matches!((attributes >> 16) & 0o170000, 0 | 0o100000)
                    && attributes & 0x410 == 0,
                "Invalid Java server bundle entry"
            );
            let mut payload = Vec::new();
            archive
                .reader_without_entry(index)
                .await?
                .take(jar.size + 1)
                .read_to_end(&mut payload)
                .await?;
            jar.verify(&payload)?;
            jars.push((jar.name, payload));
        }
        Ok(())
    }
}

impl Jar {
    fn verify_file(&self, directory: &Path) -> Result<()> {
        let file = open_jar(&directory.join(self.name))?;
        ensure!(
            file.metadata()?.len() == self.size,
            "Unexpected Java server bundle size"
        );
        let mut bytes = Vec::new();
        file.take(self.size + 1).read_to_end(&mut bytes)?;
        self.verify(&bytes)
    }

    fn verify(&self, bytes: &[u8]) -> Result<()> {
        ensure!(
            bytes.len() as u64 == self.size
                && format!("{:x}", Sha256::digest(bytes)) == self.sha256,
            "Java server bundle length or SHA-256 mismatch for {}",
            self.name
        );
        Ok(())
    }
}

fn bundles_in(
    root: &Path,
    excluded_roots: &[PathBuf],
    packages: &[Package<'_>],
) -> Result<Vec<String>> {
    let directory = root.join(VERSION);
    if !checked_directory(&directory, false)? {
        return Ok(Vec::new());
    }
    outside_worktrees(root, excluded_roots)?;
    let bundles = verify(&directory, packages)?;
    outside_worktrees(root, excluded_roots)?;
    Ok(bundles)
}

fn outside_worktrees(root: &Path, excluded_roots: &[PathBuf]) -> Result<()> {
    for tree in excluded_roots {
        let resolved = tree
            .canonicalize()
            .context("Cannot verify the Java project root")?;
        for path in [tree, &resolved] {
            let path = SanitizedPath::new(path).as_path();
            ensure!(
                !root.starts_with(path) && !path.starts_with(root),
                "The Java debugging tools must be stored outside project directories"
            );
        }
    }
    Ok(())
}

fn checked_directory(path: &Path, create: bool) -> Result<bool> {
    ensure!(
        path.is_absolute()
            && !path.components().any(|part| part == Component::ParentDir)
            && path.to_str().is_some_and(|value| {
                !value.starts_with("//")
                    && !value.starts_with("\\\\")
                    && !value.chars().any(char::is_control)
            }),
        "Invalid Java tools directory"
    );
    for directory in path.ancestors().collect::<Vec<_>>().into_iter().rev() {
        let metadata = match directory.symlink_metadata() {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                if !create {
                    return Ok(false);
                }
                if let Err(error) = fs::create_dir(directory)
                    && error.kind() != io::ErrorKind::AlreadyExists
                {
                    return Err(error.into());
                }
                directory.symlink_metadata()?
            }
            Err(error) => return Err(error.into()),
        };
        ensure!(metadata.is_dir(), "Invalid or linked Java tools directory");
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt as _;
            ensure!(
                metadata.file_attributes() & 0x400 == 0,
                "Linked Java tools directory"
            );
        }
    }
    ensure!(
        SanitizedPath::new(&path.canonicalize()?).as_path() == path,
        "Unexpected Java tools directory link"
    );
    Ok(true)
}

fn verify(directory: &Path, packages: &[Package<'_>]) -> Result<Vec<String>> {
    let jars = packages.iter().flat_map(|package| package.jars);
    let mut count = 0;
    for entry in fs::read_dir(directory)? {
        let name = entry?.file_name();
        ensure!(
            jars.clone().any(|jar| name == jar.name),
            "Unexpected file in the Java tools directory"
        );
        count += 1;
    }
    ensure!(
        count == jars.clone().count(),
        "Incomplete Java tools installation"
    );
    let mut paths = Vec::with_capacity(count);
    for jar in jars {
        jar.verify_file(directory)?;
        let path = directory.join(jar.name);
        paths.push(path.to_str().context("Invalid Java tools path")?.to_owned());
    }
    ensure!(
        checked_directory(directory, false)?,
        "Java tools directory disappeared during verification"
    );
    Ok(paths)
}

fn open_jar(path: &Path) -> Result<fs::File> {
    ensure!(
        path.symlink_metadata()?.is_file(),
        "Invalid Java server bundle"
    );
    let mut options = fs::File::options();
    #[cfg(unix)]
    {
        use rustix::fs::OFlags;
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK).bits() as i32);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = options.read(true).open(path)?;
    let metadata = file.metadata()?;
    ensure!(metadata.is_file(), "Expected a regular Java server bundle");
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        ensure!(metadata.nlink() == 1, "Linked Java server bundle");
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle as _;
        use windows_sys::Win32::Storage::FileSystem::{
            BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_REPARSE_POINT, GetFileInformationByHandle,
        };
        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        // SAFETY: file owns this handle and info remains writable during the call.
        if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
            return Err(io::Error::last_os_error().into());
        }
        ensure!(
            info.nNumberOfLinks == 1 && info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT == 0,
            "Linked Java server bundle"
        );
    }
    Ok(file)
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn publish(source: &Path, destination: &Path) -> io::Result<()> {
    use rustix::fs::{CWD, RenameFlags, renameat_with};
    Ok(renameat_with(
        CWD,
        source,
        CWD,
        destination,
        RenameFlags::NOREPLACE,
    )?)
}

#[cfg(windows)]
fn publish(source: &Path, destination: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt as _;
    use windows_sys::Win32::Storage::FileSystem::MoveFileExW;
    let source: Vec<_> = source.as_os_str().encode_wide().chain([0]).collect();
    let destination: Vec<_> = destination.as_os_str().encode_wide().chain([0]).collect();
    // SAFETY: both paths are NUL-terminated and live throughout the call.
    if unsafe { MoveFileExW(source.as_ptr(), destination.as_ptr(), 0) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
fn publish(_source: &Path, _destination: &Path) -> io::Result<()> {
    Err(io::ErrorKind::Unsupported.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_zip::{Compression, ZipEntryBuilder, base::write::ZipFileWriter};
    use http_client::{FakeHttpClient, RequestTimeout, Response};

    const FIXTURE: Package<'static> = Package {
        url: "https://open-vsx.org/api/example.vsix",
        redirect: "https://openvsx.eclipsecontent.org/example.vsix",
        size: 3,
        sha256: "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
        jars: &[Jar {
            name: "example.jar",
            size: 3,
            sha256: "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
        }],
    };

    fn test_root(sandbox: &tempfile::TempDir) -> Result<PathBuf> {
        Ok(SanitizedPath::new(&sandbox.path().canonicalize()?).join("java-jdt"))
    }

    #[test]
    fn jdt_plugin_directories_must_belong_to_the_launcher() -> Result<()> {
        let sandbox = tempfile::tempdir()?;
        let root = test_root(&sandbox)?;
        let plugins = root.join("libexec/plugins");
        fs::create_dir_all(&plugins)?;
        let launcher = root.join("bin/jdtls");
        fs::create_dir_all(launcher.parent().context("bin")?)?;
        fs::write(&launcher, [])?;
        assert_eq!(jdt_plugins(&launcher, &[]).as_ref(), Some(&plugins));
        assert!(jdt_plugins(&root.join("bin/java"), &[]).is_none());
        let equinox = plugins.join("org.eclipse.equinox.launcher_1.jar");
        fs::write(&equinox, [])?;
        let args = ["-jar".into(), equinox.into_os_string()];
        assert_eq!(jdt_plugins(Path::new("java"), &args), Some(plugins));
        Ok(())
    }

    fn client(bytes: Vec<u8>) -> Arc<dyn HttpClient> {
        FakeHttpClient::create(move |request| {
            let bytes = bytes.clone();
            async move {
                assert_eq!(
                    request.extensions().get::<RedirectPolicy>(),
                    Some(&RedirectPolicy::NoFollow)
                );
                assert!(request.extensions().get::<RequestTimeout>().is_some());
                assert!(request.headers().is_empty());
                if request.uri() == FIXTURE.url {
                    return Ok(Response::builder()
                        .status(302)
                        .header("location", FIXTURE.redirect)
                        .body(AsyncBody::empty())?);
                }
                assert_eq!(request.uri(), FIXTURE.redirect);
                Ok(Response::new(bytes.into()))
            }
        })
    }

    async fn archive(entries: &[(&str, u32, &[u8])]) -> Result<Vec<u8>> {
        let mut writer = ZipFileWriter::new(Vec::new());
        for &(name, mode, contents) in entries {
            let entry = ZipEntryBuilder::new(name.into(), Compression::Deflate)
                .external_file_attribute(mode << 16);
            writer.write_entry_whole(entry, contents).await?;
        }
        Ok(writer.close().await?)
    }

    #[test]
    fn replaces_old_service_bundles_and_keeps_unrelated_adapter_options() {
        let mut options = Some(json!({
            "settings": {"java":{}},
            "bundles": [
                "/extension/com.microsoft.java.debug.plugin-0.50.jar",
                r"C:\extension\com.microsoft.java.test.plugin-0.41.jar",
                "/extension/junit-jupiter-api_5.12.jar",
                "/extension/org.eclipse.other.jar"
            ]
        }));
        let verified = vec![
            "/new/com.microsoft.java.debug.plugin-0.53.2.jar".to_owned(),
            "/new/com.microsoft.java.test.plugin-0.43.1.jar".to_owned(),
            "/new/junit-jupiter-api_5.14.4.jar".to_owned(),
            "/new/junit-jupiter-api_6.0.1.jar".to_owned(),
        ];
        merge(&mut options, verified.clone());
        merge(&mut options, verified.clone());
        let mut expected = vec!["/extension/org.eclipse.other.jar".to_owned()];
        expected.extend(verified);
        assert_eq!(
            options,
            Some(json!({"settings":{"java":{}}, "bundles":expected}))
        );
    }

    #[test]
    fn rejects_unexpected_redirects_lengths_and_hashes() -> Result<()> {
        smol::block_on(async {
            let redirect = FakeHttpClient::create(|_| async {
                Ok(Response::builder()
                    .status(302)
                    .header("location", "https://openvsx.eclipsecontent.org/other.vsix")
                    .body(AsyncBody::empty())?)
            });
            assert!(FIXTURE.download(redirect.as_ref()).await.is_err());
            let oversized = FakeHttpClient::create(|_| async {
                Ok(Response::builder()
                    .header("content-length", "4")
                    .body("abc".into())?)
            });
            assert!(FIXTURE.download(oversized.as_ref()).await.is_err());
            for contents in ["ab", "abcd", "xyz"] {
                assert!(
                    FIXTURE
                        .download(client(contents.as_bytes().to_vec()).as_ref())
                        .await
                        .is_err()
                );
            }
            Ok(())
        })
    }

    #[test]
    fn rejects_missing_duplicate_linked_and_corrupt_entries() -> Result<()> {
        smol::block_on(async {
            let name = "extension/server/example.jar";
            for bytes in [
                archive(&[("extension/server/../example.jar", 0o100644, b"abc")]).await?,
                archive(&[(name, 0o120777, b"abc")]).await?,
                archive(&[(name, 0o100644, b"abc"), (name, 0o100644, b"abc")]).await?,
                archive(&[(name, 0o100644, b"abd")]).await?,
                archive(&[(name, 0o100644, b"abcd")]).await?,
            ] {
                assert!(FIXTURE.extract(bytes, &mut Vec::new()).await.is_err());
            }
            Ok(())
        })
    }

    #[test]
    fn installs_as_one_release_rechecks_contents_and_refuses_to_overwrite() -> Result<()> {
        smol::block_on(async {
            let sandbox = tempfile::tempdir()?;
            let root = test_root(&sandbox)?;
            let directory = root.join(VERSION);
            assert!(bundles_in(&root, &[], PACKAGES)?.is_empty());
            assert!(!root.exists());
            let bytes = archive(&[
                ("extension/server/example.jar", 0o100644, b"abc"),
                ("extension/server/jacocoagent.jar", 0o100644, b"abc"),
                ("extension/other/example.jar", 0o100644, b"abc"),
                ("extension/server/../../escape.jar", 0o100644, b"abc"),
            ])
            .await?;
            let checksum = format!("{:x}", Sha256::digest(&bytes));
            let size = bytes.len() as u64;
            let package = || Package {
                size,
                sha256: &checksum,
                ..FIXTURE
            };
            let client = client(bytes);
            assert!(
                install_in(&root, client.as_ref(), &[], &[package(), FIXTURE])
                    .await
                    .is_err()
            );
            assert!(!directory.exists());
            assert_eq!(
                install_in(&root, client.as_ref(), &[], &[package()]).await?,
                1
            );
            let path = directory.join("example.jar");
            assert_eq!(
                bundles_in(&root, &[], &[package()])?,
                vec![path.to_string_lossy().into_owned()]
            );
            assert_eq!(directory.read_dir()?.count(), 1);
            assert_eq!(root.read_dir()?.count(), 1);
            let offline = FakeHttpClient::with_404_response();
            assert_eq!(
                install_in(&root, offline.as_ref(), &[], &[package()]).await?,
                1
            );
            let worktrees = [sandbox.path().to_owned()];
            assert!(bundles_in(&root, &worktrees, &[package()]).is_err());
            assert!(
                install_in(&root, client.as_ref(), &worktrees, &[package()])
                    .await
                    .is_err()
            );
            fs::write(&path, b"xyz")?;
            assert!(bundles_in(&root, &[], &[package()]).is_err());
            assert!(
                install_in(&root, client.as_ref(), &[], &[package()])
                    .await
                    .is_err()
            );
            assert_eq!(fs::read(&path)?, b"xyz");
            fs::remove_file(path)?;
            assert!(bundles_in(&root, &[], &[package()]).is_err());
            fs::write(directory.join("unrelated.jar"), b"abc")?;
            assert!(
                install_in(&root, client.as_ref(), &[], &[package()])
                    .await
                    .is_err()
            );
            assert_eq!(fs::read(directory.join("unrelated.jar"))?, b"abc");
            Ok(())
        })
    }

    #[test]
    fn publication_never_replaces_an_existing_empty_directory() -> Result<()> {
        let sandbox = tempfile::tempdir()?;
        let destination = test_root(&sandbox)?;
        let staging = tempfile::tempdir_in(sandbox.path())?;
        fs::write(staging.path().join("example.jar"), b"abc")?;
        fs::create_dir(&destination)?;
        assert!(publish(staging.path(), &destination).is_err());
        assert_eq!(destination.read_dir()?.count(), 0);
        assert_eq!(fs::read(staging.path().join("example.jar"))?, b"abc");
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn refuses_links_even_when_the_target_has_the_expected_hash() -> Result<()> {
        use std::os::unix::fs::symlink;
        let sandbox = tempfile::tempdir()?;
        let root = test_root(&sandbox)?;
        let directory = root.join(VERSION);
        fs::create_dir_all(&directory)?;
        let jar = directory.join("example.jar");
        let external = sandbox.path().join("external.jar");
        fs::write(&external, b"abc")?;
        symlink(&external, &jar)?;
        assert!(bundles_in(&root, &[], &[FIXTURE]).is_err());
        fs::remove_file(&jar)?;
        fs::hard_link(&external, &jar)?;
        assert!(bundles_in(&root, &[], &[FIXTURE]).is_err());
        fs::remove_file(&jar)?;
        fs::write(&jar, b"abc")?;
        let alias = root.with_file_name("alias");
        symlink(&root, &alias)?;
        assert!(bundles_in(&alias, &[], &[FIXTURE]).is_err());
        assert!(bundles_in(&root, &[alias], &[FIXTURE]).is_err());
        Ok(())
    }

    #[test]
    #[ignore = "Requires both cached Open VSX archives from the Java debugging probe"]
    fn install_cached_vsix() -> Result<()> {
        smol::block_on(async {
            let sandbox = tempfile::tempdir()?;
            let root = test_root(&sandbox)?;
            let client = FakeHttpClient::create(|request| async move {
                let filename = match request.uri().to_string().as_str() {
                    "https://open-vsx.org/api/vscjava/vscode-java-debug/0.60.1/file/vscjava.vscode-java-debug-0.60.1.vsix" => {
                        "t09-debug-probe/java-debug.vsix"
                    }
                    "https://open-vsx.org/api/vscjava/vscode-java-test/0.47.0/file/vscjava.vscode-java-test-0.47.0.vsix" => {
                        "t09-reference/test.vsix"
                    }
                    _ => anyhow::bail!("Unexpected VSIX request"),
                };
                let archive = Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("../../target")
                    .join(filename);
                Ok(Response::new(AsyncBody::from_reader(
                    smol::fs::File::open(archive).await?,
                )))
            });
            assert_eq!(install_in(&root, client.as_ref(), &[], PACKAGES).await?, 31);
            let installed = bundles_in(&root, &[], PACKAGES)?;
            assert_eq!(installed.len(), 31);
            let plugins = root.join("plugins");
            fs::create_dir(&plugins)?;
            let name = "org.objectweb.asm_9.10.1.jar";
            let target = plugins.join(name);
            fs::copy(root.join(VERSION).join(name), &target)?;
            let mut bundles = installed.clone();
            omit_provided_asm(&mut bundles, &plugins, &[]);
            assert_eq!(bundles.len(), 30);
            assert!(!bundles.iter().any(|path| path.ends_with(name)));
            let mut bundles = installed.clone();
            omit_provided_asm(&mut bundles, &plugins, std::slice::from_ref(&root));
            assert_eq!(bundles, installed);
            let mut bytes = fs::read(&target)?;
            *bytes.first_mut().context("Missing ASM jar")? ^= 1;
            fs::write(&target, bytes)?;
            omit_provided_asm(&mut bundles, &plugins, &[]);
            assert_eq!(bundles, installed);
            assert!(installed.iter().all(|path| {
                Path::new(path).starts_with(root.join(VERSION))
                    && !path.ends_with("jacocoagent.jar")
                    && !path.ends_with("runner-jar-with-dependencies.jar")
            }));
            assert!(
                installed
                    .iter()
                    .any(|path| path.ends_with("com.microsoft.java.debug.plugin-0.53.2.jar"))
            );
            assert!(
                installed
                    .iter()
                    .any(|path| path.ends_with("com.microsoft.java.test.plugin-0.43.1.jar"))
            );
            Ok(())
        })
    }
}
