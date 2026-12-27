use super::*;

#[gpui::test]
async fn inherited_jump_must_not_be_the_destination(cx: &mut gpui::TestAppContext) {
    let (workspace, panel, registry, _temp, cx) = test_server_panel(cx).await;
    registry.update(cx, |registry, cx| {
        registry
            .catalog
            .edit_group(None, "Internal", "relay@gateway:2222")
            .expect("valid group");
        cx.notify();
    });
    cx.update(|window, cx| in_group(panel, "Internal".into(), window, cx));
    cx.run_until_parked();
    let form = workspace
        .read_with(cx, |workspace, cx| {
            workspace.active_modal::<ConnectionForm>(cx)
        })
        .expect("form");
    form.update_in(cx, |form, window, cx| {
        form.populate(Host::parse("ops@GATEWAY:2222").expect("host"), window, cx);
        assert!(form.collect(cx).is_err());
        form.via
            .update(cx, |editor, cx| editor.set_text("other", window, cx));
        assert!(form.collect(cx).is_ok());
    });
}

#[gpui::test]
async fn changing_the_login_invalidates_a_successful_probe_without_saving(
    cx: &mut gpui::TestAppContext,
) {
    let (workspace, panel, registry, _temp, cx) = test_server_panel(cx).await;
    cx.update(|window, cx| show(panel.clone(), None, false, window, cx));
    cx.run_until_parked();
    let form = workspace
        .read_with(cx, |workspace, cx| {
            workspace.active_modal::<ConnectionForm>(cx)
        })
        .expect("form");
    form.update_in(cx, |form, window, cx| {
        form.user
            .update(cx, |editor, cx| editor.set_text("original", window, cx));
        form.address.update(cx, |editor, cx| {
            editor.set_text("test.invalid:2200", window, cx)
        });
        form.parse(window, cx);
        let host = form.collect(cx).expect("parsed");
        assert_eq!(host.port, 2200);
        assert_eq!(host.user, "original");
    });
    cx.run_until_parked();
    form.update_in(cx, |form, window, cx| {
        form.test_result = Some((t("SSH and SFTP connected"), Color::Success));
        form.user
            .update(cx, |editor, cx| editor.set_text("changed", window, cx));
    });
    cx.run_until_parked();
    assert!(form.read_with(cx, |form, _| form.test_result.is_none()));
    assert!(registry.read_with(cx, |registry, _| registry.catalog.hosts.is_empty()));
    panel.read_with(cx, |panel, _| {
        assert!(panel.temporary.is_empty());
        assert!(panel.links.is_empty());
        assert!(panel.terminals.is_empty());
    });
}
