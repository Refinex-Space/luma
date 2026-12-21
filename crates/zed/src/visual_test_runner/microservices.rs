use super::spring::{selected, wait_for};
use anyhow::{Context as _, Result, ensure};
use editor::actions::ShowMicroservices;
use gpui::{Entity, Focusable as _, VisualTestAppContext, WindowHandle};
use lsp_locations::spring::microservices::{self as ui, Drive, Snapshot};
use project::spring::{
    beans::Location,
    dashboard::BootState,
    microservices::{Evidence, Kind, Provider, Resolution, Row},
};
use std::{collections::BTreeMap, fs, path::Path};
use workspace::{MultiWorkspace, Workspace};

pub(super) const ORDER: &str = "application/src/main/java/sample/OrderApplication.java";
const INVENTORY: &str = "library/src/main/java/sample/InventoryApplication.java";

pub(super) fn fixtures(root: &Path) -> Result<()> {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../project/src/spring/fixtures/microservices")
        .canonicalize()?;
    for file in [
        ORDER,
        INVENTORY,
        "application/src/main/java/sample/InventoryApi.java",
        "application/src/main/java/sample/InventoryClient.java",
        "application/src/main/java/sample/OrderService.java",
        "application/src/main/resources/application.yml",
        "application/src/main/resources/application-alibaba.properties",
        "application/src/main/resources/application-canary.properties",
        "application/src/main/resources/application-central.properties",
        "application/src/main/resources/application-consul.yml",
        "application/src/main/resources/application-direct.properties",
        "application/src/main/resources/application-duplicate.properties",
        "library/src/main/java/sample/InventoryController.java",
        "library/src/main/resources/application.properties",
    ] {
        let source = fixture.join(file);
        ensure!(
            source.is_file() && source.canonicalize()? == source,
            "Missing fixture {file}"
        );
        let destination = root.join(file);
        fs::create_dir_all(destination.parent().context("Missing module directory")?)?;
        fs::copy(source, destination)?;
    }
    Ok(())
}

pub(super) fn fixture_symbols(jdt: &lsp::FakeLanguageServer, root: &Path) -> Result<()> {
    // The shared JDT replay covers the Maven model but its lone DemoApplication
    // has different positions. Only supply symbols for these two fixture mains.
    let mut symbols = BTreeMap::new();
    let mut tokens = BTreeMap::new();
    for (relative, name) in [
        (ORDER, "OrderApplication"),
        (INVENTORY, "InventoryApplication"),
    ] {
        let path = root.join(relative);
        let source = fs::read_to_string(&path)?;
        let identifier = |prefix: &str, name: &str| -> Result<lsp::Range> {
            let line = source
                .lines()
                .position(|line| line.starts_with(&format!("{prefix}{name}")))
                .context("Missing fixture declaration")?;
            let start = u32::try_from(prefix.len())?;
            Ok(lsp::Range::new(
                lsp::Position::new(line.try_into()?, start),
                lsp::Position::new(line.try_into()?, start + u32::try_from(name.len())?),
            ))
        };
        let class = identifier("public class ", name)?;
        let main = identifier("    public static void ", "main")?;
        let reply: lsp::DocumentSymbolResponse = serde_json::from_value(serde_json::json!([{
            "kind":5, "name":name, "range":class, "selectionRange":class,
            "children":[{"kind":6, "name":"main(String[])", "detail":" : void",
                "range":main, "selectionRange":main}]
        }]))?;
        symbols.insert(path.clone(), reply);
        tokens.insert(path, vec![main.start.line, main.start.character, 4, 0, 82]);
    }
    jdt.set_request_handler::<lsp::request::DocumentSymbolRequest, _, _>(move |request, _| {
        let response = request
            .text_document
            .uri
            .to_file_path()
            .ok()
            .and_then(|file| symbols.get(&file).cloned());
        async move { Ok(response) }
    });
    jdt.set_request_handler::<lsp::SemanticTokensFullRequest, _, _>(move |request, _| {
        let data = request
            .text_document
            .uri
            .to_file_path()
            .ok()
            .and_then(|file| tokens.get(&file).cloned());
        async move {
            Ok(data.map(|data| {
                lsp::SemanticTokens {
                    data,
                    ..Default::default()
                }
                .into()
            }))
        }
    });
    Ok(())
}

struct Probe<'a> {
    handle: WindowHandle<MultiWorkspace>,
    workspace: Entity<Workspace>,
    output: &'a Path,
}

fn row(snapshot: &Snapshot, kind: Kind, term: &str) -> Result<usize> {
    snapshot
        .visible
        .iter()
        .copied()
        .find(|&id| {
            snapshot
                .index
                .rows
                .get(id)
                .is_some_and(|row| row.kind == kind && row.title.contains(term))
        })
        .with_context(|| format!("Missing {kind:?} {term}"))
}

fn current(snapshot: &Snapshot) -> Result<&Row> {
    snapshot
        .selected
        .and_then(|id| snapshot.index.rows.get(id))
        .context("Expected a selected record")
}

