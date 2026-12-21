use super::*;

impl Project {
    /// Only call after confirming execution of this worktree's Gradle configuration.
    pub fn import_gradle_processing(
        &mut self,
        path: PathBuf,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        let scope = match Scope::new(self, &path, cx) {
            Ok(scope)
                if scope
                    .model
                    .module(&scope.module)
                    .is_some_and(|m| m.kind == JavaProjectKind::Gradle) =>
            {
                scope
            }
            Ok(_) => return Task::ready(Err(anyhow::anyhow!("Expected a Gradle module"))),
            Err(error) => return Task::ready(Err(error)),
        };
        let prepare = self.prepare_gradle_import(path.clone(), cx);
        cx.spawn(async move |project, cx| {
            let request = prepare.await?;
            let validate = |project: &Project, cx: &mut App| -> Result<()> {
                let current = Scope::new(project, &path, cx)?;
                ensure!(
                    Arc::ptr_eq(&current.model, &scope.model),
                    "Gradle project changed"
                );
                Ok(())
            };
            let data = project
                .update(cx, |project, cx| {
                    validate(project, cx)?;
                    anyhow::Ok(project.gradle_processor_data(request, cx))
                })??
                .await?;
            project
                .update(cx, |project, cx| {
                    validate(project, cx)?;
                    anyhow::Ok(project.apply_java_gradle_source_sets(
                        scope.tree,
                        scope.model.clone(),
                        data,
                        cx,
                    ))
                })??
                .await
        })
    }
}
