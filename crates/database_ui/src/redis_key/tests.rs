use super::*;
use crate::{Connection, Saved, add_to_workspace, tests::Audit};
use credentials_provider::test_support::FakeCredentialsProvider;
use database_core::{Engine, Grant, Operation, Page, Request};
use gpui::{TestAppContext, VisualTestContext};
use settings::SettingsStore;
use std::env;
use uuid::Uuid;
use zeroize::Zeroizing;

async fn settle(dialog: &Entity<KeyDialog>, cx: &mut VisualTestContext) {
    while let Some(task) = dialog.update(cx, |dialog, _| dialog.task.take()) {
        task.await;
        cx.run_until_parked();
    }
    dialog.read_with(cx, |dialog, _| {
        assert!(dialog.error.is_none(), "{:?}", dialog.error)
    });
}

#[gpui::test]
#[ignore = "requires script/test-database.mjs --ui"]
async fn redis_key_expire_edit_persist_and_confirm_delete(cx: &mut TestAppContext) {
    let directory = tempfile::tempdir().expect("audit directory");
    let audit = directory.path().join("audit.log");
    let secret =
        Zeroizing::new(env::var("LUMA_DATABASE_TEST_PASSWORD").expect("temporary credential"));
    let source = Source {
        id: Uuid::new_v4(),
        engine: Engine::Redis,
        name: "Cache".into(),
        route: Default::default(),
        host: "127.0.0.1".into(),
        port: env::var("LUMA_DATABASE_TEST_REDIS_PORT")
            .expect("temporary Redis port")
            .parse()
            .expect("port number"),
        user: String::new(),
        database: "14".into(),
        production: false,
        read_only: false,
        tls: false.into(),
        ca_cert: String::new(),
    };
    let key = format!("ui:{}", source.id.simple());
    let credentials = Arc::new(FakeCredentialsProvider::default());
    credentials
        .state
        .lock()
        .keys
        .insert(source.credential_key(), secret.as_bytes().to_vec());
    cx.executor().allow_parking();
    cx.update(|cx| {
        let settings = SettingsStore::test(cx);
        cx.set_global(settings);
        cx.set_global(db::AppDatabase::test_new());
        cx.set_global(Audit(audit.clone()));
        cx.set_global(zed_credentials_provider::ZedCredentialsProvider(
            credentials,
        ));
        theme_settings::init(theme::LoadThemes::JustBase, cx);
        editor::init(cx);
        gpui_tokio::init(cx);
    });
    let session = Session::new(source.clone(), Grant::None);
    let prepare = Request::prepare(
        session.clone(),
        Actor::User,
        Operation::Query(format!("HSET {key} city Chengdu")),
        audit.clone(),
    );
    cx.update(|cx| {
        Tokio::spawn_result(
            cx,
            async move { prepare.await?.execute(secret, true).await },
        )
    })
    .await
    .expect("seed hash");

    let project = project::Project::test(fs::FakeFs::new(cx.executor()), [], cx).await;
    let (multi, cx) =
        cx.add_window_view(|window, cx| workspace::MultiWorkspace::test_new(project, window, cx));
    let workspace = multi.read_with(cx, |multi, _| multi.workspace().clone());
    workspace.update_in(cx, add_to_workspace);
    cx.run_until_parked();
    let panel = workspace
        .read_with(cx, |workspace, cx| workspace.panel::<DatabasePanel>(cx))
        .expect("Database panel");
    panel.update(cx, |panel, _| {
        panel.selected = Some(source.id);
        panel.sources.push(Saved {
            source: source.clone(),
            credential: true,
            group: String::new(),
        });
        panel.connections.insert(
            source.id,
            Connection {
                session,
                columns: Default::default(),
                revision: Uuid::new_v4(),
                page: Page::default(),
                filter: String::new(),
            },
        );
    });
    cx.update(|window, cx| open(panel.clone(), source.clone(), key.clone(), window, cx));
    cx.run_until_parked();
    let modal = |cx: &VisualTestContext| {
        workspace.read_with(cx, |workspace, cx| workspace.active_modal::<KeyDialog>(cx))
    };
    let dialog = modal(cx).expect("Redis key dialog");
    settle(&dialog, cx).await;
    #[cfg(debug_assertions)]
    assert_eq!(
        cx.debug_bounds("redis-column-1")
            .expect("value column")
            .origin
            .x,
        cx.debug_bounds("redis-cell-0-1")
            .expect("first value")
            .origin
            .x
    );
    for (action, text, operation) in [
        (Action::Expire, "900", "EXPIRE"),
        (Action::Update(0), "Shanghai", "HSET"),
        (Action::Persist, "", "PERSIST"),
        (Action::Delete, key.as_str(), "DEL"),
    ] {
        dialog.update_in(cx, |dialog, window, cx| {
            dialog.edit(action, window, cx);
            if action == Action::Delete {
                dialog.submit(window, cx);
                assert!(dialog.task.is_none());
            }
            if let Some(input) = dialog.draft.as_ref().and_then(|draft| draft.value.as_ref()) {
                input.editor.update(cx, |editor, cx| {
                    editor.set_text(text.to_string(), window, cx)
                });
            }
        });
        for button in [t("Cancel"), t("Apply once")] {
            dialog.update_in(cx, |dialog, window, cx| dialog.submit(window, cx));
            let (_, message) = cx.pending_prompt().expect("Redis confirmation");
            assert!(
                message.contains(&format!("{operation} \"{key}\""))
                    && message.contains(&source.name)
            );
            cx.simulate_prompt_answer(button);
            settle(&dialog, cx).await;
            if button == t("Cancel") {
                assert!(modal(cx).is_some());
            }
        }
        if action == Action::Delete {
            assert!(modal(cx).is_none());
        } else {
            dialog.read_with(cx, |dialog, _| {
                let inspected = dialog.inspection.as_ref().expect("reloaded");
                assert_eq!(inspected.ttl().is_some(), action != Action::Persist);
                if action == Action::Update(0) {
                    assert!(
                        inspected
                            .page()
                            .rows
                            .iter()
                            .flatten()
                            .flatten()
                            .any(|value| value == "Shanghai")
                    );
                }
            });
        }
    }
    let log = std::fs::read_to_string(audit).expect("audit log");
    assert_eq!(log.matches("redis-key-declined").count(), 4);
    assert!(!log.contains(&key) && !log.contains("Shanghai"));
}
