use super::*;

impl Editor {
    pub fn toggle_markdown_block_quote(
        &mut self,
        _: &ToggleBlockQuote,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.manipulate_mutable_lines_in_markdown(window, cx, |lines| {
            let all_lines_quoted = lines.iter().all(|line| line.starts_with('>'));

            for line in lines.iter_mut() {
                let stripped_line = match line.strip_prefix("> ").or_else(|| line.strip_prefix('>'))
                {
                    Some(rest) => rest.to_string(),
                    None => line.to_string(),
                };

                *line = if all_lines_quoted {
                    Cow::Owned(stripped_line)
                } else if stripped_line.trim().is_empty() {
                    Cow::Borrowed(">")
                } else {
                    Cow::Owned(format!("> {stripped_line}"))
                };
            }
        });
    }

    fn manipulate_mutable_lines_in_markdown<Fn>(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
        callback: Fn,
    ) where
        Fn: FnMut(&mut Vec<Cow<'_, str>>),
    {
        if !self.is_in_markdown_language(cx) {
            return;
        }

        self.manipulate_mutable_lines(window, cx, callback);
    }

    fn is_in_markdown_language(&self, cx: &mut App) -> bool {
        let snapshot = self.buffer.read(cx).snapshot(cx);
        let head = self
            .selections
            .newest::<MultiBufferOffset>(&self.display_snapshot(cx))
            .head();
        snapshot
            .language_at(head)
            .is_some_and(|language| language.name() == "Markdown")
    }
}

pub(super) struct SlashMenu {
    start: Anchor,
    selected: usize,
    scroll: ScrollHandle,
    transaction: Option<SlashTransaction>,
}

pub(super) struct SlashTransaction {
    id: TransactionId,
    edit_count: usize,
}

#[derive(Clone, Copy)]
enum MarkdownFormat {
    Inline(&'static str, &'static str),
    Lines(&'static str),
    Snippet(&'static str),
    Image,
}

pub(super) struct WritingCommand {
    name: &'static str,
    hint: &'static str,
    aliases: &'static str,
    format: MarkdownFormat,
}

const fn command(
    name: &'static str,
    hint: &'static str,
    aliases: &'static str,
    format: MarkdownFormat,
) -> WritingCommand {
    WritingCommand {
        name,
        hint,
        aliases,
        format,
    }
}

use MarkdownFormat::{Inline, Lines, Snippet as Template};

const WRITING_COMMANDS: &[WritingCommand] = &[
    command("Bold", "B", "strong jiacu jc 加粗", Inline("**", "**")),
    command("Italic", "I", "emphasis xieti xt 斜体", Inline("*", "*")),
    command(
        "Strikethrough",
        "S̶",
        "delete shanchuxian scx 删除线",
        Inline("~~", "~~"),
    ),
    command(
        "Inline Code",
        "</>",
        "monospace hangneidaima dm 行内代码",
        Inline("`", "`"),
    ),
    command(
        "Link",
        "↗",
        "url href lianjie lj 链接",
        Inline("[", "](url)"),
    ),
    command(
        "Underline",
        "U̲",
        "xiahuaxian xhx 下划线",
        Inline("<u>", "</u>"),
    ),
    command(
        "Highlight",
        "A̲",
        "mark gaoliang gl 高亮",
        Inline("==", "=="),
    ),
    command("Superscript", "x²", "shangbiao sb 上标", Inline("^", "^")),
    command("Subscript", "x₂", "xiabiao xb 下标", Inline("~", "~")),
    command(
        "Inline Math",
        "ƒ",
        "latex equation gongshi 公式",
        Inline("$", "$"),
    ),
    command("Heading 1", "H1", "title biaoti bt 标题", Lines("# ")),
    command("Heading 2", "H2", "subtitle biaoti bt 标题", Lines("## ")),
    command("Heading 3", "H3", "biaoti bt 标题", Lines("### ")),
    command("Heading 4", "H4", "biaoti bt 标题", Lines("#### ")),
    command("Heading 5", "H5", "biaoti bt 标题", Lines("##### ")),
    command("Heading 6", "H6", "biaoti bt 标题", Lines("###### ")),
    command(
        "Paragraph",
        "¶",
        "text zhengwen duanluo zw dl 正文 段落",
        Lines(""),
    ),
    command(
        "Bullet List",
        "•",
        "unordered wuxuliebiao liebiao lb 无序列表",
        Lines("- "),
    ),
    command(
        "Numbered List",
        "1.",
        "ordered youxuliebiao liebiao lb 有序列表",
        Lines("1. "),
    ),
    command(
        "Task List",
        "☐",
        "checkbox todo checklist renwu daiban qingdan rw db 任务 清单",
        Lines("- [ ] "),
    ),
    command(
        "Block Quote",
        "❝",
        "blockquote yinyong yy 引用",
        Lines("> "),
    ),
    command(
        "Table",
        "▦",
        "grid biaoge 表格",
        Template("| ${1:Column} | ${2:Column} |\n| --- | --- |\n| $3 | $4 |$0"),
    ),
    command(
        "Code Block",
        "{}",
        "fence daimakuai daima dmk 代码块",
        Template("```$1\n$2\n```$0"),
    ),
    command("Image", "▣", "picture tupian 图片", MarkdownFormat::Image),
    command(
        "Divider",
        "―",
        "rule separator fengexian fgx 分隔线",
        Template("---\n$0"),
    ),
    command(
        "Math Block",
        "ƒ",
        "latex equation gongshi shuxue gs 公式 数学",
        Template("\\$\\$\n$1\n\\$\\$$0"),
    ),
    command(
        "Mermaid Diagram",
        "◇",
        "flowchart tubiao liuchengtu lct 图表 流程图",
        Template("```mermaid\nflowchart LR\n    ${1:A} --> ${2:B}\n```$0"),
    ),
    command(
        "Callout",
        "!",
        "alert note tishi jinggao ts 提示 警告",
        Template("> [!${1|NOTE,TIP,IMPORTANT,WARNING,CAUTION|}]\n> $2$0"),
    ),
    command(
        "Sequence Diagram",
        "◇",
        "mermaid shixutu 时序图",
        Template("```mermaid\nsequenceDiagram\n    ${1:Client}->>${2:Server}: ${3:Request}\n```$0"),
    ),
    command(
        "Class Diagram",
        "◇",
        "mermaid uml leitu 类图",
        Template("```mermaid\nclassDiagram\n    class ${1:Document}\n```$0"),
    ),
    command(
        "State Diagram",
        "◇",
        "mermaid zhuangtaitu 状态图",
        Template("```mermaid\nstateDiagram-v2\n    [*] --> ${1:Ready}\n```$0"),
    ),
    command(
        "Entity Relationship Diagram",
        "◇",
        "mermaid er database shitiguanxi 实体关系",
        Template("```mermaid\nerDiagram\n    ${1:AUTHOR} ||--o{ ${2:BOOK} : writes\n```$0"),
    ),
    command(
        "Gantt Chart",
        "◇",
        "mermaid gantetu 甘特图",
        Template(
            "```mermaid\ngantt\n    dateFormat YYYY-MM-DD\n    ${1:Task} :a1, ${2:2026-01-01}, 1d\n```$0",
        ),
    ),
    command(
        "Pie Chart",
        "◇",
        "mermaid bingtu 饼图",
        Template("```mermaid\npie\n    \"${1:Item}\" : 1\n```$0"),
    ),
    command(
        "Mind Map",
        "◇",
        "mermaid siweidaotu 思维导图",
        Template("```mermaid\nmindmap\n    root((${1:Topic}))\n        ${2:Idea}\n```$0"),
    ),
    command(
        "Footnote",
        "¹",
        "reference jiaozhu jz 脚注",
        Template("[^${1:1}]\n\n[^$1]: $2$0"),
    ),
];

impl WritingCommand {
    fn group(&self) -> &'static str {
        match self.format {
            Inline(..) => "Format Text",
            Lines(..) => "Turn Into",
            Template(..) | MarkdownFormat::Image => "Insert",
        }
    }

    fn match_rank(&self, query: &str) -> Option<(u8, usize)> {
        let name = self.name.to_ascii_lowercase();
        let localized_name = ui::t(self.name).to_ascii_lowercase();
        let hint = self.hint.to_ascii_lowercase();
        let mut aliases = self.aliases.split_whitespace();
        let rank = if name == query || localized_name == query || hint == query {
            0
        } else if aliases.clone().any(|alias| alias == query) {
            1
        } else if name.starts_with(query)
            || localized_name.starts_with(query)
            || hint.starts_with(query)
        {
            2
        } else if aliases.any(|alias| alias.starts_with(query)) {
            3
        } else if name.contains(query)
            || localized_name.contains(query)
            || hint.contains(query)
            || self.aliases.contains(query)
        {
            4
        } else {
            return None;
        };
        Some((rank, name.len()))
    }
}

impl Editor {
    pub(super) fn toggle_markdown_format(
        &mut self,
        action: &ToggleFormat,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let name = match action {
            ToggleFormat::Bold => "Bold",
            ToggleFormat::Italic => "Italic",
            ToggleFormat::Underline => "Underline",
            ToggleFormat::Strikethrough => "Strikethrough",
            ToggleFormat::InlineCode => "Inline Code",
            ToggleFormat::InlineMath => "Inline Math",
            ToggleFormat::Highlight => "Highlight",
            ToggleFormat::Superscript => "Superscript",
            ToggleFormat::Subscript => "Subscript",
        };
        if let Some(command) = WRITING_COMMANDS.iter().find(|command| command.name == name) {
            self.apply_writing_command(command, false, window, cx);
        }
    }

