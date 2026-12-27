use super::*;

impl Editor {
    pub fn is_markdown_document(&self, cx: &App) -> bool {
        let Some(buffer) = self.buffer().read(cx).as_singleton() else {
            return false;
        };
        let buffer = buffer.read(cx);
        if !self.mode().is_full() {
            return false;
        }
        if let Some(language) = buffer.language() {
            return language.name() == "Markdown";
        }
        let Some(file) = buffer.file() else {
            return false;
        };
        let Some(project) = self.project() else {
            return false;
        };
        let languages = project.read(cx).languages();
        let Some(markdown) = languages.available_language_for_name("Markdown") else {
            return false;
        };
        languages.language_for_file(file, None, cx) == Some(markdown.id())
    }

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
    end: Anchor,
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
    Inline(&'static str, &'static str, Option<ToggleFormat>),
    Lines(&'static str),
    Snippet(&'static str),
    Image,
}

pub(super) struct WritingCommand {
    name: &'static str,
    icon: IconName,
    aliases: &'static str,
    format: MarkdownFormat,
}

const fn command(
    name: &'static str,
    icon: IconName,
    aliases: &'static str,
    format: MarkdownFormat,
) -> WritingCommand {
    WritingCommand {
        name,
        icon,
        aliases,
        format,
    }
}

use MarkdownFormat::{Inline, Lines, Snippet as Template};

const WRITING_COMMANDS: &[WritingCommand] = &[
    command(
        "Bold",
        IconName::FontWeight,
        "b strong jiacu jc 加粗",
        Inline("**", "**", Some(ToggleFormat::Bold)),
    ),
    command(
        "Italic",
        IconName::FontItalic,
        "i emphasis xieti xt 斜体",
        Inline("*", "*", Some(ToggleFormat::Italic)),
    ),
    command(
        "Underline",
        IconName::FontUnderline,
        "u xiahuaxian xhx 下划线",
        Inline("<u>", "</u>", Some(ToggleFormat::Underline)),
    ),
    command(
        "Strikethrough",
        IconName::FontStrikethrough,
        "s delete shanchuxian scx 删除线",
        Inline("~~", "~~", Some(ToggleFormat::Strikethrough)),
    ),
    command(
        "Highlight",
        IconName::TextHighlight,
        "a mark gaoliang gl 高亮",
        Inline("==", "==", Some(ToggleFormat::Highlight)),
    ),
    command(
        "Inline Code",
        IconName::Code,
        "monospace hangneidaima dm 行内代码 inlinecode",
        Inline("`", "`", Some(ToggleFormat::InlineCode)),
    ),
    command(
        "Link",
        IconName::Link,
        "url href lianjie lj 链接",
        Inline("[", "](url)", None),
    ),
    command(
        "Superscript",
        IconName::TextSuperscript,
        "x² shangbiao sb 上标",
        Inline("^", "^", Some(ToggleFormat::Superscript)),
    ),
    command(
        "Subscript",
        IconName::TextSubscript,
        "x₂ xiabiao xb 下标",
        Inline("~", "~", Some(ToggleFormat::Subscript)),
    ),
    command(
        "Inline Math",
        IconName::Math,
        "ƒ latex equation gongshi 公式 inlinemath",
        Inline("$", "$", Some(ToggleFormat::InlineMath)),
    ),
    command(
        "Paragraph",
        IconName::Paragraph,
        "text zhengwen duanluo zw dl 正文 段落",
        Lines(""),
    ),
    command(
        "Heading 1",
        IconName::Heading1,
        "h1 title biaoti bt 标题 标题1 bt1 biaoti1",
        Lines("# "),
    ),
    command(
        "Heading 2",
        IconName::Heading2,
        "h2 subtitle biaoti bt 标题 标题2 bt2 biaoti2",
        Lines("## "),
    ),
    command(
        "Heading 3",
        IconName::Heading3,
        "h3 biaoti bt 标题 标题3 bt3 biaoti3",
        Lines("### "),
    ),
    command(
        "Heading 4",
        IconName::Heading4,
        "h4 biaoti bt 标题 标题4 bt4 biaoti4",
        Lines("#### "),
    ),
    command(
        "Heading 5",
        IconName::Heading5,
        "h5 biaoti bt 标题 标题5 bt5 biaoti5",
        Lines("##### "),
    ),
    command(
        "Heading 6",
        IconName::Heading6,
        "h6 biaoti bt 标题 标题6 bt6 biaoti6",
        Lines("###### "),
    ),
    command(
        "Bullet List",
        IconName::ListBullet,
        "unordered wuxuliebiao liebiao lb 无序列表 bulletlist",
        Lines("- "),
    ),
    command(
        "Numbered List",
        IconName::ListNumbered,
        "1 ordered youxuliebiao liebiao lb 有序列表 numberedlist",
        Lines("1. "),
    ),
    command(
        "Task List",
        IconName::ListTodo,
        "checkbox todo checklist renwu daiban qingdan rw db 任务 清单 tasklist",
        Lines("- [ ] "),
    ),
    command(
        "Block Quote",
        IconName::Quote,
        "blockquote yinyong yy 引用",
        Lines("> "),
    ),
    command(
        "Table",
        IconName::Table,
        "grid biaoge 表格",
        Template("| ${1:Column} | ${2:Column} |\n| --- | --- |\n| $3 | $4 |$0"),
    ),
    command(
        "Code Block",
        IconName::FileCode,
        "fence daimakuai daima dmk 代码块 codeblock",
        Template("```$1\n$2\n```$0"),
    ),
    command(
        "Image",
        IconName::Image,
        "picture tupian 图片",
        MarkdownFormat::Image,
    ),
    command(
        "Divider",
        IconName::Dash,
        "rule separator fengexian fgx 分隔线",
        Template("---\n$0"),
    ),
    command(
        "Math Block",
        IconName::Math,
        "ƒ latex equation gongshi shuxue gs 公式 数学 mathblock",
        Template("\\$\\$\n$1\n\\$\\$$0"),
    ),
    command(
        "Callout",
        IconName::Info,
        "alert note tishi jinggao ts 提示 警告",
        Template("> [!${1|NOTE,TIP,IMPORTANT,WARNING,CAUTION|}]\n> $2$0"),
    ),
    command(
        "Footnote",
        IconName::Footnote,
        "¹ reference jiaozhu jz 脚注",
        Template("[^${1:1}]\n\n[^$1]: $2$0"),
    ),
    command(
        "Mermaid Diagram",
        IconName::Flowchart,
        "flowchart tubiao liuchengtu lct 图表 流程图",
        Template("```mermaid\nflowchart LR\n    ${1:A} --> ${2:B}\n```$0"),
    ),
    command(
        "Sequence Diagram",
        IconName::ArrowRightLeft,
        "mermaid shixutu 时序图",
        Template("```mermaid\nsequenceDiagram\n    ${1:Client}->>${2:Server}: ${3:Request}\n```$0"),
    ),
    command(
        "Class Diagram",
        IconName::Blocks,
        "mermaid uml leitu 类图",
        Template("```mermaid\nclassDiagram\n    class ${1:Document}\n```$0"),
    ),
    command(
        "State Diagram",
        IconName::Flowchart,
        "mermaid zhuangtaitu 状态图",
        Template("```mermaid\nstateDiagram-v2\n    [*] --> ${1:Ready}\n```$0"),
    ),
    command(
        "Entity Relationship Diagram",
        IconName::Database,
        "mermaid er database shitiguanxi 实体关系",
        Template("```mermaid\nerDiagram\n    ${1:AUTHOR} ||--o{ ${2:BOOK} : writes\n```$0"),
    ),
    command(
        "Gantt Chart",
        IconName::ChartGantt,
        "mermaid gantetu 甘特图",
        Template(
            "```mermaid\ngantt\n    dateFormat YYYY-MM-DD\n    ${1:Task} :a1, ${2:2026-01-01}, 1d\n```$0",
        ),
    ),
    command(
        "Pie Chart",
        IconName::ChartPie,
        "mermaid bingtu 饼图",
        Template("```mermaid\npie\n    \"${1:Item}\" : 1\n```$0"),
    ),
    command(
        "Mind Map",
        IconName::ListTree,
        "mermaid siweidaotu 思维导图",
        Template("```mermaid\nmindmap\n    root((${1:Topic}))\n        ${2:Idea}\n```$0"),
    ),
];

impl WritingCommand {
    fn active(
        &self,
        snapshot: &MultiBufferSnapshot,
        range: &Range<MultiBufferOffset>,
    ) -> Option<bool> {
        let Inline(left, right, _) = self.format else {
            return None;
        };
        Some(
            inline_selection(snapshot, range.clone(), left, right)
                .1
                .is_some(),
        )
    }

    fn action(&self) -> Option<ToggleFormat> {
        match self.format {
            Inline(_, _, action) => action,
            _ => None,
        }
    }

    fn group(&self) -> &'static str {
        match self.format {
            Inline(..) => "Format Text",
            Lines(..) => "Turn Into",
            Template(template) if template.starts_with("```mermaid") => "Diagrams",
            Template(..) | MarkdownFormat::Image => "Insert",
        }
    }

    fn match_rank(&self, query: &str) -> Option<(u8, usize)> {
        let name = self.name.to_ascii_lowercase();
        let localized_name = ui::t(self.name).to_ascii_lowercase();
        let mut aliases = self.aliases.split_whitespace();
        let rank = if name == query || localized_name == query {
            0
        } else if aliases.clone().any(|alias| alias == query) {
            1
        } else if name.starts_with(query) || localized_name.starts_with(query) {
            2
        } else if aliases.any(|alias| alias.starts_with(query)) {
            3
        } else if name.contains(query)
            || localized_name.contains(query)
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
        if let Some(command) = WRITING_COMMANDS
            .iter()
            .find(|command| command.action() == Some(*action))
        {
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
        if !matches!(text, "/" | "、" | "／") || !self.can_use_markdown_slash_menu(cx) {
            return;
        }
        let snapshot = self.buffer.read(cx).read(cx);
        let start = self.selections.newest_anchor().start.to_offset(&snapshot);
        if can_start_markdown_slash(&snapshot, start) {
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
        if matches!(text, "/" | "、" | "／") && self.can_use_markdown_slash_menu(cx) {
            let snapshot = self.buffer.read(cx).read(cx);
            let head = self.selections.newest_anchor().head().to_offset(&snapshot);
            if let Some(start) = head.0.checked_sub(text.len()).map(MultiBufferOffset)
                && snapshot.contains_str_at(start, text)
                && can_start_markdown_slash(&snapshot, start)
            {
                self.markdown_slash_menu = Some(SlashMenu {
                    start: snapshot.anchor_before(start),
                    end: snapshot.anchor_after(head),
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
        if !menu.start.is_valid(&snapshot) || !menu.end.is_valid(&snapshot) {
            return None;
        }
        let start = menu.start.to_offset(&snapshot);
        let end = selection.head().to_offset(&snapshot);
        if end != menu.end.to_offset(&snapshot)
            || end <= start
            || end.0 - start.0 > 100
            || start.to_point(&snapshot).row != end.to_point(&snapshot).row
        {
            return None;
        }
        let typed = snapshot.text_for_range(start..end).collect::<String>();
        let query = typed.strip_prefix(['/', '、', '／'])?;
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
        let selection = *self.selections.newest_anchor();
        let mut range = selection.start.to_offset(&snapshot)..selection.end.to_offset(&snapshot);
        if slash {
            let Some((typed, matches, _)) = self.markdown_slash_state(cx) else {
                return;
            };
            if !matches.iter().any(|item| item.name == command.name) {
                return;
            }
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
        let (new_text, after) = match command.format {
            Inline(left, right, _) => {
                let (body, marks) = inline_selection(&snapshot, range.clone(), left, right);
                if body.is_empty() && !range.is_empty() {
                    return;
                }
                range = body;
                let selected: String = snapshot.text_for_range(range.clone()).collect();
                let start = range.start.0;
                let end = range.end.0;
                if let Some((before, after)) = marks {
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
                let selected: String = snapshot.text_for_range(range.clone()).collect();
                let lines = selected
                    .split('\n')
                    .enumerate()
                    .map(|(index, line)| {
                        let body = line.trim_start_matches([' ', '\t']);
                        let indent = &line[..line.len() - body.len()];
                        let (body, task) = markdown_line_body(body);
                        if prefix == "1. " {
                            format!("{indent}{}. {body}", index + 1)
                        } else if prefix == "- [ ] "
                            && let Some(task) = task
                        {
                            format!("{indent}- {task} {body}")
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
                let selected: String = snapshot.text_for_range(range.clone()).collect();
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
                let first = MultiBufferOffset(start + after.start);
                let last = MultiBufferOffset(start + after.end);
                s.select_ranges([if selection.reversed {
                    last..first
                } else {
                    first..last
                }])
            });
        });
    }

    fn writing_command_target(&self, cx: &App) -> (Anchor, Anchor, usize) {
        let selection = self.selections.newest_anchor();
        (
            selection.start,
            selection.end,
            self.buffer.read(cx).read(cx).edit_count(),
        )
    }

    pub(super) fn markdown_submenus(
        &self,
        menu: ContextMenu,
        editor: WeakEntity<Self>,
        cx: &App,
    ) -> ContextMenu {
        let menu =
            crate::markdown_table::append_markdown_table_menu(self, editor.clone(), menu, cx);
        let target = self.writing_command_target(cx);
        let snapshot = self.buffer.read(cx).read(cx);
        let range = target.0.to_offset(&snapshot)..target.1.to_offset(&snapshot);
        [
            ("Format Text", IconName::Font),
            ("Turn Into", IconName::ArrowRightLeft),
            ("Insert", IconName::Plus),
            ("Diagrams", IconName::Flowchart),
        ]
        .into_iter()
        .fold(menu, |menu, (group, icon)| {
            let editor = editor.clone();
            let commands = WRITING_COMMANDS
                .iter()
                .filter(|command| command.group() == group)
                .map(|command| (command, command.active(&snapshot, &range)))
                .collect::<Vec<_>>();
            menu.submenu_with_icon(ui::t(group), icon, move |mut menu, _, _| {
                for &(command, active) in &commands {
                    let editor = editor.clone();
                    let mut entry =
                        ui::ContextMenuEntry::new(ui::t(command.name)).icon(command.icon);
                    if let Some(active) = active {
                        entry = entry.toggle(IconPosition::End, active);
                    }
                    let apply = move |window: &mut Window, cx: &mut App| {
                        if let Some(editor) = editor.upgrade() {
                            editor.update(cx, |editor, cx| {
                                if editor.writing_command_target(cx) == target {
                                    editor.apply_writing_command(command, false, window, cx);
                                }
                            });
                        }
                    };
                    menu = menu.item(if let Some(action) = command.action() {
                        entry.handler_for_action(Box::new(action), apply)
                    } else {
                        entry.handler(apply)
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

    pub fn track_markdown_document_menu(
        &mut self,
        menu: &Entity<ContextMenu>,
        cx: &mut Context<Self>,
    ) {
        // The owning document opens its menu outside this excerpt's dispatch tree.
        // Do not wait for the menu to take keyboard focus two frames later.
        self.markdown_document_menu = Some(menu.downgrade());
        cx.notify();
    }

    pub(super) fn render_markdown_tools(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<(AnyElement, bool)> {
        if !self.is_focused(window)
            || self.mouse_context_menu.is_some()
            || self
                .markdown_document_menu
                .as_ref()
                .and_then(WeakEntity::upgrade)
                .is_some()
            || !self.can_use_markdown_tools(cx)
        {
            return None;
        }
        let target = self.writing_command_target(cx);
        let focus = self.focus_handle(cx);
        if let Some((_, commands, index)) = self.markdown_slash_state(cx) {
            let mut menu = v_flex()
                .id("markdown-slash-menu")
                .role(gpui::Role::ListBox)
                .aria_label(ui::t("Markdown commands"))
                .occlude()
                .p_1()
                .w(px(264.).min((window.viewport_size().width - px(16.)).max(px(1.))))
                .max_h(px(268.).min(window.viewport_size().height * 0.7))
                .overflow_y_scroll()
                .track_scroll(&self.markdown_slash_menu.as_ref()?.scroll)
                .elevation_2(cx);
            if commands.is_empty() {
                menu = menu.child(
                    div()
                        .p_2()
                        .child(Label::new(ui::t("No matching commands")).color(Color::Muted)),
                );
            }
            let grouped = commands.len() == WRITING_COMMANDS.len();
            let mut last_group = None;
            for (row, command) in commands.into_iter().enumerate() {
                let group = command.group();
                let selected = row == index;
                let item = h_flex()
                    .id(command.name)
                    .debug_selector(move || format!("markdown-slash-{}", command.name))
                    .role(gpui::Role::ListBoxOption)
                    .aria_label(ui::t(command.name))
                    .aria_selected(selected)
                    .flex_none()
                    .min_w_0()
                    .gap_2()
                    .px_2()
                    .py_1()
                    .rounded_sm()
                    .cursor_pointer()
                    .when(selected, |row| {
                        row.aria_active_descendant()
                            .bg(cx.theme().colors().element_selected)
                    })
                    .when(!selected, |row| {
                        row.hover(|row| row.bg(cx.theme().colors().element_hover))
                    })
                    .on_mouse_down(MouseButton::Left, |_, window, cx| {
                        window.prevent_default();
                        cx.stop_propagation();
                    })
                    .on_click(cx.listener(move |editor, _, window, cx| {
                        if editor.is_focused(window) && editor.writing_command_target(cx) == target
                        {
                            editor.apply_writing_command(command, true, window, cx);
                        }
                    }))
                    .child(Icon::new(command.icon).color(if selected {
                        Color::Accent
                    } else {
                        Color::Muted
                    }))
                    .child(
                        div()
                            .min_w_0()
                            .flex_1()
                            .child(Label::new(ui::t(command.name)).truncate()),
                    )
                    .when(selected && KeyBinding::default_visibility(cx), |row| {
                        row.child(KeyBinding::for_action_in(&Newline, &focus, cx))
                    });
                // ScrollHandle indexes direct children. Keep a header with its first command.
                menu = menu.child(
                    v_flex()
                        .flex_none()
                        .when(grouped && last_group != Some(group), |row| {
                            row.child(
                                div().px_2().py_1().child(
                                    Label::new(ui::t(group))
                                        .size(LabelSize::Small)
                                        .color(Color::Muted),
                                ),
                            )
                        })
                        .child(item),
                );
                last_group = Some(group);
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
            .role(gpui::Role::Toolbar)
            .aria_label(ui::t("Format Text"))
            .debug_selector(|| "markdown-selection-toolbar".into())
            .occlude()
            .gap(px(2.))
            .p_1()
            .elevation_2(cx);
        for command in WRITING_COMMANDS {
            let Inline(left, right, action) = command.format else {
                continue;
            };
            if matches!(
                action,
                Some(ToggleFormat::InlineCode | ToggleFormat::Superscript)
            ) {
                toolbar = toolbar.child(div().mx_0p5().h_4().child(ui::Divider::vertical()));
            }
            let focus = focus.clone();
            toolbar = toolbar.child(
                IconButton::new(command.name, command.icon)
                    .shape(IconButtonShape::Square)
                    .icon_size(IconSize::Medium)
                    .aria_label(ui::t(command.name))
                    .toggle_state(command.active(&snapshot, &range).unwrap_or(false))
                    .selected_style(ButtonStyle::Tinted(ui::TintColor::Accent))
                    .tooltip(move |_, cx| {
                        let example = format!("{left}{}{right}", ui::t("Selected text"));
                        Tooltip::with_meta_in(
                            ui::t(command.name),
                            action.as_ref().map(|action| action as &dyn Action),
                            example,
                            &focus,
                            cx,
                        )
                    })
                    .on_click(cx.listener(move |editor, _, window, cx| {
                        if editor.is_focused(window)
                            && editor.selections.pending_anchor().is_none()
                            && editor.writing_command_target(cx) == target
                        {
                            editor.apply_writing_command(command, false, window, cx);
                        }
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

fn can_start_markdown_slash(snapshot: &MultiBufferSnapshot, start: MultiBufferOffset) -> bool {
    if snapshot
        .reversed_chars_at(start)
        .next()
        .is_some_and(|c| !c.is_whitespace())
        || in_markdown_literal(snapshot, start)
    {
        return false;
    }
    let point = start.to_point(snapshot);
    let prefix = snapshot
        .text_for_range(Point::new(point.row, 0)..point)
        .collect::<String>();
    if prefix.trim().is_empty() && (prefix.contains('\t') || prefix.len() >= 4) {
        return false;
    }
    // The inline Markdown grammar can still be loading when the block grammar is ready.
    let mut bytes = prefix.bytes().peekable();
    let mut fence = 0;
    while let Some(byte) = bytes.next() {
        if byte == b'\\' && fence == 0 {
            bytes.next();
        } else if byte == b'`' {
            let mut width = 1;
            while bytes.next_if_eq(&b'`').is_some() {
                width += 1;
            }
            if fence == 0 {
                fence = width;
            } else if width == fence {
                fence = 0;
            }
        }
    }
    fence == 0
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

fn inline_selection(
    snapshot: &MultiBufferSnapshot,
    mut range: Range<MultiBufferOffset>,
    left: &str,
    right: &str,
) -> (Range<MultiBufferOffset>, Option<(usize, usize)>) {
    if left != "`" && !range.is_empty() {
        // Emphasis adjacent to whitespace does not delimit text in CommonMark.
        for character in snapshot.chars_at(range.start) {
            if range.is_empty() || !character.is_whitespace() {
                break;
            }
            range.start += character.len_utf8();
        }
        for character in snapshot.reversed_chars_at(range.end) {
            if range.is_empty() || !character.is_whitespace() {
                break;
            }
            range.end -= character.len_utf8();
        }
    }
    if let Some(widths) = mark_widths(snapshot, &range, left, right) {
        return (range, Some(widths));
    }
    // Source selections may include the delimiters. Keep adjacent runs such as
    // **one** and **two** intact when they form two separate spans.
    if range.end.0 - range.start.0 > left.len() + right.len()
        && snapshot.contains_str_at(range.start, left)
        && snapshot.contains_str_at(range.end - right.len(), right)
    {
        let inner = range.start + left.len()..range.end - right.len();
        if let Some(widths) = mark_widths(snapshot, &inner, left, right)
            && !snapshot
                .text_for_range(inner.clone())
                .collect::<String>()
                .contains(left)
        {
            return (inner, Some(widths));
        }
    }
    (range, None)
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
        || snapshot
            .reversed_chars_at(range.start - left.len())
            .take_while(|c| *c == '\\')
            .count()
            % 2
            == 1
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

fn markdown_line_body(line: &str) -> (&str, Option<&str>) {
    let hashes = line.bytes().take_while(|b| *b == b'#').count();
    if (1..=6).contains(&hashes)
        && let Some(rest) = line[hashes..].strip_prefix([' ', '\t'])
    {
        return (rest, None);
    }
    if let Some(rest) = line.strip_prefix('>') {
        return (rest.strip_prefix([' ', '\t']).unwrap_or(rest), None);
    }
    let digits = line.bytes().take_while(u8::is_ascii_digit).count();
    let list = if (1..=9).contains(&digits) {
        line[digits..].strip_prefix(['.', ')'])
    } else {
        line.strip_prefix(['-', '*', '+'])
    };
    let Some(body) = list.and_then(|text| text.strip_prefix([' ', '\t'])) else {
        return (line, None);
    };
    for task in ["[ ]", "[x]", "[X]"] {
        if let Some(rest) = body.strip_prefix(task)
            && let Some(text) = rest.strip_prefix([' ', '\t'])
        {
            return (text, Some(task));
        }
    }
    (body, None)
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
    async fn test_markdown_slash_requires_a_complete_query(cx: &mut TestAppContext) {
        init_test(cx, |_| {});
        let mut cx = EditorTestContext::new(cx).await;
        cx.update_editor(|editor, window, cx| {
            editor.set_markdown_writing_surface(true);
            editor.handle_input("/", window, cx);
            editor.handle_input("table", window, cx);
        });
        cx.set_selections_state("/taˇble");
        cx.update_editor(|editor, window, cx| {
            assert!(!editor.markdown_slash_accept(window, cx));
        });
        cx.assert_editor_state("/taˇble");

        cx.set_state("ˇ");
        cx.update_editor(|editor, window, cx| {
            editor.handle_input("/", window, cx);
            editor.handle_input("无结果", window, cx);
            let (_, commands, _) = editor.markdown_slash_state(cx).expect("empty menu");
            assert!(commands.is_empty());
            assert!(!editor.markdown_slash_accept(window, cx));
            assert!(editor.markdown_slash_state(cx).is_none());
        });
        cx.assert_editor_state("/无结果ˇ");
    }

    #[gpui::test]
    async fn test_markdown_slash_skips_code_and_paths(cx: &mut TestAppContext) {
        init_test(cx, |_| {});
        let mut cx = EditorTestContext::new(cx).await;
        cx.update_buffer(|buffer, cx| buffer.set_language(Some(language::markdown_lang()), cx));
        for text in [
            "https:ˇ",
            "目录ˇ",
            "    ˇ",
            "```rust\nˇ\n```",
            "命令 `echo ˇ`",
            "命令 ``echo ` ˇ``",
        ] {
            cx.set_state(text);
            cx.run_until_parked();
            cx.update_editor(|editor, window, cx| {
                editor.handle_input("/", window, cx);
                editor.handle_input("h2", window, cx);
                assert!(editor.markdown_slash_state(cx).is_none(), "{text}");
            });
            cx.assert_editor_state(&text.replace('ˇ', "/h2ˇ"));
        }
    }

    #[gpui::test]
    async fn test_markdown_inline_boundaries_and_direction(cx: &mut TestAppContext) {
        init_test(cx, |_| {});
        let mut cx = EditorTestContext::new(cx).await;
        for (initial, bold, plain) in [
            ("«ˇ 中文🦀  »", " **«ˇ中文🦀»**  ", " «ˇ中文🦀»  "),
            ("«中文\nˇ»", "**«中文ˇ»**\n", "«中文ˇ»\n"),
            ("«**中文**ˇ»", "«中文ˇ»", "**«中文ˇ»**"),
            ("*«中文ˇ»*", "***«中文ˇ»***", "*«中文ˇ»*"),
        ] {
            cx.set_state(initial);
            cx.update_editor(|editor, window, cx| {
                editor.set_markdown_writing_surface(true);
                editor.toggle_markdown_format(&ToggleFormat::Bold, window, cx);
            });
            cx.assert_editor_state(bold);
            cx.update_editor(|editor, window, cx| {
                editor.toggle_markdown_format(&ToggleFormat::Bold, window, cx);
            });
            cx.assert_editor_state(plain);
        }
    }

    #[gpui::test]
    async fn test_markdown_list_conversion_preserves_tasks(cx: &mut TestAppContext) {
        init_test(cx, |_| {});
        let mut cx = EditorTestContext::new(cx).await;
        cx.set_state("«* [x] 完成\n  + [ ] 待办\n3) [X] 校对\nˇ»后文");
        cx.update_editor(|editor, window, cx| {
            editor.set_markdown_writing_surface(true);
            editor.apply_writing_command(named("Task List"), false, window, cx);
        });
        cx.assert_editor_state("- [x] 完成\n  - [ ] 待办\n- [X] 校对ˇ\n后文");
        cx.set_state("«* [x] 完成\n  + [ ] 待办\n3) [X] 校对\nˇ»后文");
        cx.update_editor(|editor, window, cx| {
            editor.apply_writing_command(named("Numbered List"), false, window, cx);
        });
        cx.assert_editor_state("1. 完成\n  2. 待办\n3. 校对ˇ\n后文");
        cx.update_editor(|editor, window, cx| editor.undo(&Undo, window, cx));
        cx.assert_editor_state("«* [x] 完成\n  + [ ] 待办\n3) [X] 校对\nˇ»后文");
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
        for query in ["标题2", "bt2", "H2"] {
            cx.set_state("ˇ");
            cx.update_editor(|editor, window, cx| {
                editor.handle_input("／", window, cx);
                editor.handle_input(query, window, cx);
                editor.tab(&Tab, window, cx);
            });
            cx.assert_editor_state("## ˇ");
        }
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
        let bold = cx.debug_bounds("ICON-FontWeight").expect("bold button");
        cx.simulate_click(bold.center(), gpui::Modifiers::none());
        cx.assert_editor_state("**«一段文字ˇ»**");

        let point = cx.display_point("**一ˇ段文字**");
        let menu = cx.update_editor(|editor, window, cx| {
            crate::mouse_context_menu::deploy_context_menu(editor, None, point, window, cx);
            editor
                .mouse_context_menu
                .as_ref()
                .expect("writing menu")
                .context_menu
                .clone()
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("markdown-selection-toolbar").is_none());
        menu.update_in(&mut *cx, |menu, window, cx| {
            menu.select_first(&menu::SelectFirst, window, cx);
            menu.select_submenu_child(&menu::SelectChild, window, cx);
        });
        cx.run_until_parked();
        cx.dispatch_action(menu::Confirm);
        cx.assert_editor_state("«一段文字ˇ»");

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
