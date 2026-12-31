use super::*;
use crate::related::{Probe, marker};
use editor::{
    Editor, SelectionEffects,
    actions::{MoveStatementDown, MoveStatementUp, ToggleCase},
    scroll::Autoscroll,
};
use language::{ParseStatus, Point};
use rope::Rope;

const REPORT: &str = "application/src/main/java/sample/ReportFormatter.java";
const LAUNCH: &str = "application/src/main/java/sample/launch/LaunchProbe.java";

fn point(text: &str, needle: &str) -> Result<Point> {
    let start = text.find(needle).context("fixture marker")?;
    Ok(Rope::from(text).offset_to_point(start))
}

impl Scene<'_> {
    fn verify_edit(
        &self,
        expected: &str,
        tokens: &[&str],
        selected: bool,
        cx: &mut VisualTestAppContext,
    ) -> Result<()> {
        let editor = spring::wait_for(cx, 10, "Java incremental parse", |cx| {
            let editor = self
                .workspace
                .read(cx)
                .active_item_as::<Editor>(cx)
                .context("active Java editor")?;
            let buffer = editor
                .read(cx)
                .buffer()
                .read(cx)
                .as_singleton()
                .context("one Java buffer")?;
            let parsing = *buffer.read(cx).parse_status().borrow() != ParseStatus::Idle;
            Ok((!parsing).then_some(editor))
        })?;
        self.handle.update(cx, |_, window, cx| {
            editor.update(cx, |editor, cx| {
                ensure!(
                    editor.focus_handle(cx).contains_focused(window, cx),
                    "lost editor focus"
                );
                ensure!(
                    editor.text(cx) == expected,
                    "unexpected text after editing {:?}",
                    tokens
                );
                let display = editor.display_snapshot(cx);
                let selections = editor.selections.all::<Point>(&display);
                ensure!(selections.len() == tokens.len(), "lost a Java selection");
                for (selection, token) in selections.iter().zip(tokens) {
                    let start = point(expected, token)?;
                    let end = if selected {
                        Point::new(start.row, start.column + token.len() as u32)
                    } else {
                        start
                    };
                    ensure!(
                        selection.range() == (start..end),
                        "selection for {token} at {:?}",
                        selection.range()
                    );
                }
                anyhow::Ok(())
            })
        })??;
        Ok(())
    }

    pub(super) fn editing(&self, root: &Path, cx: &mut VisualTestAppContext) -> Result<()> {
        let probe = Probe {
            handle: self.handle,
            workspace: self.workspace.clone(),
            root,
            output: self.output,
        };
        let report = fs::read_to_string(root.join(REPORT))?;
        let method = "format(int count)";
        probe.open_source(REPORT, marker(&root.join(REPORT), method)?.0, cx)?;
        self.verify_edit(&report, &[method], false, cx)?;
        self.handle.update(cx, |_, window, cx| {
            for action in [
                &MoveStatementUp as &dyn gpui::Action,
                &MoveStatementDown,
                &ToggleCase,
            ] {
                ensure!(
                    window.is_action_available(action, cx)
                        && ui::KeyBinding::for_action(action, cx)
                            .keyboard_shortcut_text(window, cx)
                            .is_some(),
                    "unreachable Java editor action {}",
                    action.name()
                );
            }
            anyhow::Ok(())
        })??;
        let declaration = |token: &str| -> Result<usize> {
            let start = report.find(token).context("sample method")?;
            report
                .get(..start)
                .context("declaration prefix")?
                .rfind("    /**")
                .context("attached documentation")
        };
        let first = declaration("format(String value)")?;
        let second = declaration(method)?;
        let end = declaration("asAudit()")?;
        let mut moved = report.clone();
        let block = report.get(first..second).context("first overload")?;
        let next = report.get(second..end).context("second overload")?;
        moved.replace_range(first..end, &format!("{next}{block}"));
        self.capture("01-overrides", cx)?;
        for (key, expected, name) in [
            ("cmd-shift-up", &moved, "02-move-declaration"),
            ("cmd-z", &report, "03-undo-declaration"),
            ("cmd-shift-z", &moved, "04-redo-declaration"),
            ("cmd-shift-down", &report, "05-return-declaration"),
        ] {
            self.keys(key, cx);
            self.verify_edit(expected, &[method], false, cx)?;
            self.capture(name, cx)?;
        }

        let launch = fs::read_to_string(root.join(LAUNCH))?;
        let statement = "System.out.println(\"arguments=";
        probe.open_source(LAUNCH, marker(&root.join(LAUNCH), statement)?.0, cx)?;
        self.verify_edit(&launch, &[statement], false, cx)?;
        self.capture("06-before-branch", cx)?;
        let line = launch
            .lines()
            .find(|line| line.contains(statement))
            .context("statement")?;
        let condition = launch
            .lines()
            .find(|line| line.contains("if (arguments.length"))
            .context("branch")?;
        let inside = launch.replacen(
            &format!("{line}\n{condition}"),
            &format!("{condition}\n    {line}"),
            1,
        );
        ensure!(launch != inside);
        self.keys("cmd-shift-down", cx);
        self.verify_edit(&inside, &[statement], false, cx)?;
        self.capture("07-inside-branch", cx)?;
        self.keys("cmd-z", cx);
        self.verify_edit(&launch, &[statement], false, cx)?;
        self.capture("08-undo-branch", cx)?;

        let editor = cx
            .read(|cx| self.workspace.read(cx).active_item_as::<Editor>(cx))
            .context("application editor")?;
        let mut labels = Vec::new();
        for token in ["origin=", "mode="] {
            let start = point(&launch, token)?;
            labels.push(start..Point::new(start.row, start.column + token.len() as u32));
        }
        self.handle.update(cx, |_, window, cx| {
            editor.update(cx, |editor, cx| {
                editor.change_selections(
                    SelectionEffects::scroll(Autoscroll::center()),
                    window,
                    cx,
                    |selections| selections.select_ranges(labels),
                );
            });
        })?;
        self.verify_edit(&launch, &["origin=", "mode="], true, cx)?;
        self.capture("09-labels", cx)?;
        self.keys("cmd-shift-u", cx);
        let uppercase = launch
            .replace("\"origin=", "\"ORIGIN=")
            .replace("\"mode=", "\"MODE=");
        self.verify_edit(&uppercase, &["ORIGIN=", "MODE="], true, cx)?;
        self.capture("10-case", cx)?;
        self.keys("cmd-z", cx);
        self.verify_edit(&launch, &["origin=", "mode="], true, cx)?;
        self.capture("11-undo-case", cx)?;
        cx.update(|cx| {
            editor.update(cx, |editor, cx| {
                editor.set_read_only(true);
                cx.notify()
            })
        });
        self.capture("12-read-only", cx)?;
        self.keys("cmd-shift-up", cx);
        self.keys("cmd-shift-u", cx);
        self.verify_edit(&launch, &["origin=", "mode="], true, cx)?;
        self.handle.update(cx, |_, window, cx| {
            ensure!(
                !window.is_action_available(&MoveStatementUp, cx)
                    && !window.is_action_available(&ToggleCase, cx),
                "read-only action exposed"
            );
            anyhow::Ok(())
        })??;
        self.capture("13-unchanged", cx)?;
        let control = condition.strip_suffix(" {").context("block header")?;
        let end_block = launch
            .find(condition)
            .and_then(|offset| launch.get(offset..))
            .context("branch extent")?;
        let branch_end = end_block.find("\n        }").context("closing brace")?;
        let content = end_block.get(..branch_end).context("branch body")?;
        let with_braces = format!("{content}\n        }}");
        let without_braces = content.replacen(condition, control, 1);
        let implicit = launch.replacen(&with_braces, &without_braces, 1);
        let cursor = point(&implicit, statement)?;
        self.handle.update(cx, |_, window, cx| {
            editor.update(cx, |editor, cx| {
                editor.set_read_only(false);
                editor.finalize_last_transaction(cx);
                editor.set_text(implicit.clone(), window, cx);
                editor.change_selections(
                    SelectionEffects::scroll(Autoscroll::center()),
                    window,
                    cx,
                    |s| {
                        s.select_ranges([cursor..cursor]);
                    },
                );
                editor.finalize_last_transaction(cx);
            })
        })?;
        self.verify_edit(&implicit, &[statement], false, cx)?;
        self.capture("14-single-statement", cx)?;
        let expected = if root.join(".editorconfig").exists() {
            inside.replacen(condition, &format!("{control}\n        {{"), 1)
        } else {
            inside
        };
        self.keys("cmd-shift-down", cx);
        self.verify_edit(&expected, &[statement], false, cx)?;
        self.capture("15-surround", cx)?;
        self.keys("cmd-z", cx);
        self.verify_edit(&implicit, &[statement], false, cx)?;
        self.capture("16-undo-surround", cx)?;
        self.keys("cmd-z", cx);
        self.verify_edit(&launch, &["origin=", "mode="], true, cx)?;
        self.capture("17-restored", cx)?;
        println!(
            "Verified Java structured edits, two carets, history and read-only action availability"
        );
        Ok(())
    }
}