    pub fn set_markdown_writing_surface(&mut self, enabled: bool) {
        self.markdown_writing_surface = enabled;
    }

    pub fn set_markdown_slash_menu_enabled(&mut self, enabled: bool, cx: &mut Context<Self>) {
        self.markdown_slash_menu_enabled = enabled;
        if !enabled && self.markdown_slash_menu.take().is_some() {
            cx.notify();
        }
    }

    fn can_use_markdown_slash_menu(&self, cx: &App) -> bool {
        self.markdown_slash_menu_enabled
            && EditorSettings::get_global(cx).markdown_slash_menu
            && self.can_use_markdown_tools(cx)
    }

    pub(super) fn can_use_markdown_tools(&self, cx: &App) -> bool {
        !self.read_only(cx)
            && self.selections.count() == 1
            && (self.markdown_writing_surface
                || self.mode.is_full()
                    && self.buffer.read(cx).as_singleton().is_some_and(|buffer| {
                        buffer
                            .read(cx)
                            .language()
                            .is_some_and(|language| language.name() == "Markdown")
                    }))
    }

    pub(super) fn prepare_markdown_slash_input(&mut self, text: &str, cx: &mut Context<Self>) {
        if !matches!(text, "/" | "、") || !self.can_use_markdown_slash_menu(cx) {
            return;
        }
        let snapshot = self.buffer.read(cx).read(cx);
        let start = self.selections.newest_anchor().start.to_offset(&snapshot);
        if snapshot
            .reversed_chars_at(start)
            .next()
            .is_none_or(char::is_whitespace)
            && !in_markdown_literal(&snapshot, start)
        {
            drop(snapshot);
            self.finalize_last_transaction(cx);
        }
    }