impl Probe<'_> {
    fn capture(&self, name: &str, cx: &mut VisualTestAppContext) -> Result<()> {
        cx.update_window(self.handle.into(), |_, window, _| window.refresh())?;
        cx.run_until_parked();
        let image = cx.capture_screenshot(self.handle.into())?;
        ensure!(
            image.width() > 0 && image.height() > 0,
            "Missing Explorer pixels"
        );
        let mut screenshot = tempfile::NamedTempFile::new_in(self.output)?;
        image.write_to(&mut screenshot, image::ImageFormat::Png)?;
        screenshot.persist(self.output.join(format!("{name}.png")))?;
        println!("Captured {name}: {}×{}", image.width(), image.height());
        Ok(())
    }

    fn drive(&self, command: Drive, cx: &mut VisualTestAppContext) -> Result<()> {
        cx.update_window(self.handle.into(), |_, window, cx| {
            self.workspace.update(cx, |workspace, cx| {
                ui::drive(workspace, command, window, cx)
            })
        })??;
        cx.run_until_parked();
        Ok(())
    }

    fn ready(&self, cx: &VisualTestAppContext) -> Result<Snapshot> {
        let snapshot = wait_for(cx, 55, "Spring Cloud topology", |cx| {
            ui::ready(self.workspace.read(cx), cx)
        })?;
        ensure!(
            snapshot.registry_requests == 0,
            "Unexpected registry access"
        );
        Ok(snapshot)
    }

    fn change(&self, command: Drive, cx: &mut VisualTestAppContext) -> Result<Snapshot> {
        self.drive(command, cx)?;
        self.ready(cx)
    }

    fn show(&self, cx: &mut VisualTestAppContext) -> Result<Snapshot> {
        cx.dispatch_action(self.handle.into(), ShowMicroservices);
        self.ready(cx)
    }

    fn visit(
        &self,
        command: Drive,
        site: &Location,
        symbol: &str,
        name: &str,
        cx: &mut VisualTestAppContext,
    ) -> Result<()> {
        self.drive(command, cx)?;
        wait_for(cx, 15, name, |cx| {
            let workspace = self.workspace.read(cx);
            ui::ready(workspace, cx)?;
            Ok(selected(
                workspace,
                &site.path,
                site.range.start,
                symbol,
                cx,
            ))
        })?;
        self.capture(name, cx)?;
        let reverse = self.show(cx)?;
        let hits = reverse.index.at(&site.path, site.range.start);
        ensure!(
            !hits.is_empty() && hits.iter().all(|id| reverse.visible.contains(id)),
            "Missing source links"
        );
        if hits.len() > 1 {
            ensure!(
                reverse.selected.is_none() && hits.len() == reverse.matches,
                "Ambiguous source selected implicitly"
            );
            self.capture(&format!("{name}-reverse"), cx)?;
        } else {
            ensure!(
                reverse.selected.as_ref() == hits.first(),
                "Source lost its record"
            );
        }
        self.change(Drive::Clear, cx)?;
        Ok(())
    }

    fn exercise(&self, cx: &mut VisualTestAppContext) -> Result<()> {
        let initial = self.show(cx)?;
        println!(
            "Cloud records={}, omitted={}, limited={}",
            initial.matches, initial.index.omitted, initial.index.limited
        );
        for row in &initial.index.rows {
            println!(
                "{:?} {:?} {} {} ({} links)",
                row.kind,
                row.resolution,
                row.module,
                row.title,
                row.links.len()
            );
        }
        let inventory = row(&initial, Kind::Service, "inventory")?;
        let service = self.change(Drive::Select(inventory), cx)?;
        ensure!(
            current(&service)?
                .links
                .iter()
                .any(|link| link.location.path.ends_with("OrderService.java")),
            "Service has no reverse caller"
        );
        self.capture("01-service", cx)?;
        let source = self.change(Drive::Evidence(Some(Evidence::Source)), cx)?;
        let call = row(&source, Kind::Call, "inventory")?;
        let detail = self.change(Drive::Select(call), cx)?;
        let caller = current(&detail)?;
        ensure!(
            caller.resolution == Resolution::Candidate
                && caller.detail.contains("placeOrder")
                && caller.title.contains("GET /api/stock/{sku}"),
            "Missing Feign call target"
        );
        self.change(Drive::Module(Some(caller.module.clone())), cx)?;
        self.change(Drive::Kind(Some(Kind::Call)), cx)?;
        let filtered = self.change(Drive::Search("placeOrder inventory".into()), cx)?;
        ensure!(filtered.visible == [call], "Wrong filtered caller");
        self.capture("02-call", cx)?;
        self.change(Drive::Prepare(Provider::Consul, "18500".into()), cx)?;
        self.capture("03-not-authorized", cx)?;
        self.visit(
            Drive::Open,
            caller.location.as_ref().context("No call site")?,
            "inventory.stock",
            "04-caller-source",
            cx,
        )?;
        for (file, symbol, name) in [
            (
                "InventoryClient.java",
                r#"@FeignClient(name = "${inventory.service:inventory}", contextId = "stockClient", path = "/api")"#,
                "05-client-source",
            ),
            (
                "InventoryApi.java",
                r#"@GetMapping("/stock/{sku}")"#,
                "06-contract-source",
            ),
            ("InventoryController.java", "stock", "07-handler-source"),
        ] {
            let current_index = self.change(Drive::Clear, cx)?;
            let selected = self.change(
                Drive::Select(row(&current_index, Kind::Call, "inventory")?),
                cx,
            )?;
            let (position, link) = current(&selected)?
                .links
                .iter()
                .enumerate()
                .find(|(_, link)| link.location.path.ends_with(file))
                .with_context(|| format!("No source link to {file}"))?;
            self.visit(Drive::Target(position), &link.location, symbol, name, cx)?;
        }
        let base = self.change(Drive::Clear, cx)?;
        let route = self.change(Drive::Select(row(&base, Kind::Route, "stock-route")?), cx)?;
        ensure!(
            current(&route)?.service.as_deref() == Some("inventory")
                && current(&route)?.detail.contains("/stock/**"),
            "Wrong base route"
        );
        self.capture("08-gateway", cx)?;
        self.visit(
            Drive::Open,
            current(&route)?
                .location
                .as_ref()
                .context("Missing route URI")?,
            "uri",
            "08-gateway-source",
            cx,
        )?;
        let canary = self.change(Drive::Profile("canary".into()), cx)?;
        let staged = self.change(
            Drive::Select(row(&canary, Kind::Route, "staged-route")?),
            cx,
        )?;
        ensure!(
            staged.index.profile == "canary"
                && current(&staged)?.service.as_deref() == Some("beta")
                && current(&staged)?.resolution == Resolution::Unresolved,
            "Wrong canary target"
        );
        self.capture("09-canary", cx)?;
        let duplicate = self.change(Drive::Profile("duplicate".into()), cx)?;
        let conflict = self.change(Drive::Select(row(&duplicate, Kind::Call, "inventory")?), cx)?;
        ensure!(
            current(&conflict)?.resolution == Resolution::Ambiguous,
            "Duplicate service was resolved silently"
        );
        self.capture("10-conflict", cx)?;
        let direct = self.change(Drive::Profile("direct".into()), cx)?;
        let bypass = self.change(Drive::Select(row(&direct, Kind::Call, "")?), cx)?;
        ensure!(
            current(&bypass)?.resolution == Resolution::External
                && current(&bypass)?.probe_service().is_none(),
            "Direct URL marked as discoverable"
        );
        self.capture("10-direct", cx)?;
        let alibaba = self.change(Drive::Profile("alibaba".into()), cx)?;
        self.change(Drive::Select(row(&alibaba, Kind::Discovery, "Nacos")?), cx)?;
        self.capture("11-nacos-static", cx)?;
        let consul = self.change(Drive::Profile("consul".into()), cx)?;
        self.change(Drive::Select(row(&consul, Kind::Discovery, "Consul")?), cx)?;
        self.capture("12-consul-static", cx)?;
        let config = self.change(Drive::Profile("central".into()), cx)?;
        self.change(
            Drive::Select(row(&config, Kind::Configuration, "Spring Cloud Config")?),
            cx,
        )?;
        self.capture("13-config", cx)?;
        self.change(Drive::Profile(String::new()), cx)?;
        let builds = self.change(Drive::Evidence(Some(Evidence::Classpath)), cx)?;
        self.change(Drive::Select(row(&builds, Kind::Build, "openfeign")?), cx)?;
        self.capture("14-classpath", cx)?;
        let launch = self.change(Drive::Evidence(Some(Evidence::Dashboard)), cx)?;
        ensure!(
            launch.matches == 2,
            "Expected two Boot launch configurations"
        );
        self.change(
            Drive::Select(row(&launch, Kind::Launch, "OrderApplication")?),
            cx,
        )?;
        self.capture("15-launch", cx)?;
        let empty = self.change(Drive::Search("absent-service".into()), cx)?;
        ensure!(
            empty.matches == 0 && empty.selected.is_none(),
            "Empty selection retained"
        );
        self.capture("16-empty", cx)?;
        let action = cx.read(|cx| cx.build_action("spring::ShowBootDashboard", None))?;
        cx.update_window(self.handle.into(), |_, window, cx| {
            window.dispatch_action(action, cx)
        })?;
        wait_for(cx, 10, "Boot Dashboard", |cx| {
            let apps = debugger_ui::spring_dashboard::apps(self.workspace.read(cx), cx)?;
            Ok(
                (apps.len() == 2 && apps.iter().all(|app| app.state == BootState::Stopped))
                    .then_some(()),
            )
        })?;
        self.capture("17-dashboard", cx)?;
        println!("Both Boot services stopped. Registry requests: 0.");
        Ok(())
    }
}

pub(super) fn preview(
    handle: WindowHandle<MultiWorkspace>,
    output: &Path,
    cx: &mut VisualTestAppContext,
) -> Result<()> {
    let workspace = handle.update(cx, |multi, window, cx| {
        window.focus(&multi.workspace().focus_handle(cx), cx);
        multi.workspace().clone()
    })?;
    Probe {
        handle,
        workspace,
        output,
    }
    .exercise(cx)
}
