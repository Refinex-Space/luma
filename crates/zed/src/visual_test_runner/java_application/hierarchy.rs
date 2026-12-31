use super::*;
use crate::related::{Probe, marker};
use call_hierarchy::JavaHierarchyPreview;
use editor::actions::{GoToSuper, ShowMethodHierarchy};

const REPORT: &str = "application/src/main/java/sample/ReportFormatter.java";
const DETAIL: &str = "application/src/main/java/sample/DetailFormatter.java";
const BASE: &str = "library/src/main/java/sample/AbstractFormatter.java";
const TEXT: &str = "library/src/main/java/sample/TextFormatter.java";
const AUDIT: &str = "library/src/main/java/sample/Audit.java";
const PRINT: &str = "application/src/main/java/sample/PrintFormatter.java";

impl Scene<'_> {
    fn hierarchy_page(&self, cx: &VisualTestAppContext) -> Result<JavaHierarchyPreview> {
        let page = spring::wait_for(cx, 30, "Java hierarchy response", |cx| {
            JavaHierarchyPreview::read(self.workspace.read(cx), cx)
        })?;
        println!("JDT hierarchy {page:?}");
        Ok(page)
    }

    fn hierarchy_filter(&self, text: &str, cx: &mut VisualTestAppContext) -> Result<()> {
        cx.capture_screenshot(self.handle.into())?;
        cx.simulate_input(self.handle.into(), text);
        spring::wait_for(cx, 5, "one matching declaration", |cx| {
            Ok(JavaHierarchyPreview::read(self.workspace.read(cx), cx)?
                .filter(|page| matches!(page.rows.as_slice(),[(name,_,_)] if name.contains(text))))
        })?;
        Ok(())
    }

    pub(super) fn hierarchy(&self, root: &Path, cx: &mut VisualTestAppContext) -> Result<()> {
        let probe = Probe {
            handle: self.handle,
            workspace: self.workspace.clone(),
            root,
            output: self.output,
        };
        let visit =
            |site: &str, token: &str, cx: &mut VisualTestAppContext| -> Result<lsp::Position> {
                let (point, position) = marker(&root.join(site), token)?;
                probe.open_source(site, point, cx)?;
                self.handle.update(cx, |_, window, cx| {
                    ensure!(
                        window.is_action_available(&GoToSuper, cx)
                            && window.is_action_available(&ShowMethodHierarchy, cx),
                        "Java hierarchy actions missing"
                    );
                    anyhow::Ok(())
                })??;
                Ok(position)
            };
        let go = |key: &str, cx: &mut VisualTestAppContext| {
            self.keys(key, cx);
            self.hierarchy_page(cx)
        };
        let initial = visit(REPORT, "return normalize(value)", cx)?;
        self.capture("01-method-body", cx)?;
        let targets = go("cmd-u", cx)?;
        ensure!(
            !targets.partial
                && targets.rows.len() == 2
                && targets
                    .rows
                    .iter()
                    .any(|(title, line, _)| title == "AbstractFormatter.format" && *line == 23)
                && targets
                    .rows
                    .iter()
                    .any(|(title, line, _)| title == "Audit.format" && *line == 16),
            "Missing independent generic parent or interface"
        );
        self.capture("02-parent-methods", cx)?;
        self.hierarchy_filter("AbstractFormatter", cx)?;
        self.capture("03-filtered", cx)?;
        self.keys("enter", cx);
        let (_, parent) = marker(&root.join(BASE), "format(T value)")?;
        probe.expect_source(BASE, parent, "format", cx)?;
        self.capture("04-generic-source", cx)?;
        self.keys("cmd-alt-left", cx);
        probe.expect_source(REPORT, initial, "", cx)?;
        self.capture("05-back", cx)?;
        let page = go("cmd-shift-h", cx)?;
        ensure!(
            !page.partial
                && page.root.as_deref() == Some("ReportFormatter.format")
                && page.rows.len() == 3
                && page
                    .rows
                    .iter()
                    .any(|(title, line, above)| title == "DetailFormatter.format"
                        && *line == 23
                        && !above),
            "Expected both immediate parents and one override"
        );
        self.capture("06-method-hierarchy", cx)?;
        self.handle.update(cx, |_, window, cx| {
            for action in [&menu::SelectChild as &dyn gpui::Action, &menu::Confirm] {
                ensure!(
                    ui::KeyBinding::for_action(action, cx)
                        .keyboard_shortcut_text(window, cx)
                        .is_some(),
                    "Missing visible shortcut for {}",
                    action.name()
                );
            }
            anyhow::Ok(())
        })??;
        self.hierarchy_filter("AbstractFormatter", cx)?;
        let parent = go("tab", cx)?;
        ensure!(
            !parent.partial
                && matches!(parent.rows.as_slice(),[(name,16,true)] if name=="Formatter.format"),
            "Expected generic declaration"
        );
        self.capture("07-grandparent", cx)?;
        let returned = go("shift-tab", cx)?;
        ensure!(
            returned
                .rows
                .get(returned.selected)
                .is_some_and(|row| row.0 == "AbstractFormatter.format")
        );
        self.capture("08-reselected", cx)?;
        self.hierarchy_filter("DetailFormatter", cx)?;
        self.keys("f4", cx);
        let (_, leaf) = marker(&root.join(DETAIL), "format(String value)")?;
        probe.expect_source(DETAIL, leaf, "format", cx)?;
        self.capture("09-override", cx)?;
        visit(REPORT, "format(int count)", cx)?;
        self.keys("cmd-u", cx);
        let (_, parent_overload) = marker(&root.join(BASE), "format(int count)")?;
        probe.expect_source(BASE, parent_overload, "format", cx)?;
        self.capture("10-overload", cx)?;
        visit(REPORT, "ReportFormatter extends", cx)?;
        let parents = go("cmd-u", cx)?;
        ensure!(
            parents.rows.len() == 2
                && parents
                    .rows
                    .iter()
                    .any(|row| row.0 == "TextFormatter" && row.1 == 8)
                && parents
                    .rows
                    .iter()
                    .any(|row| row.0 == "Audit" && row.1 == 9),
            "Class parents confused with methods"
        );
        self.capture("11-parent-types", cx)?;
        self.keys("escape", cx);
        visit(REPORT, "ReportFormatter()", cx)?;
        self.keys("cmd-u", cx);
        let (_, constructor) = marker(&root.join(TEXT), "TextFormatter()")?;
        probe.expect_source(TEXT, constructor, "TextFormatter", cx)?;
        self.capture("12-constructor", cx)?;
        visit(REPORT, "-> normalize", cx)?;
        self.keys("cmd-u", cx);
        let (_, contract) = marker(&root.join(AUDIT), "format(String value)")?;
        probe.expect_source(AUDIT, contract, "format", cx)?;
        self.capture("13-lambda", cx)?;
        visit(BASE, "format(T value)", cx)?;
        let reverse = go("cmd-shift-h", cx)?;
        ensure!(
            !reverse.partial
                && reverse.rows.len() == 2
                && reverse
                    .rows
                    .iter()
                    .any(|(name, line, above)| name == "ReportFormatter.format"
                        && *line == 23
                        && !above)
                && !reverse
                    .rows
                    .iter()
                    .any(|(name, _, _)| name.contains("TextFormatter")
                        || name.contains("DetailFormatter")),
            "An inheritor or indirect descendant was presented as a direct override"
        );
        self.capture("14-generic-children", cx)?;
        self.keys("escape", cx);
        visit(REPORT, "format(String value)", cx)?;
        let types = go("ctrl-h", cx)?;
        ensure!(
            types.rows.iter().any(|row| row.0 == "Audit" && row.1 == 9)
                && types
                    .rows
                    .iter()
                    .any(|row| row.0 == "TextFormatter" && row.1 == 8)
        );
        self.capture("15-types-from-method", cx)?;
        self.keys("escape", cx);
        let (_, report_constructor) = marker(&root.join(REPORT), "ReportFormatter()")?;
        for (token, frame) in [
            ("PrintFormatter()", "16-implicit"),
            ("PrintFormatter(int copies)", "17-delegated"),
        ] {
            visit(PRINT, token, cx)?;
            self.keys("cmd-u", cx);
            probe.expect_source(REPORT, report_constructor, "ReportFormatter", cx)?;
            self.capture(frame, cx)?;
        }
        visit(PRINT, "::format;", cx)?;
        self.keys("cmd-u", cx);
        probe.expect_source(AUDIT, contract, "format", cx)?;
        self.capture("18-method-reference", cx)?;
        let (mut end, _) = marker(&root.join(AUDIT), "String value);")?;
        end.column += "String value);".len() as u32;
        probe.open_source(AUDIT, end, cx)?;
        let interface = go("cmd-shift-h", cx)?;
        ensure!(
            interface.root.as_deref() == Some("Audit.format")
                && interface
                    .rows
                    .iter()
                    .any(|row| row.0 == "ReportFormatter.format" && row.1 == 23)
                && interface.rows.iter().all(|row| !row.2 && row.1 != 34),
            "Semicolon lost its interface method or selected the integer overload"
        );
        self.capture("19-interface-implementations", cx)?;
        self.hierarchy_filter("ReportFormatter$1", cx)?;
        self.keys("f4", cx);
        let (_, implementation) = marker(&root.join(REPORT), "value ->")?;
        probe.expect_source(REPORT, implementation, "value ->", cx)?;
        self.capture("20-functional-implementation", cx)?;
        visit(REPORT, "normalize(String title)", cx)?;
        let hidden = go("cmd-shift-h", cx)?;
        ensure!(
            hidden.rows.is_empty() && hidden.root.is_none(),
            "Private method entered the hierarchy"
        );
        self.capture("21-private", cx)?;
        self.keys("escape", cx);
        println!(
            "Verified Java direct parents, generic substitution, overloads, explicit constructor, lambda, immediate overrides and return history"
        );
        Ok(())
    }
}
