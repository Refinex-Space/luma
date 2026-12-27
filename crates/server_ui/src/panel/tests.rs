use super::*;

#[gpui::test]
async fn search_selects_the_exact_visible_host_and_restores_the_tree(
    cx: &mut gpui::TestAppContext,
) {
    let (_workspace, panel, registry, _temp, cx) = connection::test_server_panel(cx).await;
    let mut exact = Host::parse("deploy@uat.example:2222").expect("valid host");
    exact.name = "投标 UAT".into();
    exact.group = "China/Delivery".into();
    exact.tags = "knowledge,java".into();
    let mut other = Host::parse("admin@beta.example").expect("valid host");
    other.name = "投标 UAT mirror".into();
    other.last_used = 4;
    registry.update(cx, |registry, cx| {
        registry
            .catalog
            .hosts
            .extend([other.clone(), exact.clone()]);
        registry.generation += 1;
        cx.notify();
    });
    panel.update_in(cx, |panel, window, cx| {
        panel.selected = Some(other.id);
        panel.folded.insert(exact.group.clone());
        panel.search.update(cx, |editor, cx| {
            editor.focus_handle(cx).focus(window, cx);
            editor.set_text("投标 uat", window, cx)
        });
    });
    cx.run_until_parked();
    assert_eq!(
        panel.read_with(cx, |panel, _| panel.selected),
        Some(exact.id)
    );
    cx.dispatch_action(menu::SelectNext);
    assert_eq!(
        panel.read_with(cx, |panel, _| panel.selected),
        Some(other.id)
    );
    panel.update_in(cx, |panel, window, cx| {
        panel.search.update(cx, |editor, cx| {
            editor.set_text("delivery deploy 2222 java", window, cx)
        });
    });
    cx.run_until_parked();
    assert_eq!(
        panel.read_with(cx, |panel, _| panel.selected),
        Some(exact.id)
    );
    cx.dispatch_action(menu::Cancel);
    cx.run_until_parked();
    panel.read_with(cx, |panel, cx| {
        assert_eq!(panel.selected, Some(other.id));
        assert!(panel.search.read(cx).text(cx).is_empty());
        assert!(panel.is_folded(&exact.group, cx));
        assert!(panel.pending.is_empty());
        assert!(panel.terminal_starts.is_empty());
    });
}

#[gpui::test]
async fn unmatched_search_cannot_open_the_previous_selection(cx: &mut gpui::TestAppContext) {
    let (_workspace, panel, _registry, _temp, cx) = connection::test_server_panel(cx).await;
    panel.update_in(cx, |state, window, cx| {
        let host = Host::parse("ops@offline.invalid").expect("valid host");
        state.selected = Some(host.id);
        state.temporary.push(host);
        state.search.update(cx, |editor, cx| {
            editor.set_text("missing", window, cx);
        });
    });
    cx.run_until_parked();
    assert_eq!(panel.read_with(cx, |panel, _| panel.selected), None);
    cx.dispatch_action(menu::Confirm);
    panel.read_with(cx, |panel, _| {
        assert!(panel.pending.is_empty());
        assert!(panel.terminal_starts.is_empty());
    });
}

#[gpui::test]
async fn a_thousand_hosts_reuse_the_index_and_keep_their_uuid_after_filtering(
    cx: &mut gpui::TestAppContext,
) {
    let (_workspace, panel, registry, _temp, cx) = connection::test_server_panel(cx).await;
    let hosts = (0..1000)
        .map(|index| Host {
            name: format!("Worker {index}"),
            address: format!("worker-{index}.invalid"),
            user: "ops".into(),
            group: format!("Cluster {}", index / 100),
            production: index % 5 == 0,
            favorite: index % 10 == 0,
            last_used: index,
            ..Default::default()
        })
        .collect::<Vec<_>>();
    let expected = hosts.get(995).expect("fixture").id;
    registry.update(cx, |registry, cx| {
        registry.catalog.hosts = hosts;
        registry.generation += 1;
        cx.notify();
    });
    cx.run_until_parked();
    panel.update_in(cx, |panel, window, cx| {
        panel.refresh_directory(cx);
        assert_eq!(panel.interface.directory.records.len(), 1000);
        assert!(
            !panel
                .interface
                .directory
                .rebuild_if_needed(registry.read(cx), &panel.temporary)
        );
        assert_eq!(panel.interface.directory.rows.len(), 1011);
        panel.search.update(cx, |editor, cx| {
            editor.set_text("prod ops worker-995", window, cx)
        });
    });
    cx.run_until_parked();
    panel.update_in(cx, |panel, window, cx| {
        assert_eq!(panel.selected, Some(expected));
        assert_eq!(panel.interface.directory.rows.len(), 1);
        panel
            .search
            .update(cx, |editor, cx| editor.clear(window, cx));
        panel.interface.favorites = true;
        panel.refresh_directory(cx);
        assert_eq!(panel.interface.directory.rows.len(), 100);
        assert!(panel.interface.directory.position(Some(expected)).is_none());
    });
}

#[test]
fn highlights_remain_utf8_boundaries_after_case_expansion() {
    let name = "İstanbul · 投标 UAT";
    let indices = directory::highlights(name, "投标 uat i");
    assert!(indices.iter().all(|index| name.is_char_boundary(*index)));
    assert_eq!(indices.len(), 6);
    assert_eq!(indices.first(), Some(&0));
}