    pub(super) fn update_markdown_slash_menu(
        &mut self,
        text: &str,
        previous_edit_count: usize,
        cx: &App,
    ) -> bool {
        if matches!(text, "/" | "、") && self.can_use_markdown_slash_menu(cx) {
            let snapshot = self.buffer.read(cx).read(cx);
            let head = self.selections.newest_anchor().head().to_point(&snapshot);
            let line = snapshot
                .text_for_range(Point::new(head.row, 0)..head)
                .collect::<String>();
            if let Some(before) = line.strip_suffix(text)
                && (before.is_empty() || before.ends_with(char::is_whitespace))
                && !(before.trim().is_empty() && (before.contains('\t') || before.len() >= 4))
            {
                let start = multi_buffer::ToOffset::to_offset(
                    &Point::new(head.row, head.column - text.len() as u32),
                    &snapshot,
                );
                if in_markdown_literal(&snapshot, start) {
                    self.markdown_slash_menu = None;
                    return false;
                }
                self.markdown_slash_menu = Some(SlashMenu {
                    start: snapshot.anchor_before(start),
                    selected: 0,
                    scroll: ScrollHandle::new(),
                    transaction: self.buffer.read(cx).last_transaction_id(cx).map(|id| {
                        SlashTransaction {
                            id,
                            edit_count: snapshot.edit_count(),
                        }
                    }),
                });
                return true;
            }
        }
        if self.markdown_slash_state(cx).is_some() {
            if let Some(menu) = self.markdown_slash_menu.as_mut() {
                // A different editor or an unrelated transaction can change the same buffer
                // while this menu is open. Never pull those edits into the command's undo.
                if let Some(transaction) = &mut menu.transaction {
                    if transaction.edit_count == previous_edit_count {
                        transaction.edit_count = self.buffer.read(cx).read(cx).edit_count();
                    } else {
                        menu.transaction = None;
                    }
                }
                menu.selected = 0;
                menu.scroll.scroll_to_top_of_item(0);
            }
            true
        } else {
            self.markdown_slash_menu = None;
            false
        }
    }

    pub(super) fn markdown_slash_state(
        &self,
        cx: &App,
    ) -> Option<(
        Range<MultiBufferOffset>,
        Vec<&'static WritingCommand>,
        usize,
    )> {
        let menu = self.markdown_slash_menu.as_ref()?;
        if !self.can_use_markdown_slash_menu(cx) {
            return None;
        }
        let snapshot = self.buffer.read(cx).read(cx);
        let selection = self.selections.newest_anchor();
        if selection.start.to_offset(&snapshot) != selection.end.to_offset(&snapshot) {
            return None;
        }
        if !menu.start.is_valid(&snapshot) {
            return None;
        }
        let start = menu.start.to_offset(&snapshot);
        let end = selection.head().to_offset(&snapshot);
        if end <= start
            || end.0 - start.0 > 100
            || start.to_point(&snapshot).row != end.to_point(&snapshot).row
        {
            return None;
        }
        let typed = snapshot.text_for_range(start..end).collect::<String>();
        let query = typed.strip_prefix(['/', '、'])?;
        if !query
            .chars()
            .all(|c| c.is_alphanumeric() || c == ' ' || c == '-')
        {
            return None;
        }
        if query.starts_with(' ') || query.contains("  ") {
            return None;
        }
        let query = query.to_lowercase();
        let mut matches = WRITING_COMMANDS
            .iter()
            .filter_map(|command| {
                let rank = if query.is_empty() {
                    let group = match command.format {
                        Lines("") => 0,
                        Lines(_) => 1,
                        Template(_) | MarkdownFormat::Image => 2,
                        Inline(..) => 3,
                    };
                    (group, 0)
                } else {
                    command.match_rank(&query)?
                };
                Some((rank, command))
            })
            .collect::<Vec<_>>();
        matches.sort_by_key(|(rank, _)| *rank);
        let matches = matches
            .into_iter()
            .map(|(_, command)| command)
            .collect::<Vec<_>>();
        let selected = menu.selected.min(matches.len().saturating_sub(1));
        Some((start..end, matches, selected))
    }

    fn move_markdown_slash(&mut self, next: bool, cx: &mut Context<Self>) -> bool {
        let Some((_, matches, index)) = self.markdown_slash_state(cx) else {
            return false;
        };
        let len = matches.len();
        if let Some(menu) = self.markdown_slash_menu.as_mut()
            && len != 0
        {
            menu.selected = if next {
                (index + 1) % len
            } else {
                (index + len - 1) % len
            };
            menu.scroll.scroll_to_item(menu.selected);
        }
        cx.notify();
        true
    }

    pub(super) fn markdown_slash_next(&mut self, _: &mut Window, cx: &mut Context<Self>) -> bool {
        self.move_markdown_slash(true, cx)
    }
    pub(super) fn markdown_slash_previous(
        &mut self,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        self.move_markdown_slash(false, cx)
    }

    pub(super) fn markdown_slash_cancel(&mut self, _: &mut Window, cx: &mut Context<Self>) -> bool {
        let active = self.markdown_slash_state(cx).is_some();
        self.markdown_slash_menu = None;
        if active {
            cx.notify();
        }
        active
    }

