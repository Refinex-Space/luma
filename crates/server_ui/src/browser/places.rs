use super::*;
use db::kvp::KeyValueStore;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Scope {
    project: String,
    left: String,
    right: String,
}

impl Scope {
    fn key(&self) -> String {
        let mut hash = Sha256::new();
        for value in [&self.project, &self.left, &self.right] {
            hash.update(value.as_bytes());
            hash.update([0]);
        }
        format!("luma.servers.folder-pair.v1.{:x}", hash.finalize())
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Pair {
    scope: Scope,
    left: PathBuf,
    right: PathBuf,
}

impl Pair {
    fn encoded(&self) -> Result<String> {
        ensure!(
            self.left.to_str().is_some() && self.right.to_str().is_some(),
            t("Only UTF-8 folder paths can be saved.")
        );
        serde_json::to_string(self).map_err(|_| anyhow!(t("Could not save the folder pair.")))
    }

    fn decode(scope: &Scope, value: &str) -> Result<Self> {
        let pair: Self =
            serde_json::from_str(value).map_err(|_| anyhow!(t("Invalid saved folder pair.")))?;
        ensure!(
            pair.scope == *scope,
            t("The project or server identity changed.")
        );
        Ok(pair)
    }

    async fn check(&self, left: &Endpoint, right: &Endpoint) -> Result<()> {
        for (endpoint, id, path) in [
            (left, &self.scope.left, &self.left),
            (right, &self.scope.right, &self.right),
        ] {
            ensure!(
                endpoint.active() && endpoint.id() == id,
                t("Reconnect both endpoints before restoring folders.")
            );
            absolute(
                endpoint,
                path.to_str()
                    .ok_or_else(|| anyhow!(t("Invalid saved folder pair.")))?,
            )?;
            endpoint.list_batches(path, |_| false).await?;
        }
        Ok(())
    }
}

impl FileBrowser {
    fn pair_scope(&self, cx: &App) -> Option<Scope> {
        let panel = self.panel.upgrade()?;
        let workspace = panel.read(cx).workspace.upgrade()?;
        let workspace = workspace.read(cx);
        let project = workspace.project().read(cx);
        if project.is_via_collab() {
            return None;
        }
        let mut roots = project
            .visible_worktrees(cx)
            .map(|tree| tree.read(cx).abs_path().to_path_buf())
            .collect::<Vec<_>>();
        roots.sort();
        let mut hash = Sha256::new();
        // Worktrees from the same repository can have distinct build output folders.
        hash.update(format!("{:?}", project.remote_connection_identity(cx)).as_bytes());
        hash.update([0]);
        if roots.is_empty() {
            hash.update(format!("{:?}", workspace.database_id()?).as_bytes());
        }
        for root in roots {
            hash.update(root.as_os_str().as_encoded_bytes());
            hash.update([0]);
        }
        Some(Scope {
            project: format!("{:x}", hash.finalize()),
            left: self.left.endpoint.id().to_owned(),
            right: self.right.endpoint.id().to_owned(),
        })
    }

    fn pair_current(&self, scope: &Scope, generations: (u64, u64), cx: &App) -> bool {
        self.pair_scope(cx).as_ref() == Some(scope)
            && generations == (self.left.generation, self.right.generation)
            && self.left.endpoint.active()
            && self.right.endpoint.active()
            && self.form.is_none()
            && self.search.is_none()
    }

    pub(super) fn folder_pair(
        &mut self,
        restore: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.pair_job.is_some() {
            return;
        }
        let Some(scope) = self.pair_scope(cx) else {
            self.notice = Some((
                t("Open a project to save or restore a folder pair.").into(),
                Color::Warning,
            ));
            cx.notify();
            return;
        };
        if !self.left.endpoint.active() || !self.right.endpoint.active() {
            self.notice = Some((
                t("Reconnect both endpoints before restoring folders.").into(),
                Color::Warning,
            ));
            cx.notify();
            return;
        }
        let generations = (self.left.generation, self.right.generation);
        let store = KeyValueStore::global(cx);
        let key = scope.key();
        let current = Pair {
            scope: scope.clone(),
            left: self.left.folder.clone(),
            right: self.right.folder.clone(),
        };
        let left = self.left.endpoint.clone();
        let right = self.right.endpoint.clone();
        self.notice = None;
        self.pair_job = Some(cx.spawn_in(window, async move |this, cx| {
            let result: Result<Option<Pair>> = async {
                if restore {
                    let data = cx
                        .background_spawn(async move { store.read_kvp(&key) })
                        .await
                        .map_err(|_| anyhow!(t("Could not read the saved folder pair.")))?
                        .ok_or_else(|| {
                            anyhow!(t(
                                "No folder pair is saved for this project and these endpoints."
                            ))
                        })?;
                    let pair = Pair::decode(&scope, &data)?;
                    ensure!(
                        this.read_with(cx, |this, cx| this.pair_current(&scope, generations, cx))?,
                        t("The project or server identity changed.")
                    );
                    Tokio::spawn_result(cx, async move {
                        pair.check(&left, &right).await?;
                        Ok(Some(pair))
                    })
                    .await
                } else {
                    store
                        .write_kvp(key, current.encoded()?)
                        .await
                        .map_err(|_| anyhow!(t("Could not save the folder pair.")))?;
                    Ok(None)
                }
            }
            .await;
            this.update_in(cx, |this, window, cx| {
                this.pair_job = None;
                if !this.pair_current(&scope, generations, cx) {
                    cx.notify();
                    return;
                }
                match result {
                    Err(error) => this.notice = Some((message(&error), Color::Warning)),
                    Ok(None) => {
                        this.notice = Some((
                            t("Folder pair saved on this computer.").into(),
                            Color::Success,
                        ))
                    }
                    Ok(Some(pair)) => {
                        for (side, path) in [(Side::Left, pair.left), (Side::Right, pair.right)] {
                            let pane = this.pane_mut(side);
                            pane.reset_filter(window, cx);
                            pane.listing.deselect();
                            this.navigate(side, path, cx);
                        }
                        window.focus(&this.focus, cx);
                    }
                }
                cx.notify();
            })
            .log_err();
        }));
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folder_pair_is_bound_to_project_host_revision_and_order() -> Result<()> {
        let scope = Scope {
            project: "project-a".into(),
            left: "local".into(),
            right: "revision-a".into(),
        };
        let pair = Pair {
            scope: scope.clone(),
            left: "/local/build".into(),
            right: "/server/site".into(),
        };
        let encoded = pair.encoded()?;
        assert_eq!(Pair::decode(&scope, &encoded)?.right, pair.right);
        assert!(!scope.key().contains("project-a"));
        for changed in [
            Scope {
                project: "project-b".into(),
                ..scope.clone()
            },
            Scope {
                right: "revision-b".into(),
                ..scope.clone()
            },
            Scope {
                left: scope.right.clone(),
                right: scope.left.clone(),
                ..scope.clone()
            },
        ] {
            assert_ne!(scope.key(), changed.key());
            assert!(Pair::decode(&changed, &encoded).is_err());
        }
        Ok(())
    }

    #[tokio::test]
    async fn pair_requires_both_directories_and_does_not_follow_links() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let root = directory.path().canonicalize()?;
        let local = Endpoint::local();
        let mut pair = Pair {
            scope: Scope {
                project: "project".into(),
                left: "local".into(),
                right: "local".into(),
            },
            left: root.clone(),
            right: root.join("missing"),
        };
        assert!(pair.check(&local, &local).await.is_err());
        pair.right = root.join("target");
        std::fs::create_dir(&pair.right)?;
        pair.check(&local, &local).await?;
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&pair.right, root.join("link"))?;
            pair.right = root.join("link");
            assert!(pair.check(&local, &local).await.is_err());
        }
        pair.right = root.join("target/..");
        assert!(pair.check(&local, &local).await.is_err());
        Ok(())
    }
}
