mod columns;
#[path = "document.rs"]
mod document;
mod places;
mod search;
mod view;

use crate::{
    ServerPanel,
    queue::{Locate, Queue},
};
use anyhow::{Result, anyhow, ensure};
use columns::{Column, Columns};
use editor::{Editor, EditorEvent};
use gpui::{
    ClipboardItem, Entity, EventEmitter, FocusHandle, Focusable, ScrollStrategy, Subscription,
    Task, UniformListScrollHandle, WeakEntity,
};
use gpui_tokio::Tokio;
use server_core::{Endpoint, Entry, Kind};
use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    sync::Arc,
};
use ui::{Tooltip, prelude::*, t};
use util::ResultExt as _;
use workspace::{
    DraggedSelection,
    item::{Item, ItemEvent},
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum OpenMode {
    Resume,
    Folder,
    NewTab,
}

fn focus_existing(
    workspace: &Entity<workspace::Workspace>,
    endpoint: &Endpoint,
    folder: Option<&Path>,
    window: &mut Window,
    cx: &mut App,
) -> bool {
    let current = workspace.read(cx).active_item_as::<FileBrowser>(cx);
    let candidate = workspace
        .read(cx)
        .items_of_type::<FileBrowser>(cx)
        .filter_map(|item| {
            let browser = item.read(cx);
            let side = [browser.active, browser.active.other()]
                .into_iter()
                .find(|side| {
                    let pane = browser.pane(*side);
                    pane.endpoint.active()
                        && pane.endpoint.id() == endpoint.id()
                        && folder.is_none_or(|folder| pane.folder == folder)
                })?;
            Some((item, side))
        })
        .max_by_key(|(item, _)| (Some(item) == current.as_ref(), item.entity_id()));
    let Some((item, side)) = candidate else {
        return false;
    };
    item.update(cx, |browser, cx| {
        if browser.form.is_none() && browser.search.is_none() {
            browser.active = side;
            cx.notify();
        }
    });
    workspace.update(cx, |workspace, cx| {
        workspace.activate_item(&item, true, true, window, cx)
    })
}

pub(super) fn open(
    panel: WeakEntity<ServerPanel>,
    remote: Endpoint,
    start: Option<PathBuf>,
    window: &mut Window,
    cx: &mut App,
) {
    open_with_mode(panel, remote, start, OpenMode::NewTab, window, cx)
}

pub(super) fn open_with_mode(
    panel: WeakEntity<ServerPanel>,
    remote: Endpoint,
    start: Option<PathBuf>,
    mode: OpenMode,
    window: &mut Window,
    cx: &mut App,
) {
    window.defer(cx, move |window, cx| {
        let Some(panel) = panel.upgrade() else { return };
        let Some(workspace) = panel.read(cx).workspace.upgrade() else {
            return;
        };
        if !remote.active() {
            return;
        }
        let folder = if mode == OpenMode::Folder {
            start.as_deref()
        } else {
            None
        };
        if mode != OpenMode::NewTab && focus_existing(&workspace, &remote, folder, window, cx) {
            return;
        }
        let browser = cx.new(|cx| FileBrowser::new(panel, remote, start, window, cx));
        workspace.update(cx, |workspace, cx| {
            workspace.add_item_to_active_pane(Box::new(browser), None, true, window, cx);
        });
    });
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Side {
    Left,
    Right,
}

impl Side {
    const ALL: [Self; 2] = [Self::Left, Self::Right];
    fn other(self) -> Self {
        match self {
            Self::Left => Self::Right,
            Self::Right => Self::Left,
        }
    }
    fn key(self) -> usize {
        self as usize
    }
}

#[derive(Default)]
struct Listing {
    entries: Vec<Entry>,
    rows: Vec<usize>,
    selection: HashSet<PathBuf>,
    anchor: Option<PathBuf>,
    cursor: Option<PathBuf>,
    hidden: bool,
    filter: String,
    sort: Option<(Column, bool)>,
}

impl Listing {
    fn clear(&mut self) {
        self.entries.clear();
        self.rows.clear();
        self.deselect();
    }
    fn deselect(&mut self) {
        self.selection.clear();
        self.cursor = None;
        self.anchor = None;
    }
    fn append(&mut self, entries: Vec<Entry>) {
        let start = self.entries.len();
        self.entries.extend(entries);
        self.filter_from(start);
    }
    fn filter_from(&mut self, start: usize) {
        let filter = &self.filter;
        self.rows
            .extend(
                self.entries
                    .iter()
                    .enumerate()
                    .skip(start)
                    .filter_map(|(index, entry)| {
                        let name = entry.path.file_name()?;
                        ((self.hidden || !name.as_encoded_bytes().starts_with(b"."))
                            && (filter.is_empty()
                                || basename(&entry.path).to_lowercase().contains(filter)))
                        .then_some(index)
                    }),
            );
    }
    fn refilter(&mut self) {
        self.rows.clear();
        self.filter_from(0);
        self.sort_rows();
        self.deselect();
    }
    fn sort_rows(&mut self) {
        let (column, descending) = self.sort.unwrap_or((Column::Name, false));
        let entries = &self.entries;
        self.rows.sort_unstable_by(|first, second| {
            let (Some(first), Some(second)) = (entries.get(*first), entries.get(*second)) else {
                return first.cmp(second);
            };
            (second.kind == Kind::Directory)
                .cmp(&(first.kind == Kind::Directory))
                .then_with(|| {
                    let order = match column {
                        Column::Name => first.path.file_name().cmp(&second.path.file_name()),
                        Column::Kind => (first.kind as u8).cmp(&(second.kind as u8)),
                        Column::Owner => (first.uid, first.gid).cmp(&(second.uid, second.gid)),
                        Column::Size => first.size.cmp(&second.size),
                        Column::Modified => first.modified.cmp(&second.modified),
                        Column::Mode => first.mode.cmp(&second.mode),
                    }
                    .then_with(|| first.path.cmp(&second.path));
                    if descending { order.reverse() } else { order }
                })
        });
    }
    fn row(&self, index: usize) -> Option<&Entry> {
        self.entries.get(*self.rows.get(index)?)
    }
    fn index_of(&self, path: &Path) -> Option<usize> {
        self.rows.iter().position(|index| {
            self.entries
                .get(*index)
                .is_some_and(|entry| entry.path == path)
        })
    }
    fn select(&mut self, index: usize, toggle: bool, extend: bool) {
        let Some(path) = self.row(index).map(|entry| entry.path.clone()) else {
            return;
        };
        if !toggle {
            self.selection.clear()
        }
        if let Some(start) = self
            .anchor
            .as_deref()
            .filter(|_| extend)
            .and_then(|anchor| self.index_of(anchor))
        {
            for row in start.min(index)..=start.max(index) {
                if let Some(path) = self.row(row).map(|entry| entry.path.clone()) {
                    self.selection.insert(path);
                }
            }
        } else {
            self.anchor = Some(path.clone());
            if !toggle || !self.selection.remove(&path) {
                self.selection.insert(path.clone());
            }
        }
        self.cursor = Some(path);
    }
    fn select_all(&mut self) {
        self.selection = self
            .rows
            .iter()
            .filter_map(|index| self.entries.get(*index))
            .map(|entry| entry.path.clone())
            .collect();
    }
    fn restore_unchanged(&mut self, previous: Vec<Entry>) {
        if previous.is_empty() || self.cursor.is_some() || !self.selection.is_empty() {
            return;
        }
        let previous: std::collections::HashMap<_, _> =
            previous.iter().map(|entry| (&entry.path, entry)).collect();
        self.selection.extend(
            self.rows
                .iter()
                .filter_map(|index| self.entries.get(*index))
                .filter(|entry| previous.get(&entry.path) == Some(entry))
                .map(|entry| entry.path.clone()),
        );
    }
    fn selected(&self) -> Vec<Entry> {
        if self.selection.is_empty() {
            return Vec::new();
        }
        self.rows
            .iter()
            .filter_map(|index| self.entries.get(*index))
            .filter(|entry| self.selection.contains(&entry.path))
            .cloned()
            .collect()
    }
}

struct Pane {
    endpoint: Endpoint,
    folder: PathBuf,
    back: Vec<PathBuf>,
    forward: Vec<PathBuf>,
    listing: Listing,
    columns: Columns,
    scroll: UniformListScrollHandle,
    edge_scroll: Option<Task<()>>,
    origin: Option<search::Position>,
    generation: u64,
    loading: Option<Task<()>>,
    error: Option<String>,
    snapshot: Option<String>,
    filter: Entity<Editor>,
    filtering: bool,
    address: Entity<Editor>,
    editing: bool,
}

impl Pane {
    fn new(endpoint: Endpoint, folder: PathBuf, window: &mut Window, cx: &mut App) -> Self {
        Self {
            endpoint,
            folder,
            back: Vec::new(),
            forward: Vec::new(),
            listing: Listing::default(),
            columns: Columns::default(),
            edge_scroll: None,
            origin: None,
            generation: 0,
            loading: None,
            error: None,
            snapshot: None,
            scroll: UniformListScrollHandle::new(),
            filter: field("", t("Filter this folder"), window, cx),
            filtering: false,
            address: field("", t("Absolute path"), window, cx),
            editing: false,
        }
    }
    fn ready(&self) -> bool {
        self.endpoint.active()
            && self.error.is_none()
            && self.loading.is_none()
            && self.snapshot.is_some()
    }
    fn change(&mut self, folder: PathBuf, history: bool) {
        self.origin = None;
        self.edge_scroll = None;
        if self.folder != folder {
            if history {
                self.back.push(self.folder.clone());
                self.forward.clear();
            }
            self.folder = folder;
            self.listing.deselect();
            self.scroll.scroll_to_item(0, ScrollStrategy::Top);
        }
        self.editing = false;
    }
    fn reset_filter(&mut self, window: &mut Window, cx: &mut App) {
        if self.filtering || !self.listing.filter.is_empty() {
            self.filtering = false;
            self.listing.filter.clear();
            self.filter
                .update(cx, |editor, cx| editor.set_text("", window, cx));
        }
    }
    fn disconnected(&mut self) {
        self.generation += 1;
        self.loading = None;
        self.edge_scroll = None;
        self.origin = None;
        self.editing = false;
    }
}

fn field(text: &str, placeholder: &str, window: &mut Window, cx: &mut App) -> Entity<Editor> {
    cx.new(|cx| {
        let mut editor = Editor::single_line(window, cx);
        editor.set_should_serialize(false, cx);
        editor.set_show_edit_predictions(Some(false), window, cx);
        editor.set_placeholder_text(placeholder, window, cx);
        editor.set_text(text.to_owned(), window, cx);
        editor
    })
}

fn escaped(text: &str) -> String {
    let mut result = String::new();
    for character in text.chars() {
        if character.is_control()
            || matches!(character,'\u{061c}'|'\u{200e}'|'\u{200f}'|'\u{2028}'..='\u{202e}'|'\u{2066}'..='\u{2069}')
        {
            result.extend(character.escape_default());
        } else {
            result.push(character);
        }
    }
    result
}

fn display(path: &Path) -> String {
    match path.to_str() {
        Some(text) => escaped(text),
        None => format!("{:?}", path.as_os_str()),
    }
}

fn endpoint_path(endpoint: &Endpoint, path: &Path) -> Option<String> {
    let text = path.to_str()?;
    Some(if cfg!(windows) && !endpoint.is_local() {
        text.replace('\\', "/")
    } else {
        text.to_owned()
    })
}

fn display_path(endpoint: &Endpoint, path: &Path) -> String {
    endpoint_path(endpoint, path)
        .map(|text| escaped(&text))
        .unwrap_or_else(|| display(path))
}

fn production(panel: &WeakEntity<ServerPanel>, endpoint: &Endpoint, cx: &App) -> bool {
    panel.upgrade().is_some_and(|panel| {
        panel
            .read(cx)
            .links
            .values()
            .any(|link| link.endpoint.id() == endpoint.id() && link.host.production)
    })
}

fn basename(path: &Path) -> String {
    display(path.file_name().map(Path::new).unwrap_or(path))
}

fn machine(endpoint: &Endpoint) -> String {
    if endpoint.is_local() {
        t("This computer").into()
    } else {
        escaped(endpoint.label())
    }
}

fn message(error: &anyhow::Error) -> String {
    escaped(t(&error.to_string()))
}

fn child_path(parent: &Path, name: &str) -> Result<PathBuf> {
    ensure!(
        !name.is_empty()
            && !matches!(name, "." | "..")
            && !name.contains(['/', '\\', '\0'])
            && Path::new(name).file_name().is_some_and(|file| file == name),
        t("Enter a single file or folder name.")
    );
    Ok(parent.join(name))
}

fn absolute(endpoint: &Endpoint, text: &str) -> Result<PathBuf> {
    let path = PathBuf::from(text);
    ensure!(
        (if endpoint.is_local() {
            path.is_absolute()
        } else {
            text.starts_with('/')
                && !text.contains("//")
                && !text.split('/').any(|component| component == ".")
                && !(cfg!(windows) && text.contains(['\\', ':']))
        }) && !text.contains('\0')
            && !path
                .components()
                .any(|component| matches!(component, std::path::Component::ParentDir)),
        t("Enter an absolute path without parent references.")
    );
    Ok(path)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Operation {
    Folder,
    File,
    Rename,
    Move,
    Delete,
    Properties,
}

impl Operation {
    fn title(self) -> &'static str {
        match self {
            Self::Folder => t("New folder"),
            Self::File => t("New file"),
            Self::Rename => t("Rename"),
            Self::Move => t("Move to folder"),
            Self::Delete => t("Delete permanently"),
            Self::Properties => t("File properties"),
        }
    }
}

struct Form {
    side: Side,
    operation: Operation,
    generation: u64,
    items: Vec<Entry>,
    input: Option<Entity<Editor>>,
    mode: Option<u32>,
    error: Option<String>,
}

enum Edit {
    Create { path: PathBuf, directory: bool },
    Rename { source: Entry, path: PathBuf },
    Delete(Entry),
    Permissions { source: Entry, mode: u32 },
}

impl Edit {
    fn path(&self) -> &Path {
        match self {
            Self::Create { path, .. } | Self::Rename { path, .. } => path,
            Self::Permissions { source, .. } | Self::Delete(source) => &source.path,
        }
    }
    async fn apply(&self, endpoint: &Endpoint) -> Result<()> {
        match self {
            Self::Create { path, directory } => {
                return if *directory {
                    endpoint.mkdir(path).await
                } else {
                    endpoint.open_write(path, false).await?.close().await
                };
            }
            Self::Rename { source, .. }
            | Self::Delete(source)
            | Self::Permissions { source, .. } => {
                ensure!(
                    endpoint.stat(&source.path).await?.as_ref() == Some(source),
                    t("The item changed. Refresh the folder and try again.")
                );
            }
        }
        match self {
            Self::Rename { source, path } => endpoint.rename(&source.path, path, false).await,
            Self::Delete(source) => {
                endpoint
                    .remove(&source.path, source.kind == Kind::Directory)
                    .await
            }
            Self::Permissions { source, mode } => endpoint.chmod(&source.path, *mode).await,
            Self::Create { .. } => Ok(()),
        }
    }
}

impl Form {
    fn edits(&self, pane: &Pane, cx: &App) -> Result<Vec<Edit>> {
        ensure!(
            pane.ready() && pane.generation == self.generation,
            t("The folder changed. Review the selection again.")
        );
        let input = self
            .input
            .as_ref()
            .map(|editor| editor.read(cx).text(cx))
            .unwrap_or_default();
        let source = || {
            self.items
                .first()
                .cloned()
                .ok_or_else(|| anyhow!(t("Select a file or folder.")))
        };
        Ok(match self.operation {
            Operation::Folder | Operation::File => vec![Edit::Create {
                path: child_path(&pane.folder, &input)?,
                directory: self.operation == Operation::Folder,
            }],
            Operation::Rename => vec![Edit::Rename {
                source: source()?,
                path: child_path(&pane.folder, &input)?,
            }],
            Operation::Move => {
                let target = absolute(&pane.endpoint, &input)?;
                self.items
                    .iter()
                    .map(|source| {
                        let name = source
                            .path
                            .file_name()
                            .ok_or_else(|| anyhow!(t("Invalid file name")))?;
                        Ok(Edit::Rename {
                            source: source.clone(),
                            path: target.join(name),
                        })
                    })
                    .collect::<Result<_>>()?
            }
            Operation::Delete => self.items.iter().cloned().map(Edit::Delete).collect(),
            Operation::Properties => {
                let source = source()?;
                let mode = self
                    .mode
                    .filter(|_| matches!(source.kind, Kind::File | Kind::Directory))
                    .ok_or_else(|| anyhow!(t("Permissions unavailable")))?;
                ensure!(
                    mode <= 0o777 && source.mode.is_some_and(|original| original & 0o7000 == 0),
                    t("Special permissions cannot be changed here.")
                );
                vec![Edit::Permissions { source, mode }]
            }
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Default)]
enum Layout {
    Narrow,
    #[default]
    Split,
    Wide,
    Detailed,
}

impl Layout {
    fn for_width(width: Pixels) -> Self {
        if width < px(680.) {
            Self::Narrow
        } else if width < px(910.) {
            Self::Split
        } else if width < px(1170.) {
            Self::Wide
        } else {
            Self::Detailed
        }
    }
}

struct FileBrowser {
    left: Pane,
    right: Pane,
    active: Side,
    layout: Layout,
    width: Pixels,
    swapped: bool,
    single: bool,
    split: f32,
    panel: WeakEntity<ServerPanel>,
    queue: Entity<Queue>,
    revision: u64,
    focus: FocusHandle,
    form: Option<Form>,
    search: Option<search::Search>,
    pair_job: Option<Task<()>>,
    working: bool,
    notice: Option<(String, Color)>,
    _subscriptions: Vec<Subscription>,
}

impl FileBrowser {
    fn new(
        panel: Entity<ServerPanel>,
        remote: Endpoint,
        start: Option<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let queue = panel.read(cx).queue.clone();
        let left = Pane::new(
            Endpoint::local(),
            panel.read(cx).initial_local(cx),
            window,
            cx,
        );
        let folder = start.unwrap_or_else(|| remote.home().to_owned());
        let right = Pane::new(remote, folder, window, cx);
        let mut subscriptions = vec![
            cx.observe(&queue, |this, queue, cx| {
                let revision = queue.read(cx).revision();
                if revision != this.revision {
                    this.revision = revision;
                    for side in Side::ALL {
                        this.refresh(side, false, cx);
                    }
                }
                cx.notify();
            }),
            cx.subscribe(&queue, |this, _, event: &Locate, cx| {
                if event.view != cx.entity_id() {
                    return;
                }
                if let Some(side) = Side::ALL
                    .into_iter()
                    .find(|side| this.pane(*side).endpoint.id() == event.id)
                {
                    this.active = side;
                    this.navigate(side, event.folder.clone(), cx);
                } else {
                    this.notice = Some((
                        t("Open the destination server to locate this transfer.").into(),
                        Color::Warning,
                    ));
                    cx.notify();
                }
            }),
            cx.observe(&panel, |this, panel, cx| {
                let endpoints = panel.read(cx).endpoints();
                for side in Side::ALL {
                    if !this.pane(side).endpoint.active() {
                        this.invalidate_search(side);
                        let pane = this.pane_mut(side);
                        pane.disconnected();
                        if let Some(endpoint) = endpoints.iter().find(|endpoint| {
                            endpoint.active() && endpoint.id() == pane.endpoint.id()
                        }) {
                            pane.endpoint = endpoint.clone();
                            this.refresh(side, false, cx);
                        }
                    }
                }
                cx.notify();
            }),
        ];
        for (side, pane) in [(Side::Left, &left), (Side::Right, &right)] {
            subscriptions.push(cx.subscribe(
                &pane.filter,
                move |this, editor, event: &EditorEvent, cx| {
                    if matches!(event, EditorEvent::Edited { .. }) {
                        let pane = this.pane_mut(side);
                        pane.listing.filter = editor.read(cx).text(cx).to_lowercase();
                        pane.listing.refilter();
                        pane.scroll.scroll_to_item(0, ScrollStrategy::Top);
                        cx.notify();
                    }
                },
            ));
        }
        let mut browser = Self {
            left,
            right,
            active: Side::Right,
            layout: Layout::for_width(window.viewport_size().width),
            width: window.viewport_size().width,
            swapped: false,
            single: false,
            split: 0.5,
            panel: panel.downgrade(),
            revision: queue.read(cx).revision(),
            queue,
            focus: cx.focus_handle(),
            form: None,
            search: None,
            pair_job: None,
            working: false,
            notice: None,
            _subscriptions: subscriptions,
        };
        for side in Side::ALL {
            browser.refresh(side, true, cx);
        }
        browser
    }

    fn pane(&self, side: Side) -> &Pane {
        match side {
            Side::Left => &self.left,
            Side::Right => &self.right,
        }
    }
    fn pane_mut(&mut self, side: Side) -> &mut Pane {
        match side {
            Side::Left => &mut self.left,
            Side::Right => &mut self.right,
        }
    }
    fn switch(
        &mut self,
        side: Side,
        endpoint: Endpoint,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let pane = self.pane_mut(side);
        if pane.endpoint.id() == endpoint.id() && pane.endpoint.active() {
            return;
        }
        pane.back.clear();
        pane.forward.clear();
        pane.listing.deselect();
        pane.reset_filter(window, cx);
        pane.change(endpoint.home().to_owned(), false);
        pane.endpoint = endpoint;
        self.active = side;
        self.refresh(side, true, cx);
        cx.emit(());
    }
    fn navigate(&mut self, side: Side, path: PathBuf, cx: &mut Context<Self>) {
        if !self.pane(side).endpoint.active() {
            return;
        }
        self.pane_mut(side).change(path, true);
        self.refresh(side, false, cx);
        cx.emit(());
    }
    fn history(&mut self, side: Side, back: bool, cx: &mut Context<Self>) {
        let pane = self.pane_mut(side);
        if !pane.endpoint.active() {
            return;
        }
        let (source, destination) = if back {
            (&mut pane.back, &mut pane.forward)
        } else {
            (&mut pane.forward, &mut pane.back)
        };
        if let Some(path) = source.pop() {
            destination.push(pane.folder.clone());
            pane.change(path, false);
            self.refresh(side, false, cx);
            cx.emit(());
        }
    }
    fn invalidate_search(&mut self, side: Side) {
        if self
            .search
            .as_ref()
            .is_some_and(|search| search.side == side)
        {
            self.search = None;
            self.notice = Some((
                t("The folder changed. Search again.").into(),
                Color::Warning,
            ));
        }
    }
    fn refresh(&mut self, side: Side, fallback: bool, cx: &mut Context<Self>) {
        self.refresh_to(side, fallback, None, cx)
    }
    fn refresh_to(
        &mut self,
        side: Side,
        fallback: bool,
        reveal: Option<PathBuf>,
        cx: &mut Context<Self>,
    ) {
        self.refresh_position(side, fallback, reveal, None, cx);
    }

    fn refresh_position(
        &mut self,
        side: Side,
        fallback: bool,
        reveal: Option<PathBuf>,
        position: Option<search::Position>,
        cx: &mut Context<Self>,
    ) {
        self.invalidate_search(side);
        let pane = self.pane_mut(side);
        if !pane.endpoint.active() {
            return;
        }
        pane.generation += 1;
        let generation = pane.generation;
        let folder = pane.folder.clone();
        let endpoint = pane.endpoint.clone();
        let previous = pane.listing.selected();
        pane.listing.clear();
        pane.snapshot = None;
        pane.error = None;
        let (sender, receiver) = async_channel::unbounded();
        let task = Tokio::spawn_result(cx, async move {
            let mut remaining = 250_000usize;
            let mut limited = false;
            endpoint
                .list_batches(&folder, |entries| {
                    if entries.len() > remaining {
                        limited = true;
                        return false;
                    }
                    remaining -= entries.len();
                    sender.try_send(entries).is_ok()
                })
                .await?;
            ensure!(
                !limited,
                t("Folder exceeds 250,000 entries. Partial listing is read-only.")
            );
            Ok(())
        });
        pane.loading = Some(cx.spawn(async move |this, cx| {
            while let Ok(mut entries) = receiver.recv().await {
                while entries.len() < 2048
                    && let Ok(batch) = receiver.try_recv()
                {
                    entries.extend(batch);
                }
                if !this
                    .update(cx, |this, cx| {
                        let pane = this.pane_mut(side);
                        if generation != pane.generation {
                            return false;
                        }
                        pane.listing.append(entries);
                        cx.notify();
                        true
                    })
                    .unwrap_or(false)
                {
                    return;
                }
            }
            let result = task.await;
            this.update(cx, |this, cx| {
                let pane = this.pane_mut(side);
                if generation != pane.generation {
                    return;
                }
                pane.loading = None;
                pane.listing.sort_rows();
                match result {
                    Ok(()) => {
                        pane.snapshot = Some(chrono::Local::now().format("%H:%M:%S").to_string());
                        if let Some(path) = reveal {
                            if let Some(index) = pane.listing.index_of(&path) {
                                pane.listing.select(index, false, false);
                                pane.scroll.scroll_to_item(index, ScrollStrategy::Center);
                            } else {
                                this.notice = Some((
                                    t("The search result is no longer in this folder.").into(),
                                    Color::Warning,
                                ));
                            }
                        } else if let Some(position) = position {
                            position.restore(pane);
                        } else {
                            pane.listing.restore_unchanged(previous);
                        }
                    }
                    Err(error)
                        if fallback
                            && pane.endpoint.active()
                            && pane.folder != pane.endpoint.home() =>
                    {
                        let notice = format!(
                            "{} · {} · {}",
                            display(&pane.folder),
                            message(&error),
                            t("Opening the home folder.")
                        );
                        pane.change(pane.endpoint.home().to_owned(), false);
                        this.notice = Some((notice, Color::Warning));
                        this.refresh(side, false, cx);
                        cx.emit(());
                    }
                    Err(error) => pane.error = Some(message(&error)),
                }
                cx.notify();
            })
            .log_err();
        }));
        cx.notify();
    }

    fn open_entry(
        &mut self,
        side: Side,
        entry: Entry,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let pane = self.pane(side);
        if !pane.endpoint.active() {
            return;
        }
        match entry.kind {
            Kind::Directory => self.navigate(side, entry.path, cx),
            Kind::File => document::open(
                self.panel.clone(),
                cx.weak_entity(),
                pane.endpoint.clone(),
                entry,
                window,
                cx,
            ),
            _ => self.form(side, Operation::Properties, window, cx),
        }
    }

    fn form(
        &mut self,
        side: Side,
        operation: Operation,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let pane = self.pane(side);
        if self.working || !pane.ready() {
            return;
        }
        let items = if matches!(operation, Operation::File | Operation::Folder) {
            Vec::new()
        } else {
            pane.listing.selected()
        };
        let first = items.first();
        let mode = first.and_then(|item| item.mode).map(|mode| mode & 0o777);
        let input = match operation {
            Operation::Rename => Some(field(
                first
                    .and_then(|item| item.path.file_name()?.to_str())
                    .unwrap_or_default(),
                t("Name"),
                window,
                cx,
            )),
            Operation::Move => Some(field(
                &endpoint_path(&pane.endpoint, &pane.folder).unwrap_or_default(),
                t("Absolute path"),
                window,
                cx,
            )),
            Operation::File | Operation::Folder => Some(field("", t("Name"), window, cx)),
            _ => None,
        };
        if let Some(input) = &input {
            input.update(cx, |editor, cx| {
                editor.select_all(&editor::actions::SelectAll, window, cx)
            });
            window.focus(&input.focus_handle(cx), cx);
        } else {
            window.focus(&self.focus, cx);
        }
        self.form = Some(Form {
            side,
            operation,
            generation: pane.generation,
            items,
            input,
            mode,
            error: None,
        });
        cx.notify();
    }

    fn apply(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(form) = self.form.as_ref() else {
            return;
        };
        let pane = self.pane(form.side);
        let edits = match form.edits(pane, cx) {
            Ok(edits) => edits,
            Err(error) => {
                if let Some(form) = self.form.as_mut() {
                    form.error = Some(message(&error));
                }
                cx.notify();
                return;
            }
        };
        let endpoint = pane.endpoint.clone();
        let id = endpoint.id().to_owned();
        let title = machine(&endpoint);
        let total = edits.len();
        self.form = None;
        self.working = true;
        self.notice = None;
        window.focus(&self.focus, cx);
        cx.notify();
        let task = Tokio::spawn(cx, async move {
            for (index, edit) in edits.into_iter().enumerate() {
                if let Err(error) = edit.apply(&endpoint).await {
                    return Err((index, display(edit.path()), error));
                }
            }
            Ok(())
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                this.working = false;
                this.notice = Some(match result {
                    Ok(Ok(())) => (
                        format!("{} · {} {total}", title, t("Completed")),
                        Color::Success,
                    ),
                    Ok(Err((count, path, error))) => (
                        format!(
                            "{title} · {count}/{total} · {path} · {} · {}",
                            message(&error),
                            t("Check the destination before retrying.")
                        ),
                        Color::Error,
                    ),
                    Err(_) => (
                        t("Outcome unknown. Check the destination before retrying.").into(),
                        Color::Error,
                    ),
                });
                this.refresh_endpoint(&id, cx);
                cx.notify();
            })
            .log_err();
        })
        .detach();
    }

    fn refresh_endpoint(&mut self, id: &str, cx: &mut Context<Self>) {
        for side in Side::ALL {
            if self.pane(side).endpoint.id() == id {
                self.refresh(side, false, cx);
            }
        }
    }

    fn transfer(
        &self,
        source: Endpoint,
        items: Vec<Entry>,
        target: Side,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let pane = self.pane(target);
        if !source.active() || items.is_empty() || !pane.ready() {
            return;
        }
        self.queue.update(cx, |queue, cx| {
            queue.submit(
                source,
                items,
                pane.endpoint.clone(),
                pane.folder.clone(),
                window,
                cx,
            )
        });
    }

    fn preview_sync(&mut self, side: Side, source_folder: PathBuf, cx: &mut Context<Self>) {
        use server_core::transfer::{Conflict, Options};
        let source = self.pane(side).endpoint.clone();
        let generations = (self.left.generation, self.right.generation);
        let task = Tokio::spawn_result(cx, async move {
            let root = source
                .stat(&source_folder)
                .await?
                .filter(|entry| entry.kind == Kind::Directory)
                .ok_or_else(|| anyhow!(t("The folder changed. Review the selection again.")))?;
            Ok((source, root))
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                let target = this.pane(side.other());
                if generations != (this.left.generation, this.right.generation)
                    || !target.ready()
                    || !this.pane(side).ready()
                {
                    this.notice = Some((
                        t("The folder changed. Review the selection again.").into(),
                        Color::Warning,
                    ));
                } else {
                    match result {
                        Ok((source, root)) => this.queue.update(cx, |queue, cx| {
                            queue.submit_with_options(
                                source,
                                vec![root],
                                target.endpoint.clone(),
                                target.folder.clone(),
                                Options {
                                    compare: true,
                                    contents_only: true,
                                    conflict: Conflict::Replace,
                                    ..Options::default()
                                },
                                cx,
                            )
                        }),
                        Err(error) => this.notice = Some((message(&error), Color::Error)),
                    }
                }
                cx.notify();
            })
            .log_err();
        })
        .detach();
    }

    fn project_drop(
        &mut self,
        side: Side,
        selection: &DraggedSelection,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(workspace) = self
            .panel
            .upgrade()
            .and_then(|panel| panel.read(cx).workspace.upgrade())
        else {
            return;
        };
        let project = workspace.read(cx).project().read(cx);
        let paths = selection
            .items()
            .map(|entry| {
                let path = project.path_for_entry(entry.entry_id, cx)?;
                if !project.is_local() || path.worktree_id != entry.worktree_id {
                    return None;
                }
                project.absolute_path(&path, cx)
            })
            .collect::<Option<Vec<_>>>();
        if let Some(paths) = paths {
            self.external_drop(side, paths, window, cx);
        } else {
            self.notice = Some((
                t("Only files from a local project can be dropped here.").into(),
                Color::Warning,
            ));
            cx.notify();
        }
    }

    fn external_drop(
        &mut self,
        side: Side,
        paths: Vec<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let pane = self.pane(side);
        if !pane.ready() || paths.is_empty() {
            return;
        }
        let destination = pane.endpoint.clone();
        let generation = pane.generation;
        let folder = pane.folder.clone();
        let queue = self.queue.clone();
        let task = Tokio::spawn_result(cx, async move {
            let source = Endpoint::local();
            let mut entries = Vec::new();
            for path in paths {
                entries.push(
                    source
                        .stat(&path)
                        .await?
                        .ok_or_else(|| anyhow!(t("A dropped file is missing.")))?,
                );
            }
            Ok((source, entries))
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            this.update_in(cx, |this, window, cx| match result {
                _ if this.pane(side).generation != generation || !this.pane(side).ready() => {
                    this.notice = Some((
                        t("The folder changed. Review the selection again.").into(),
                        Color::Warning,
                    ));
                    cx.notify();
                }
                Ok((source, entries)) => queue.update(cx, |queue, cx| {
                    queue.submit(source, entries, destination, folder, window, cx)
                }),
                Err(error) => {
                    this.notice = Some((message(&error), Color::Error));
                    cx.notify();
                }
            })
            .log_err();
        })
        .detach();
    }
}