    pub(super) fn markdown_slash_accept(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some((_, matches, index)) = self.markdown_slash_state(cx) else {
            return false;
        };
        let Some(command) = matches.get(index) else {
            self.markdown_slash_menu = None;
            return false;
        };
        self.apply_writing_command(command, true, window, cx);
        true
    }

    pub(super) fn apply_markdown_insertion(
        &mut self,
        transaction: Option<SlashTransaction>,
        window: &mut Window,
        cx: &mut Context<Self>,
        update: impl FnOnce(&mut Self, &mut Window, &mut Context<Self>),
    ) {
        let transaction = transaction.filter(|transaction| {
            transaction.edit_count == self.buffer.read(cx).read(cx).edit_count()
        });
        if transaction.is_none() {
            self.finalize_last_transaction(cx);
        }
        if self.transact(window, cx, update).is_some() {
            if let Some(transaction) = transaction {
                self.group_until_transaction(transaction.id, cx);
                if self.buffer.read(cx).last_transaction_id(cx) == Some(transaction.id) {
                    let selections = self.selections.disjoint_anchors_arc();
                    self.modify_transaction_selection_history(transaction.id, |history| {
                        history.redo = Some(selections);
                    });
                }
            }
            self.finalize_last_transaction(cx);
        }
    }

    fn apply_writing_command(
        &mut self,
        command: &'static WritingCommand,
        slash: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.can_use_markdown_tools(cx) {
            return;
        }
        let snapshot = self.buffer.read(cx).snapshot(cx);
        let selection = self.selections.newest_anchor();
        let mut range = selection.start.to_offset(&snapshot)..selection.end.to_offset(&snapshot);
        if slash {
            let Some((typed, _, _)) = self.markdown_slash_state(cx) else {
                return;
            };
            let transaction = self
                .markdown_slash_menu
                .take()
                .and_then(|menu| menu.transaction);
            if matches!(command.format, MarkdownFormat::Image) {
                self.choose_markdown_image(
                    snapshot.anchor_before(typed.start)..snapshot.anchor_after(typed.end),
                    transaction,
                    window,
                    cx,
                );
                return;
            }
            let insertion = if matches!(command.format, Template(_)) {
                let row = typed.end.to_point(&snapshot).row;
                snapshot.anchor_after(Point::new(row, snapshot.line_len(MultiBufferRow(row))))
            } else {
                snapshot.anchor_before(typed.start)
            };
            self.apply_markdown_insertion(transaction, window, cx, |editor, window, cx| {
                editor.edit([(typed, "")], cx);
                editor.change_selections(SelectionEffects::no_scroll(), window, cx, |selections| {
                    selections.select_anchor_ranges([insertion..insertion]);
                });
                editor.apply_writing_command(command, false, window, cx);
            });
            return;
        }
        self.markdown_slash_menu = None;
        let mut selected: String = snapshot.text_for_range(range.clone()).collect();
        let (new_text, after) = match command.format {
            Inline(left, right) => {
                let start = range.start.0;
                let end = range.end.0;
                if let Some((before, after)) = mark_widths(&snapshot, &range, left, right) {
                    range = MultiBufferOffset(start - before)..MultiBufferOffset(end + after);
                    let len = selected.len();
                    (selected, 0..len)
                } else {
                    let end = left.len() + selected.len();
                    if left == "`" && selected.contains('`') {
                        let longest = selected
                            .split(|c| c != '`')
                            .map(str::len)
                            .max()
                            .unwrap_or(0);
                        let fence = "`".repeat(longest + 1);
                        let pad = if selected.starts_with('`') || selected.ends_with('`') {
                            " "
                        } else {
                            ""
                        };
                        let start = fence.len() + pad.len();
                        (
                            format!("{fence}{pad}{selected}{pad}{fence}"),
                            start..start + selected.len(),
                        )
                    } else {
                        let text = format!("{left}{selected}{right}");
                        let after = if right == "](url)" && !selected.is_empty() {
                            end + 2..end + 5
                        } else {
                            left.len()..end
                        };
                        (text, after)
                    }
                }
            }
            Lines(prefix) => {
                let first = range.start.to_point(&snapshot);
                let last = range.end.to_point(&snapshot);
                let last_row = if last.column == 0 && last.row > first.row {
                    last.row - 1
                } else {
                    last.row
                };
                range = multi_buffer::ToOffset::to_offset(&Point::new(first.row, 0), &snapshot)
                    ..multi_buffer::ToOffset::to_offset(
                        &Point::new(last_row, snapshot.line_len(MultiBufferRow(last_row))),
                        &snapshot,
                    );
                selected = snapshot.text_for_range(range.clone()).collect();
                let lines = selected
                    .split('\n')
                    .enumerate()
                    .map(|(index, line)| {
                        let body = line.trim_start_matches([' ', '\t']);
                        let indent = &line[..line.len() - body.len()];
                        let body = markdown_line_body(body);
                        if prefix == "1. " {
                            format!("{indent}{}. {body}", index + 1)
                        } else {
                            format!("{indent}{prefix}{body}")
                        }
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                let end = lines.len();
                (lines, end..end)
            }
            MarkdownFormat::Image => {
                self.choose_markdown_image(
                    snapshot.anchor_before(range.start)..snapshot.anchor_after(range.end),
                    None,
                    window,
                    cx,
                );
                return;
            }
            Template(template) => {
                let content = match (command.name, selected.is_empty()) {
                    ("Code Block" | "Math Block", false) => {
                        let fence = if command.name == "Code Block" {
                            let longest = selected
                                .split(|c| c != '`')
                                .map(str::len)
                                .max()
                                .unwrap_or(0);
                            "`".repeat(3.max(longest + 1))
                        } else {
                            "$$".to_owned()
                        };
                        escape_snippet_literal(&format!("{fence}\n{selected}\n{fence}"))
                    }
                    _ => {
                        range.start = range.end;
                        template.to_owned()
                    }
                };
                let first = range.start.to_point(&snapshot);
                let last = range.end.to_point(&snapshot);
                let prefix = if first.column > 0 {
                    "\n\n"
                } else if first.row > 0 && snapshot.line_len(MultiBufferRow(first.row - 1)) > 0 {
                    "\n"
                } else {
                    ""
                };
                let suffix = if last.column < snapshot.line_len(MultiBufferRow(last.row)) {
                    "\n\n"
                } else {
                    ""
                };
                let insertion = format!("{prefix}{content}{suffix}");
                if let Some(snippet) = Snippet::parse(&insertion).log_err() {
                    self.transact(window, cx, |editor, window, cx| {
                        editor
                            .insert_snippet_with_autoindent(&[range], snippet, None, window, cx)
                            .log_err();
                    });
                }
                return;
            }
        };
        let start = range.start.0;
        self.transact(window, cx, |editor, window, cx| {
            editor.edit([(range, new_text)], cx);
            editor.change_selections(Default::default(), window, cx, |s| {
                s.select_ranges([
                    MultiBufferOffset(start + after.start)..MultiBufferOffset(start + after.end)
                ])
            });
        });
    }

    pub(super) fn markdown_submenus(
        &self,
        menu: ContextMenu,
        editor: WeakEntity<Self>,
        cx: &App,
    ) -> ContextMenu {
        let menu =
            crate::markdown_table::append_markdown_table_menu(self, editor.clone(), menu, cx);
        ["Format Text", "Turn Into", "Insert"]
            .into_iter()
            .fold(menu, |menu, group| {
                let editor = editor.clone();
                menu.submenu(ui::t(group), move |mut menu, _, _| {
                    for command in WRITING_COMMANDS
                        .iter()
                        .filter(|command| command.group() == group)
                    {
                        let editor = editor.clone();
                        menu = menu.entry(ui::t(command.name), None, move |window, cx| {
                            if let Some(editor) = editor.upgrade() {
                                editor.update(cx, |editor, cx| {
                                    editor.apply_writing_command(command, false, window, cx)
                                });
                            }
                        });
                    }
                    menu
                })
            })
    }

    pub(super) fn markdown_context_menu(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<ContextMenu> {
        let editor = cx.weak_entity();
        let focus = self.focus_handle(cx);
        ContextMenu::build(window, cx, move |menu, _, cx| {
            self.markdown_submenus(menu.context(focus), editor, cx)
                .separator()
                .action(ui::t("Cut"), Box::new(Cut))
                .action(ui::t("Copy"), Box::new(Copy))
                .action(ui::t("Paste"), Box::new(Paste))
        })
    }

    pub(super) fn render_markdown_tools(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<(AnyElement, bool)> {
        if !self.is_focused(window)
            || self.mouse_context_menu.is_some()
            || !self.can_use_markdown_tools(cx)
        {
            return None;
        }
        if let Some((_, commands, index)) = self.markdown_slash_state(cx) {
            let mut menu = v_flex()
                .id("markdown-slash-menu")
                .occlude()
                .p_1()
                .w(px(218.))
                .max_h(px(224.))
                .overflow_y_scroll()
                .track_scroll(&self.markdown_slash_menu.as_ref()?.scroll)
                .elevation_2(cx);
            if commands.is_empty() {
                menu = menu.child(Label::new(ui::t("No matching commands")).color(Color::Muted));
            }
            for (row, command) in commands.into_iter().enumerate() {
                menu = menu.child(
                    h_flex()
                        .id(command.name)
                        .debug_selector(move || format!("markdown-slash-{}", command.name))
                        .flex_none()
                        .gap_2()
                        .px_2()
                        .py_1()
                        .rounded_sm()
                        .cursor_pointer()
                        .when(row == index, |row| {
                            row.bg(cx.theme().colors().element_selected)
                        })
                        .hover(|row| row.bg(cx.theme().colors().element_hover))
                        .on_mouse_down(MouseButton::Left, |_, window, cx| {
                            window.prevent_default();
                            cx.stop_propagation();
                        })
                        .on_click(cx.listener(move |editor, _, window, cx| {
                            editor.apply_writing_command(command, true, window, cx)
                        }))
                        .child(
                            div()
                                .w(px(26.))
                                .child(Label::new(command.hint).color(Color::Muted)),
                        )
                        .child(Label::new(ui::t(command.name))),
                );
            }
            return Some((menu.into_any_element(), false));
        }
        if !EditorSettings::get_global(cx).markdown_selection_toolbar || self.context_menu_visible()
        {
            return None;
        }
        let snapshot = self.buffer.read(cx).snapshot(cx);
        let selection = self.selections.newest_anchor();
        let range = selection.start.to_offset(&snapshot)..selection.end.to_offset(&snapshot);
        if range.is_empty()
            || self.selections.pending_anchor().is_some()
            || in_markdown_literal(&snapshot, range.start)
        {
            return None;
        }
        let surface_width = self
            .last_bounds
            .map_or(window.viewport_size().width, |bounds| bounds.size.width);
        let mut toolbar = h_flex()
            .max_w((surface_width - px(16.)).max(px(1.)))
            .flex_wrap()
            .id("markdown-selection-toolbar")
            .debug_selector(|| "markdown-selection-toolbar".into())
            .occlude()
            .p_1()
            .elevation_2(cx);
        for command in WRITING_COMMANDS
            .iter()
            .filter(|command| matches!(command.format, Inline(..)))
        {
            toolbar = toolbar.child(
                Button::new(command.name, command.hint)
                    .size(ui::ButtonSize::Compact)
                    .aria_label(ui::t(command.name))
                    .toggle_state(matches!(command.format, Inline(left, right) if mark_widths(&snapshot, &range, left, right).is_some()))
                    .tooltip(Tooltip::text(ui::t(command.name)))
                    .on_click(cx.listener(move |editor, _, window, cx| {
                        editor.apply_writing_command(command, false, window, cx)
                    })),
            );
        }
        Some((toolbar.into_any_element(), true))
    }
}

fn escape_snippet_literal(text: &str) -> String {
    text.replace('\\', "\\\\")
        .replace('$', "\\$")
        .replace('}', "\\}")
}

fn in_markdown_literal(snapshot: &MultiBufferSnapshot, position: MultiBufferOffset) -> bool {
    let mut range = position..position;
    while let Some((node, ancestor)) = snapshot.syntax_ancestor(range.clone()) {
        if matches!(
            node.kind(),
            "fenced_code_block"
                | "indented_code_block"
                | "html_block"
                | "minus_metadata"
                | "plus_metadata"
                | "latex_block"
                | "pipe_table"
                | "code_span"
        ) {
            return true;
        }
        if range == ancestor {
            break;
        }
        range = ancestor;
    }
    false
}

fn mark_widths(
    snapshot: &MultiBufferSnapshot,
    range: &Range<MultiBufferOffset>,
    left: &str,
    right: &str,
) -> Option<(usize, usize)> {
    if left == "`" {
        let padded = snapshot.reversed_chars_at(range.start).next() == Some(' ')
            && snapshot.chars_at(range.end).next() == Some(' ')
            && (snapshot.chars_at(range.start).next() == Some('`')
                || snapshot.reversed_chars_at(range.end).next() == Some('`'));
        let space = usize::from(padded);
        let before = snapshot
            .reversed_chars_at(range.start)
            .skip(space)
            .take_while(|c| *c == '`')
            .count();
        let after = snapshot
            .chars_at(range.end)
            .skip(space)
            .take_while(|c| *c == '`')
            .count();
        return (before != 0 && before == after).then_some((before + space, after + space));
    }
    if range.start.0 < left.len()
        || !snapshot.contains_str_at(MultiBufferOffset(range.start.0 - left.len()), left)
        || !snapshot.contains_str_at(range.end, right)
    {
        return None;
    }
    if matches!(left, "*" | "~") {
        let marker = if left == "*" { '*' } else { '~' };
        let before = snapshot
            .reversed_chars_at(range.start)
            .take_while(|c| *c == marker)
            .count();
        let after = snapshot
            .chars_at(range.end)
            .take_while(|c| *c == marker)
            .count();
        if before % 2 == 0 || after % 2 == 0 {
            return None;
        }
    }
    Some((left.len(), right.len()))
}

fn markdown_line_body(line: &str) -> &str {
    let hashes = line.bytes().take_while(|b| *b == b'#').count();
    if (1..=6).contains(&hashes)
        && let Some(rest) = line[hashes..].strip_prefix(' ')
    {
        return rest;
    }
    for prefix in [
        "- [ ] ", "- [x] ", "- [X] ", "* [ ] ", "- ", "* ", "+ ", "> ",
    ] {
        if let Some(rest) = line.strip_prefix(prefix) {
            return rest;
        }
    }
    let digits = line.bytes().take_while(u8::is_ascii_digit).count();
    if (1..=9).contains(&digits)
        && let Some(rest) = line[digits..].strip_prefix(". ")
    {
        return rest;
    }
    line
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{editor_tests::init_test, test::editor_test_context::EditorTestContext};
    use gpui::TestAppContext;

    fn named(name: &str) -> &'static WritingCommand {
        WRITING_COMMANDS
            .iter()
            .find(|command| command.name == name)
            .expect("writing command")
    }

    #[gpui::test]
    async fn test_markdown_slash_in_full_document(cx: &mut TestAppContext) {
        init_test(cx, |_| {});
        let mut cx = EditorTestContext::new(cx).await;
        cx.update_buffer(|buffer, cx| buffer.set_language(Some(language::markdown_lang()), cx));
        cx.update_editor(|editor, window, cx| {
            editor.handle_input("/", window, cx);
            assert!(
                editor
                    .key_context(window, cx)
                    .contains("markdown_slash_menu")
            );
            editor.handle_input("h2", window, cx);
            editor.newline(&Newline, window, cx);
        });
        cx.assert_editor_state("## ˇ");
    }

    #[gpui::test]
    async fn test_disabling_markdown_slash_menu_dismisses_active_command(cx: &mut TestAppContext) {
        init_test(cx, |_| {});
        let mut cx = EditorTestContext::new(cx).await;
        cx.update_editor(|editor, window, cx| {
            editor.set_markdown_writing_surface(true);
            editor.handle_input("/", window, cx);
            assert!(editor.markdown_slash_state(cx).is_some());
            editor.set_markdown_slash_menu_enabled(false, cx);
            assert!(!editor.markdown_slash_accept(window, cx));
            editor.set_markdown_slash_menu_enabled(true, cx);
            assert!(editor.markdown_slash_state(cx).is_none());
            editor.set_markdown_slash_menu_enabled(false, cx);
            editor.handle_input(" ", window, cx);
            editor.handle_input("、", window, cx);
            assert!(editor.markdown_slash_menu.is_none());
        });
        cx.assert_editor_state("/ 、ˇ");
    }

    #[gpui::test]
    async fn test_markdown_slash_undo_includes_paused_query(cx: &mut TestAppContext) {
        init_test(cx, |_| {});
        let mut cx = EditorTestContext::new(cx).await;
        cx.set_state("正文\nˇ");
        cx.update_editor(|editor, window, cx| {
            editor.set_markdown_writing_surface(true);
            editor.handle_input("/", window, cx);
            editor.handle_input("table", window, cx);
        });
        cx.executor().advance_clock(Duration::from_secs(1));
        cx.update_editor(|editor, window, cx| editor.newline(&Newline, window, cx));
        let rendered = cx.buffer_text();
        assert!(rendered.contains("| --- | --- |"));
        cx.update_editor(|editor, window, cx| editor.undo(&Undo, window, cx));
        cx.assert_editor_state("正文\nˇ");
        cx.update_editor(|editor, window, cx| editor.redo(&Redo, window, cx));
        assert_eq!(cx.buffer_text(), rendered);
    }

    #[gpui::test]
    async fn test_markdown_slash_undo_preserves_fast_preceding_input(cx: &mut TestAppContext) {
        init_test(cx, |_| {});
        let mut cx = EditorTestContext::new(cx).await;
        cx.set_state("ˇ");
        cx.update_multibuffer(|buffer, cx| buffer.set_group_interval(Duration::from_secs(10), cx));
        cx.update_editor(|editor, window, cx| {
            editor.set_markdown_writing_surface(true);
            editor.replace_text_in_range(None, "标题 ", window, cx);
            editor.replace_text_in_range(None, "/", window, cx);
            editor.replace_text_in_range(None, "h2", window, cx);
            editor.newline(&Newline, window, cx);
        });
        cx.assert_editor_state("## 标题 ˇ");
        cx.update_editor(|editor, window, cx| editor.undo(&Undo, window, cx));
        cx.assert_editor_state("标题 ˇ");
        cx.update_editor(|editor, window, cx| editor.redo(&Redo, window, cx));
        cx.assert_editor_state("## 标题 ˇ");
    }

    #[gpui::test]
    async fn test_markdown_slash_undo_stops_at_unrelated_edits(cx: &mut TestAppContext) {
        init_test(cx, |_| {});
        let mut cx = EditorTestContext::new(cx).await;
        cx.set_state("A\nˇ");
        cx.update_editor(|editor, window, cx| {
            editor.set_markdown_writing_surface(true);
            editor.handle_input("/", window, cx);
            editor.transact(window, cx, |editor, _, cx| {
                editor.edit([(MultiBufferOffset(0)..MultiBufferOffset(1), "B")], cx);
            });
            editor.handle_input("h1", window, cx);
            editor.newline(&Newline, window, cx);
            editor.undo(&Undo, window, cx);
        });
        cx.assert_editor_state("B\n/h1ˇ");
    }

    #[gpui::test]
    async fn test_markdown_source_image_cancel_and_undo(cx: &mut TestAppContext) {
        init_test(cx, |_| {});
        crate::editor_tests::use_original_markdown_image_paths(cx);
        let mut view = EditorTestContext::new(cx).await;
        view.update_editor(|editor, _, cx| {
            let language = Language::new(
                language::LanguageConfig {
                    name: "Markdown".into(),
                    ..Default::default()
                },
                None,
            );
            editor
                .active_buffer(cx)
                .expect("source buffer")
                .update(cx, |buffer, cx| {
                    buffer.set_language(Some(Arc::new(language)), cx);
                });
        });
        for cancel in [true, false] {
            view.set_state("ˇ");
            let image = view.update_editor(|editor, window, cx| {
                editor.handle_input("/", window, cx);
                editor.handle_input("image", window, cx);
                assert!(editor.markdown_slash_accept(window, cx));
                editor
                    .target_file_abs_path(cx)
                    .expect("document")
                    .with_file_name("apple.png")
            });
            assert!(cx.did_prompt_for_paths());
            cx.simulate_path_prompt_response(|_| (!cancel).then_some(vec![image]));
            view.run_until_parked();
            if cancel {
                view.assert_editor_state("/imageˇ");
            } else {
                assert_eq!(view.buffer_text(), "![apple](<apple.png>)");
                view.update_editor(|editor, window, cx| editor.undo(&Undo, window, cx));
                view.assert_editor_state("ˇ");
            }
        }
    }

    #[gpui::test]
    async fn test_markdown_slash_prefixes_rank_above_substrings_and_reset_scroll(
        cx: &mut TestAppContext,
    ) {
        init_test(cx, |_| {});
        let mut cx = EditorTestContext::new(cx).await;
        cx.set_state("ˇ");
        cx.update_editor(|editor, window, cx| {
            editor.set_markdown_writing_surface(true);
            editor.handle_input("/", window, cx);
        });
        cx.run_until_parked();
        cx.update_editor(|editor, window, cx| editor.move_up(&MoveUp, window, cx));
        cx.run_until_parked();
        cx.update_editor(|editor, window, cx| {
            assert!(
                editor
                    .markdown_slash_menu
                    .as_ref()
                    .expect("menu")
                    .scroll
                    .top_item()
                    > 0
            );
            editor.handle_input("ta", window, cx);
        });
        cx.run_until_parked();
        cx.update_editor(|editor, window, cx| {
            let (_, commands, index) = editor.markdown_slash_state(cx).expect("filtered commands");
            assert_eq!(
                editor
                    .markdown_slash_menu
                    .as_ref()
                    .expect("menu")
                    .scroll
                    .top_item(),
                0
            );
            assert_eq!(commands[index].name, "Table");
            assert_eq!(commands[1].name, "Task List");
            assert!(
                commands
                    .iter()
                    .skip(2)
                    .any(|command| command.name == "Italic")
            );
            editor.move_down(&MoveDown, window, cx);
            editor.tab(&Tab, window, cx);
        });
        cx.assert_editor_state("- [ ] ˇ");
    }

    #[gpui::test]
    async fn test_markdown_slash_filters_accepts_and_cancels(cx: &mut TestAppContext) {
        init_test(cx, |_| {});
        let mut cx = EditorTestContext::new(cx).await;
        cx.set_state("ˇ");
        cx.update_editor(|editor, window, cx| {
            editor.set_markdown_writing_surface(true);
            editor.handle_input("、", window, cx);
            editor.handle_input("biaoti", window, cx);
            let (_, matches, _) = editor.markdown_slash_state(cx).expect("slash menu");
            assert_eq!(matches.len(), 6);
            editor.move_down(&MoveDown, window, cx);
            editor.newline(&Newline, window, cx);
        });
        cx.assert_editor_state("## ˇ");
        cx.set_state("ˇ");
        cx.update_editor(|editor, window, cx| {
            editor.handle_input("/", window, cx);
            editor.handle_input("table", window, cx);
            editor.cancel(&Cancel, window, cx);
            assert!(editor.markdown_slash_state(cx).is_none());
        });
        cx.assert_editor_state("/tableˇ");
    }

    #[gpui::test]
    async fn test_markdown_writing_commands_preserve_unicode_selection(cx: &mut TestAppContext) {
        init_test(cx, |_| {});
        let mut cx = EditorTestContext::new(cx).await;
        cx.set_state("开头«编写🦀ˇ»结尾");
        cx.update_editor(|editor, window, cx| {
            editor.set_markdown_writing_surface(true);
            editor.apply_writing_command(named("Bold"), false, window, cx);
        });
        cx.assert_editor_state("开头**«编写🦀ˇ»**结尾");
        cx.update_editor(|editor, window, cx| {
            editor.apply_writing_command(named("Bold"), false, window, cx)
        });
        cx.assert_editor_state("开头«编写🦀ˇ»结尾");
        cx.set_state("   - [ ] «一\n   - 二ˇ»");
        cx.update_editor(|editor, window, cx| {
            editor.apply_writing_command(named("Numbered List"), false, window, cx)
        });
        cx.assert_editor_state("   1. 一\n   2. 二ˇ");

        cx.set_state("«`a`与`b`ˇ»");
        cx.update_editor(|editor, window, cx| {
            editor.toggle_markdown_format(&ToggleFormat::InlineCode, window, cx)
        });
        cx.assert_editor_state("`` «`a`与`b`ˇ» ``");
        cx.update_editor(|editor, window, cx| {
            editor.toggle_markdown_format(&ToggleFormat::InlineCode, window, cx)
        });
        cx.assert_editor_state("«`a`与`b`ˇ»");

        cx.set_state("原文 ˇ尾部");
        cx.update_editor(|editor, window, cx| {
            editor.handle_input("/", window, cx);
            editor.handle_input("h2", window, cx);
            editor.newline(&Newline, window, cx);
        });
        cx.assert_editor_state("## 原文 尾部ˇ");
        cx.set_state("路径ˇ");
        cx.update_editor(|editor, window, cx| {
            editor.handle_input("/", window, cx);
            assert!(editor.markdown_slash_state(cx).is_none());
            editor.set_read_only(true);
            editor.apply_writing_command(named("Bold"), false, window, cx);
        });
        cx.assert_editor_state("路径/ˇ");
    }

    #[gpui::test]
    async fn test_markdown_menu_click_and_selection_toolbar(cx: &mut TestAppContext) {
        init_test(cx, |_| {});
        let mut cx = EditorTestContext::new(cx).await;
        cx.set_state("ˇ");
        cx.update_editor(|editor, window, cx| {
            editor.set_markdown_writing_surface(true);
            editor.handle_input("/", window, cx);
            editor.handle_input("h1", window, cx);
        });
        cx.run_until_parked();
        let row = cx
            .debug_bounds("markdown-slash-Heading 1")
            .expect("heading command should render");
        cx.simulate_click(row.center(), gpui::Modifiers::none());
        cx.assert_editor_state("# ˇ");

        cx.set_state("«一段文字ˇ»");
        cx.run_until_parked();
        let toolbar = cx
            .debug_bounds("markdown-selection-toolbar")
            .expect("selection toolbar should render");
        assert!(toolbar.size.width > px(20.));

        let mut origins = Vec::new();
        for selected in ["«one two threeˇ»", "«ˇone two three»"] {
            cx.set_state(&format!("012345678901234567890123456789 {selected}"));
            cx.run_until_parked();
            let toolbar = cx
                .debug_bounds("markdown-selection-toolbar")
                .expect("toolbar");
            origins.push(toolbar.origin);
        }
        assert_eq!(origins.first(), origins.last());
    }

    #[test]
    fn test_all_markdown_templates_parse() {
        for command in WRITING_COMMANDS {
            if let Template(template) = command.format {
                assert!(Snippet::parse(template).is_ok(), "{}", command.name);
            }
        }
    }
}
