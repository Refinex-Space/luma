use super::*;
use std::{env, ffi::OsStr, fs};
use util::paths::SanitizedPath;

const LAUNCHER: &str = if cfg!(windows) {
    "gradle.bat"
} else {
    "gradle"
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GradleSource {
    Wrapper,
    IncompleteWrapper,
    Configured,
    Environment,
    Path,
    Missing,
}

#[derive(Debug, PartialEq, Eq)]
pub struct GradleEnvironment {
    pub tree: WorktreeId,
    pub root: PathBuf,
    pub configured: Option<PathBuf>,
    pub source: GradleSource,
    pub executable: Option<PathBuf>,
    pub launcher_jdk: Option<PathBuf>,
}

pub(super) fn launcher_jdk(selection: &Selection, roots: &[PathBuf]) -> Result<Option<PathBuf>> {
    let Some(home) = &selection.launcher else {
        return Ok(None);
    };
    let invalid = i18n::t("Check the Gradle JVM in the JDK manager.");
    let jdk = java_runtime::inspect_jdk(home, roots)
        .ok()
        .context(invalid)?;
    java_runtime::check_compatibility(&jdk, JdkRole::Gradle, None)
        .ok()
        .context(invalid)?;
    Ok(Some(jdk.home))
}

fn external(path: &Path, roots: &[PathBuf]) -> Option<PathBuf> {
    if !absolute(path) || roots.iter().any(|root| path.starts_with(root)) {
        return None;
    }
    let real = path.canonicalize().ok()?;
    let real = SanitizedPath::new(&real).as_path();
    if !absolute(real)
        || roots.iter().any(|root| {
            real.starts_with(root)
                || root
                    .canonicalize()
                    .is_ok_and(|root| real.starts_with(SanitizedPath::new(&root).as_path()))
        })
    {
        return None;
    }
    Some(real.to_owned())
}

pub(super) fn executable(path: &Path) -> bool {
    let Ok(metadata) = path.symlink_metadata() else {
        return false;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        if metadata.permissions().mode() & 0o111 == 0 {
            return false;
        }
    }
    metadata.is_file() && (1..=2 * 1024 * 1024).contains(&metadata.len())
}

fn distribution(home: &Path) -> bool {
    let script = home.join("bin").join(LAUNCHER);
    let library = home.join("lib");
    if !executable(&script) || !runner::canonical(&script) || !runner::canonical(&library) {
        return false;
    }
    let Ok(files) = fs::read_dir(library) else {
        return false;
    };
    files.take(1024).flatten().any(|file| {
        file.file_name().to_str().is_some_and(|name| {
            name.strip_prefix("gradle-core-")
                .or_else(|| name.strip_prefix("gradle-"))
                .and_then(|name| name.strip_suffix(".jar"))
                .is_some_and(|version| version.starts_with(|ch: char| ch.is_ascii_digit()))
        }) && file
            .metadata()
            .is_ok_and(|info| info.is_file() && info.len() != 0)
    })
}

fn verified_home(home: &Path, roots: &[PathBuf]) -> Option<PathBuf> {
    let home = external(home, roots)?;
    if distribution(&home) {
        return Some(home);
    }
    // Homebrew's bin/gradle may be a shim. Use the distribution's own
    // launcher so a later import checks the same installation.
    let libexec = external(&home.join("libexec"), roots)?;
    distribution(&libexec).then_some(libexec)
}

pub(super) fn installation(
    configured: Option<&Path>,
    environment: Option<&OsStr>,
    path: Option<&OsStr>,
    roots: &[PathBuf],
) -> (GradleSource, Option<PathBuf>) {
    let resolve =
        |home: &Path| verified_home(home, roots).map(|home| home.join("bin").join(LAUNCHER));
    if let Some(home) = configured {
        return (GradleSource::Configured, resolve(home));
    }
    if let Some(home) = environment {
        return (GradleSource::Environment, resolve(Path::new(home)));
    }
    if let Some(path) = path {
        for directory in env::split_paths(path).take(512) {
            if let Some(script) = external(&directory.join(LAUNCHER), roots)
                && executable(&script)
                && let Some(home) = script.parent().and_then(Path::parent)
                && let Some(launcher) = resolve(home)
            {
                return (GradleSource::Path, Some(launcher));
            }
        }
    }
    (GradleSource::Missing, None)
}

impl Project {
    fn inspect_gradle<T: Send + 'static>(
        &self,
        anchor: PathBuf,
        cx: &mut Context<Self>,
        inspect: impl FnOnce(&Scope, &Path, &Path, &Selection) -> Result<T> + Send + 'static,
    ) -> Task<Result<T>> {
        let scope = Scope::new(self, &anchor, cx);
        cx.spawn(async move |project, cx| {
            let scope = scope?;
            let (scope, anchor, root) = cx
                .background_spawn(async move {
                    let root = runner::discover(&anchor, &scope)?;
                    anyhow::Ok((scope, anchor, root))
                })
                .await?;
            let (scope, selection) = project.update(cx, |project, cx| {
                let scope = scope.refresh(project, &root, cx)?;
                let selection = Selection::new(&scope.worktree, &root, cx);
                anyhow::Ok((scope, selection))
            })??;
            let (scope, root, selection, result) = cx
                .background_spawn(async move {
                    let result = inspect(&scope, &anchor, &root, &selection)?;
                    ensure!(runner::discover(&anchor, &scope)? == root, "{}", stale());
                    anyhow::Ok((scope, root, selection, result))
                })
                .await?;
            project.update(cx, |project, cx| {
                scope.refresh(project, &root, cx)?;
                ensure!(
                    Selection::new(&scope.worktree, &root, cx) == selection,
                    "{}",
                    stale()
                );
                Ok(result)
            })?
        })
    }

    pub fn gradle_environment(
        &mut self,
        anchor: PathBuf,
        cx: &mut Context<Self>,
    ) -> Task<Result<GradleEnvironment>> {
        self.inspect_gradle(anchor, cx, |scope, _, root, selection| {
            runner::environment(scope, root, selection)
        })
    }

    pub fn validate_gradle_home(
        &self,
        root: PathBuf,
        home: PathBuf,
        cx: &mut Context<Self>,
    ) -> Task<Result<PathBuf>> {
        self.inspect_gradle(root, cx, move |scope, anchor, root, _| {
            ensure!(anchor == root, "{}", stale());
            verified_home(&home, &scope.roots).context(i18n::t("Choose a Gradle installation outside the workspace with an executable launcher and a Gradle core JAR."))
        })
    }

    /// Resolves the build root and executable without invoking project code.
    pub fn prepare_gradle_import(
        &mut self,
        anchor: PathBuf,
        cx: &mut Context<Self>,
    ) -> Task<Result<Arc<GradleImport>>> {
        self.inspect_gradle(anchor, cx, |scope, anchor, root, selection| {
            GradleImport::identify(scope, anchor, root, selection).map(Arc::new)
        })
    }
}
