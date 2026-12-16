use super::*;
use crate::search::visual::{capture, click, pump};
use anyhow::Context as _;

pub(crate) fn visual(
    panel: &Entity<DatabasePanel>,
    source: &Source,
    workspace: &Entity<workspace::Workspace>,
    cx: &mut gpui::HeadlessAppContext,
    window: gpui::AnyWindowHandle,
    output: &std::path::Path,
) -> Result<()> {
    cx.update_window(window, |_, window, cx| {
        open(
            panel.clone(),
            source.clone(),
            "export_docs".into(),
            window,
            cx,
        );
    })?;
    pump(cx, |cx| {
        workspace.read(cx).active_item_as::<Documents>(cx).is_some()
    })?;
    let view = workspace
        .read_with(&*cx, |workspace, cx| {
            workspace.active_item_as::<Documents>(cx)
        })
        .context("Missing documents tab")?;
    let read = |cx: &mut gpui::HeadlessAppContext, total, first: Option<&str>| -> Result<()> {
        pump(cx, |cx| view.read(cx).task.is_none())?;
        view.read_with(&*cx, |view, _| {
            ensure!(view.error.is_none(), "Search failed: {:?}", view.error);
            let results = view.results.as_ref().context("Missing search results")?;
            ensure!(
                results.total == total && !results.lower_bound,
                "Wrong hit count"
            );
            if let Some(first) = first {
                ensure!(
                    view.document(0)
                        .is_some_and(|document| document.id == first),
                    "Unexpected first document"
                );
            }
            Ok(())
        })
    };
    read(cx, 257, None)?;
    capture(cx, window, output, "elastic-documents")?;
    let field = |name: &str| {
        view.read_with(&*cx, |view, _| {
            view.fields.iter().find(|field| field.name == name).cloned()
        })
        .context("Missing mapped field")
    };
    let serial = field("serial")?;
    let city = field("customer.city")?;
    let title = field("title")?;
    cx.update_window(window, |_, window, cx| {
        view.update(cx, |this, cx| {
            for column in this.columns.clone() {
                if !matches!(column.name.as_str(), "amount" | "customer.city") {
                    this.toggle_column(column, cx);
                }
            }
            this.toggle_column(title, cx);
            this.toggle_column(serial.clone(), cx);
            this.choose(serial.clone(), Operator::AtLeast, window, cx);
            this.input
                .update(cx, |editor, cx| editor.set_text("invalid", window, cx));
            this.add_filter(window, cx);
        })
    })?;
    ensure!(
        view.read_with(&*cx, |this, _| this.error.is_some()
            && this.task.is_none()
            && this.search.conditions.is_empty()),
        "Invalid numeric filter was accepted"
    );
    capture(cx, window, output, "elastic-invalid-filter")?;
    let bounds = view
        .read_with(&*cx, |view, cx| view.input.read(cx).last_bounds().copied())
        .context("Missing filter input")?;
    ensure!(
        f32::from(bounds.size.width) > 60.,
        "Filter input is too narrow"
    );
    cx.update_window(window, |_, window, cx| {
        view.update(cx, |this, cx| {
            this.input
                .update(cx, |editor, cx| editor.set_text("100", window, cx));
        })
    })?;
    click(
        cx,
        window,
        f32::from(bounds.right()) + 32.,
        f32::from(bounds.center().y),
        gpui::MouseButton::Left,
    )?;
    read(cx, 157, None)?;
    for id in ["100", "256"] {
        cx.update_window(window, |_, window, cx| {
            view.update(cx, |this, cx| this.sort(&serial, window, cx))
        })?;
        read(cx, 157, Some(id))?;
    }
    cx.update_window(window, |_, window, cx| {
        view.update(cx, |this, cx| {
            this.show_fields = false;
            this.turn(true, window, cx);
        })
    })?;
    read(cx, 157, Some("231"))?;
    capture(cx, window, output, "elastic-filtered-page")?;
    cx.update_window(window, |_, window, cx| {
        view.update(cx, |this, cx| {
            this.inspect(1, window, cx);
            this.copy(cx);
            let document = this.document(1).context("Missing second hit")?;
            let raw = document.source.raw().context("Expected document source")?;
            ensure!(
                document.source.cell("customer.city").as_deref() == Some("Tokyo"),
                "Wrong nested field"
            );
            ensure!(
                cx.read_from_clipboard()
                    .and_then(|item| item.text())
                    .as_deref()
                    == Some(raw),
                "Original JSON changed"
            );
            ensure!(
                this.detail
                    .as_ref()
                    .is_some_and(|editor| editor.read(cx).text(cx).contains("\n  \"serial\": 230")),
                "Missing formatted JSON"
            );
            anyhow::Ok(())
        })
    })??;
    capture(cx, window, output, "elastic-document-detail")?;
    cx.update_window(window, |_, window, cx| {
        view.update(cx, |this, cx| {
            this.close_detail(window, cx);
            this.turn(false, window, cx);
        })
    })?;
    read(cx, 157, Some("256"))?;
    cx.update_window(window, |_, window, cx| {
        view.update(cx, |this, cx| {
            this.choose(city, Operator::Missing, window, cx);
            this.add_filter(window, cx);
        })
    })?;
    read(cx, 22, Some("252"))?;
    ensure!(
        view.read_with(&*cx, |this, _| this.results.as_ref().is_some_and(
            |results| results.next.is_none()
                && results
                    .documents
                    .iter()
                    .all(|document| document.source.cell("customer.city").is_none())
        )),
        "Missing-field filter or last page is incorrect"
    );
    capture(cx, window, output, "elastic-missing-field")?;
    cx.update_window(window, |_, window, cx| {
        view.update(cx, |this, cx| this.open_console(window, cx))
    })?;
    capture(cx, window, output, "elastic-console")?;
    ensure!(
        workspace.read_with(&*cx, |workspace, cx| workspace
            .active_item_as::<Documents>(cx)
            .is_none()),
        "DSL console did not open"
    );
    Ok(())
}
