use super::*;
use crate::{Connection, Saved, add_to_workspace, tests::Audit};
use credentials_provider::test_support::FakeCredentialsProvider;
use database_core::{Engine, Grant, Page};
use gpui::{TestAppContext, VisualTestContext};
use settings::SettingsStore;
use std::{env, path::PathBuf, sync::Arc};
use uuid::Uuid;
use workspace::Workspace;
use zeroize::Zeroizing;

struct Fixture {
    workspace: Entity<Workspace>,
    panel: Entity<DatabasePanel>,
    source: Source,
}

async fn setup(
    cx: &mut TestAppContext,
    audit: PathBuf,
    live: bool,
) -> (Fixture, &mut VisualTestContext) {
    let credentials = Arc::new(FakeCredentialsProvider::default());
    let source = Source {
        id: Uuid::new_v4(),
        name: "Test root".into(),
        engine: Engine::Mysql,
        route: Default::default(),
        host: "127.0.0.1".into(),
        port: if live {
            env::var("LUMA_DATABASE_TEST_MYSQL_PORT")
                .expect("temporary MySQL port")
                .parse()
                .expect("numeric port")
        } else {
            3306
        },
        user: "luma".into(),
        database: String::new(),
        tls: false.into(),
        ca_cert: String::new(),
        production: false,
        read_only: !live,
    };
    if live {
        let secret =
            Zeroizing::new(env::var("LUMA_DATABASE_TEST_PASSWORD").expect("temporary password"));
        credentials
            .state
            .lock()
            .keys
            .insert(source.credential_key(), secret.as_bytes().to_vec());
    }
    cx.executor().allow_parking();
    cx.update(|cx| {
        let settings = SettingsStore::test(cx);
        cx.set_global(settings);
        cx.set_global(db::AppDatabase::test_new());
        cx.set_global(Audit(audit));
        cx.set_global(zed_credentials_provider::ZedCredentialsProvider(
            credentials,
        ));
        theme_settings::init(theme::LoadThemes::JustBase, cx);
        editor::init(cx);
        gpui_tokio::init(cx);
    });
    let project = project::Project::test(fs::FakeFs::new(cx.executor()), [], cx).await;
    let (multi, cx) =
        cx.add_window_view(|window, cx| workspace::MultiWorkspace::test_new(project, window, cx));
    let workspace = multi.read_with(cx, |multi, _| multi.workspace().clone());
    workspace.update_in(cx, add_to_workspace);
    cx.run_until_parked();
    let panel = workspace
        .read_with(cx, |workspace, cx| workspace.panel::<DatabasePanel>(cx))
        .expect("database panel");
    panel.update(cx, |panel, _| {
        panel.sources.push(Saved {
            source: source.clone(),
            credential: live,
            group: String::new(),
        });
        panel.connections.insert(
            source.id,
            Connection {
                session: Session::new(source.clone(), Grant::None),
                columns: Default::default(),
                revision: Uuid::new_v4(),
                page: Page::default(),
                filter: String::new(),
            },
        );
    });
    (
        Fixture {
            workspace,
            panel,
            source: Source {
                database: "luma".into(),
                ..source
            },
        },
        cx,
    )
}

impl Fixture {
    fn modal(&self, cx: &VisualTestContext) -> Option<Entity<AdminDialog>> {
        self.workspace.read_with(cx, |workspace, cx| {
            workspace.active_modal::<AdminDialog>(cx)
        })
    }

    async fn open(&self, action: Action, cx: &mut VisualTestContext) -> Entity<AdminDialog> {
        cx.update(|window, cx| open(self.panel.clone(), self.source.clone(), action, window, cx));
        cx.run_until_parked();
        let dialog = self.modal(cx).expect("admin dialog");
        drain(&dialog, cx).await;
        dialog
    }
}

async fn drain(dialog: &Entity<AdminDialog>, cx: &mut VisualTestContext) {
    if let Some(task) = dialog.update(cx, |dialog, _| dialog.task.take()) {
        task.await;
    }
    cx.run_until_parked();
}

#[gpui::test]
async fn admin_new_database_uses_the_instance_even_from_a_system_database(cx: &mut TestAppContext) {
    let directory = tempfile::tempdir().expect("audit directory");
    let (mut fixture, cx) = setup(cx, directory.path().join("admin.log"), false).await;
    fixture.source.database = "information_schema".into();
    let dialog = fixture.open(Action::CreateDatabase, cx).await;
    assert!(dialog.read_with(cx, |dialog, _| dialog.session.source().lists_databases()));
    assert!(!cx.has_pending_prompt());
}

#[gpui::test]
async fn admin_protected_source_and_disconnect(cx: &mut TestAppContext) {
    let directory = tempfile::tempdir().expect("audit directory");
    let audit = directory.path().join("denied.log");
    let (fixture, cx) = setup(cx, audit.clone(), false).await;
    let dialog = fixture.open(Action::DropDatabase, cx).await;
    dialog.update_in(cx, |dialog, window, cx| {
        assert!(!dialog.ready() && dialog.error.is_some());
        dialog.submit(window, cx);
        assert!(dialog.task.is_none());
    });
    assert!(!cx.has_pending_prompt());
    assert!(
        std::fs::read_to_string(audit)
            .expect("audit")
            .contains("admin-denied")
    );
    fixture.panel.update(cx, |panel, cx| {
        panel.disconnect(fixture.source.id);
        cx.notify();
    });
    cx.run_until_parked();
    assert!(fixture.modal(cx).is_none());
}

#[gpui::test]
#[ignore = "requires script/test-database.mjs --ui"]
async fn admin_confirm_target_cancel_and_apply(cx: &mut TestAppContext) {
    let directory = tempfile::tempdir().expect("audit directory");
    let audit = directory.path().join("admin.log");
    let (fixture, cx) = setup(cx, audit.clone(), true).await;
    let table = format!("ui_admin_{}", Uuid::new_v4().simple());
    for (action, prefix, input) in [
        (Action::CreateTable, "CREATE TABLE", table.clone()),
        (
            Action::DropTable(table.clone()),
            "DROP TABLE",
            format!("luma.{table}"),
        ),
    ] {
        let dialog = fixture.open(action, cx).await;
        dialog.update_in(cx, |dialog, window, cx| {
            assert!(dialog.ready(), "{:?}", dialog.error);
            dialog.submit(window, cx);
        });
        assert!(!cx.has_pending_prompt());
        cx.simulate_input(&input);
        for button in [t("Cancel"), t("Apply once")] {
            dialog.update_in(cx, |dialog, window, cx| dialog.submit(window, cx));
            let (_, message) = cx.pending_prompt().expect("second confirmation");
            assert!(message.contains(&format!("{prefix} `luma`.`{table}`")));
            assert!(message.contains(&fixture.source.name));
            cx.simulate_prompt_answer(button);
            drain(&dialog, cx).await;
            if button == t("Cancel") {
                assert!(fixture.modal(cx).is_some());
                assert!(dialog.read_with(cx, |dialog, _| dialog.ready()));
            } else {
                assert!(
                    fixture.modal(cx).is_none(),
                    "{:?}",
                    dialog.read_with(cx, |dialog, _| dialog.error.clone())
                );
            }
        }
    }
    let log = std::fs::read_to_string(audit).expect("audit");
    for status in [
        "create-table-declined",
        "create-table-completed",
        "drop-table-declined",
        "drop-table-completed",
    ] {
        assert!(log.contains(status));
    }
}
