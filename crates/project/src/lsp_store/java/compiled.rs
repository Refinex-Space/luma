use crate::{
    Project, WorktreeId,
    java_project::{
        JavaPathKind, JavaProjectSnapshot, JavaSemanticState, JavaSemanticVersion, binary,
        generated::Access,
    },
};
use anyhow::{Context as _, Result, ensure};
use gpui::App;
use lsp::{LanguageServerId, Uri};
use percent_encoding::percent_decode_str;
use std::{
    collections::BTreeMap,
    ops::Range,
    path::{Path, PathBuf},
};

#[derive(PartialEq, Eq)]
pub(super) struct Library {
    version: JavaSemanticVersion,
    archive: PathBuf,
    internal: String,
    release: Option<u32>,
}

pub(super) struct Compiled {
    library: Library,
    name: Range<usize>,
    members: BTreeMap<String, Vec<Range<usize>>>,
}

const MISSING: &str = "The compiled class is not on the current module classpath";

fn class_entry(uri: &Uri, archive: &Path) -> Result<String> {
    super::class_title(uri)?;
    let segments = uri
        .path_segments()
        .context(MISSING)?
        .map(|part| percent_decode_str(part).decode_utf8())
        .collect::<Result<Vec<_>, _>>()?;
    let [name, package, class] = segments.as_slice() else {
        anyhow::bail!(MISSING);
    };
    ensure!(
        archive
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("jar"))
            && archive.file_name().and_then(|name| name.to_str()) == Some(name.as_ref()),
        MISSING
    );
    let class = class
        .strip_suffix(".java")
        .or_else(|| class.strip_suffix(".class"))
        .context(MISSING)?;
    ensure!(
        !class.contains('.') && crate::java_annotation_processing::class_name(class),
        MISSING
    );
    if package.is_empty() {
        return Ok(class.to_owned());
    }
    ensure!(
        crate::java_annotation_processing::class_name(package),
        MISSING
    );
    Ok(format!("{}/{}", package.replace('.', "/"), class))
}

fn release(model: &JavaProjectSnapshot, archive: &Path) -> Result<Option<u32>> {
    let mut targets = model
        .owners(archive)
        .iter()
        .filter(|owner| owner.kind == JavaPathKind::Library)
        .filter_map(|owner| model.module(&owner.module))
        .filter(|module| module.libraries.iter().any(|lib| lib.binary == archive))
        .map(|module| {
            let target = module
                .compiler
                .target
                .as_deref()
                .or(module.compiler.compliance.as_deref())?;
            target
                .strip_prefix("1.")
                .unwrap_or(target)
                .parse::<u32>()
                .ok()
        });
    let first = targets.next().context(MISSING)?;
    // A single JDT URI can occur in multiple modules with different targets.
    // Defer to the JAR reader, which rejects only ambiguous versioned entries.
    Ok(first.filter(|first| targets.all(|version| version == Some(*first))))
}

impl Library {
    pub(super) fn bind(
        project: &Project,
        tree: WorktreeId,
        server: LanguageServerId,
        uri: &Uri,
        archive: &Path,
        cx: &App,
    ) -> Result<Self> {
        let JavaSemanticState::Ready(version) = project.java_semantic_state(tree, Some(server))
        else {
            anyhow::bail!(MISSING);
        };
        let model = project
            .java_projects_for_worktree(tree)
            .find(|(id, _)| *id == server)
            .and_then(|(_, state)| state.snapshot())
            .context(MISSING)?;
        ensure!(archive.is_absolute(), MISSING);
        let internal = class_entry(uri, archive)?;
        let release = release(model, archive)?;
        let library = Self {
            version,
            archive: archive.to_owned(),
            internal,
            release,
        };
        library.check(project, cx)?;
        Ok(library)
    }

    pub(super) fn check(&self, project: &Project, cx: &App) -> Result<()> {
        let tree = self.version.tree;
        ensure!(
            project.java_semantic_state(tree, Some(self.version.server))
                == JavaSemanticState::Ready(self.version),
            MISSING
        );
        for worktree in project.visible_worktrees(cx) {
            let worktree = worktree.read(cx);
            if let Ok(relative) = self.archive.strip_prefix(worktree.abs_path().as_ref()) {
                ensure!(
                    worktree.id() == tree
                        && Access::new(project, tree, cx)
                            .is_some_and(|access| access.allows(&self.archive)),
                    MISSING
                );
                let relative = util::rel_path::RelPath::new(relative, worktree.path_style())?;
                let entry = worktree.entry_for_path(&relative).context(MISSING)?;
                ensure!(
                    entry.is_file()
                        && !entry.is_hidden
                        && !entry.is_external
                        && !entry.is_private
                        && !entry.is_ignored
                        && !entry.is_fifo
                        && entry.canonical_path.is_none(),
                    MISSING
                );
            }
        }
        Ok(())
    }

    pub(super) async fn read(self) -> Result<(String, Compiled)> {
        let bytes =
            crate::maven::archive::read_class(&self.archive, &self.internal, self.release).await?;
        let binary::Declaration {
            text,
            name,
            members,
        } = binary::declaration(&bytes, &self.internal)?;
        Ok((
            text,
            Compiled {
                library: self,
                name,
                members,
            },
        ))
    }
}

impl Compiled {
    pub(super) fn check(&self, project: &Project, cx: &App) -> Result<()> {
        self.library.check(project, cx)
    }

    pub(super) fn title(&self) -> String {
        let class = self.library.internal.rsplit('/').next().unwrap_or_default();
        let archive = self
            .library
            .archive
            .file_name()
            .unwrap_or_default()
            .to_string_lossy();
        format!(
            "{class}.class · {} · {archive}",
            i18n::t("Compiled declaration")
        )
    }

    pub(super) fn selection(&self, word: Option<&str>) -> Range<usize> {
        if let Some(word) = word
            && self.library.internal.rsplit(['/', '$']).next() != Some(word)
            && let Some([target]) = self.members.get(word).map(Vec::as_slice)
        {
            return target.clone();
        }
        self.name.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn java_class_entry_uses_only_the_issuing_archive_and_valid_type_components() {
        let archive = Path::new("lib/spring-context.jar");
        let uri = |name: &str| name.parse::<Uri>().expect("test URI");
        let target = uri(
            "jdt://contents/spring-context.jar/org.springframework.stereotype/Service.java?=app",
        );
        assert_eq!(
            class_entry(&target, archive).expect("class"),
            "org/springframework/stereotype/Service"
        );
        assert!(class_entry(&target, Path::new("lib/other.jar")).is_err());
        let inner = uri("jdt://contents/spring-context.jar/one.two/Outer%24Inner.class?=app");
        assert_eq!(
            class_entry(&inner, archive).expect("nested"),
            "one/two/Outer$Inner"
        );
        for invalid in [
            "jdt://contents/spring-context.jar/invalid..path/Service.java?=app",
            "jdt://contents/spring-context.jar/one.two/Outer%2fInner.class?=app",
            "jdt://contents/spring-context.jar/one/two/Outer.class?=app",
            "jdt://contents/spring-context.jar/one.two/Outer.Inner.class?=app",
        ] {
            assert!(class_entry(&uri(invalid), archive).is_err());
        }
    }
}