impl EventEmitter<()> for FileBrowser {}
impl Focusable for FileBrowser {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}
impl Item for FileBrowser {
    type Event = ();
    fn to_item_events(_: &(), emit: &mut dyn FnMut(ItemEvent)) {
        emit(ItemEvent::UpdateTab)
    }
    fn tab_content_text(&self, _: usize, _: &App) -> SharedString {
        let pane = if self.right.endpoint.is_local() {
            &self.left
        } else {
            &self.right
        };
        format!("{} · {}", basename(&pane.folder), machine(&pane.endpoint)).into()
    }
    fn tab_tooltip_text(&self, _: &App) -> Option<SharedString> {
        let paths = Side::ALL.map(|side| {
            let pane = self.pane(side);
            format!(
                "{} · {}",
                machine(&pane.endpoint),
                display_path(&pane.endpoint, &pane.folder)
            )
        });
        Some(paths.join("\n").into())
    }
    fn tab_icon(&self, _: &Window, _: &App) -> Option<Icon> {
        Some(Icon::new(IconName::FolderShare))
    }
    fn show_toolbar(&self) -> bool {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(name: &str, kind: Kind, size: u64) -> Entry {
        Entry {
            path: Path::new("/root").join(name),
            kind,
            size,
            modified: None,
            mode: None,
            uid: None,
            gid: None,
        }
    }

    #[test]
    fn selection_tracks_raw_paths_across_batches_sort_and_filter() {
        let mut listing = Listing::default();
        listing.append(vec![
            entry("z", Kind::File, 1),
            entry(".secret", Kind::File, 4),
        ]);
        assert_eq!(listing.rows.len(), 1);
        listing.select(0, false, false);
        listing.append(vec![
            entry("A", Kind::File, 3),
            entry("docs", Kind::Directory, 2),
        ]);
        listing.sort_rows();
        assert_eq!(listing.selected(), vec![entry("z", Kind::File, 1)]);
        listing.select(0, false, true);
        assert_eq!(listing.selection.len(), 3);
        listing.select(1, true, false);
        assert_eq!(listing.selection.len(), 2);
        listing.sort = Some((Column::Size, true));
        listing.sort_rows();
        assert_eq!(
            listing.selected(),
            vec![entry("docs", Kind::Directory, 2), entry("z", Kind::File, 1)]
        );
        listing.filter = "a".into();
        listing.refilter();
        assert_eq!(listing.row(0), Some(&entry("A", Kind::File, 3)));
        assert!(listing.selection.is_empty());
        listing.hidden = true;
        listing.filter.clear();
        listing.refilter();
        listing.select_all();
        assert_eq!(listing.selection.len(), 4);
    }

    #[test]
    fn refresh_reselects_only_unchanged_entries() {
        let mut listing = Listing::default();
        listing.append(vec![
            entry("stable", Kind::File, 1),
            entry("changed", Kind::File, 2),
            entry("removed", Kind::File, 3),
        ]);
        listing.select_all();
        let previous = listing.selected();
        listing.clear();
        listing.append(vec![
            entry("changed", Kind::File, 4),
            entry("stable", Kind::File, 1),
        ]);
        listing.restore_unchanged(previous);
        assert_eq!(listing.selected(), vec![entry("stable", Kind::File, 1)]);
    }

    #[test]
    fn large_listing_exposes_first_batch_and_keeps_cursor_identity() {
        let mut listing = Listing::default();
        let files = |start: usize| {
            (start..start + 100)
                .map(|i| entry(&format!("{i:06}"), Kind::File, i as u64))
                .collect()
        };
        listing.append(files(0));
        assert_eq!(listing.row(99).map(|entry| entry.size), Some(99));
        listing.select(10, false, false);
        for batch in 1..1000 {
            listing.append(files(batch * 100));
        }
        listing.sort = Some((Column::Size, true));
        listing.sort_rows();
        assert_eq!(listing.rows.len(), 100_000);
        assert_eq!(
            listing
                .cursor
                .as_deref()
                .and_then(|path| listing.index_of(path)),
            Some(99_989)
        );
        assert_eq!(listing.selected(), vec![entry("000010", Kind::File, 10)]);
    }

    #[test]
    fn no_path_traversal_or_control_characters_in_confirmation_labels() {
        let folder = Path::new("/root");
        for name in ["", ".", "..", "/tmp", "../escape", "a/b", "a\\b", "x\0"] {
            assert!(child_path(folder, name).is_err());
        }
        assert_eq!(
            child_path(folder, "中文 ' $*").expect("literal file name"),
            folder.join("中文 ' $*")
        );
        assert!(absolute(&Endpoint::local(), "relative").is_err());
        assert!(absolute(&Endpoint::local(), "/root/../other").is_err());
        assert_eq!(
            display(Path::new("line\n\u{202e}name")),
            "line\\n\\u{202e}name"
        );
        assert!(Layout::for_width(px(320.)) == Layout::Narrow);
        assert!(Layout::for_width(px(980.)) == Layout::Wide);
    }

    #[cfg(unix)]
    #[test]
    fn non_utf8_filenames_are_not_identified_by_lossy_display_text() {
        use std::os::unix::ffi::OsStringExt as _;
        let mut listing = Listing::default();
        let first = Entry {
            path: std::ffi::OsString::from_vec(vec![b'a', 0xfe]).into(),
            ..entry("", Kind::File, 0)
        };
        let second = Entry {
            path: std::ffi::OsString::from_vec(vec![b'a', 0xff]).into(),
            ..entry("", Kind::File, 0)
        };
        assert_ne!(display(&first.path), display(&second.path));
        listing.append(vec![first, second.clone()]);
        listing.select(1, false, false);
        assert_eq!(listing.selected(), vec![second]);
    }

    #[tokio::test]
    async fn reject_changed_items_and_preserve_existing_targets() -> Result<()> {
        let root = tempfile::tempdir()?;
        let root_path = root.path().canonicalize()?;
        let path = root_path.join("before.txt");
        let target = root_path.join("existing.txt");
        let endpoint = Endpoint::local();
        Edit::Create {
            path: path.clone(),
            directory: false,
        }
        .apply(&endpoint)
        .await?;
        let source = endpoint
            .stat(&path)
            .await?
            .ok_or_else(|| anyhow!("missing fixture"))?;
        std::fs::write(&target, b"existing")?;
        assert!(
            Edit::Rename {
                source: source.clone(),
                path: target.clone()
            }
            .apply(&endpoint)
            .await
            .is_err()
        );
        std::fs::write(&path, b"changed")?;
        assert!(Edit::Delete(source.clone()).apply(&endpoint).await.is_err());
        assert!(
            Edit::Permissions {
                source,
                mode: 0o600
            }
            .apply(&endpoint)
            .await
            .is_err()
        );
        assert_eq!(std::fs::read(&target)?, b"existing");
        assert_eq!(std::fs::read(&path)?, b"changed");
        Ok(())
    }
}
