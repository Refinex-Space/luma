use super::*;
use language::{Language, structural::Pattern};
use project::trusted_worktrees::TrustedWorktrees;

pub(super) fn available(project: &Project, cx: &App) -> bool {
    project.is_local()
        && !project.is_shared()
        && !TrustedWorktrees::has_restricted_worktrees(&project.worktree_store(), cx)
}

pub(super) fn eligible(
    project: &Project,
    buffer: &Buffer,
    language: &Arc<Language>,
    cx: &App,
) -> bool {
    let Some(file) = buffer.file() else {
        return false;
    };
    if !available(project, cx)
        || !file.is_local()
        || file.is_private()
        || file.disk_state().is_deleted()
        || !buffer
            .language()
            .is_some_and(|current| Arc::ptr_eq(current, language))
    {
        return false;
    }
    let path = project::ProjectPath::from_file(file.as_ref(), cx);
    project::symbol_index::can_inspect_source(project, &path, false, cx)
}

impl FindDialog {
    pub(super) fn pattern_input(
        &self,
        cx: &App,
    ) -> anyhow::Result<Option<(Arc<Language>, String)>> {
        if self.context != SearchContext::Structural {
            return Ok(None);
        }
        let message =
            ui::t("Open a trusted source file with a syntax grammar to search its language.");
        let buffer = self
            .current
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!(message))?
            .read(cx);
        let language = buffer
            .language()
            .filter(|language| language.grammar().is_some())
            .ok_or_else(|| anyhow::anyhow!(message))?
            .clone();
        anyhow::ensure!(
            eligible(self.project.read(cx), buffer, &language, cx),
            message
        );
        Ok(Some((language, self.query.read(cx).text(cx))))
    }

    pub(super) fn structural_current(&self, file: &FoundFile, cx: &App) -> bool {
        if self.context != SearchContext::Structural {
            return true;
        }
        let Some(pattern) = self
            .filter
            .as_ref()
            .and_then(|filter| filter.pattern.as_ref())
        else {
            return false;
        };
        let buffer = file.buffer.read(cx);
        eligible(self.project.read(cx), buffer, pattern.language(), cx)
            && file.snapshot.syntax_update_count() == buffer.snapshot().syntax_update_count()
    }

    pub(super) fn clear_structural_results(&mut self, cx: &mut Context<Self>) {
        if self.context != SearchContext::Structural {
            return;
        }
        self.generation += 1;
        self.search = None;
        self.filter = None;
        self.preview_task = None;
        self.preview.clear(cx);
        self.results = Results::default();
        self.replacement_preview = None;
        self.cancel_confirmation(cx);
        self.phase = Phase::Invalid;
        self.error = Some(ui::t("Project or syntax changed. Refresh the search.").into());
        cx.notify();
    }

    pub(super) fn title(&self) -> &'static str {
        match (self.context == SearchContext::Structural, self.replace) {
            (true, true) => ui::t("Structural Replace"),
            (true, false) => ui::t("Structural Search"),
            (false, true) => ui::t("Replace in Files"),
            (false, false) => ui::t("Find in Files"),
        }
    }
}

pub(super) fn invalid() -> &'static str {
    ui::t("Use a complete code pattern with a fixed name and captures such as $value$.")
}

pub(super) fn replacement_error() -> &'static str {
    ui::t(
        "The replacement has invalid syntax, unknown captures or overlapping matches. No files were changed.",
    )
}

pub(super) fn find(
    pattern: &Pattern,
    snapshot: &BufferSnapshot,
    limit: usize,
) -> anyhow::Result<Vec<Hit>> {
    pattern
        .matches(snapshot, limit)?
        .into_iter()
        .map(|range| {
            anyhow::ensure!(
                range.start < range.end && range.end <= snapshot.len(),
                invalid()
            );
            Ok(Hit {
                file: 0,
                point: snapshot.offset_to_point(range.start),
                range,
                excluded: false,
            })
        })
        .collect()
}
