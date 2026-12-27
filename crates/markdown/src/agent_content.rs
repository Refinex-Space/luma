use super::*;

const CODE_PREVIEW_LINES: usize = 12;

pub(super) fn control_id(
    markdown: &Entity<Markdown>,
    action: &'static str,
    offset: usize,
) -> ElementId {
    ElementId::NamedChild(
        Arc::new(ElementId::from((action, markdown.entity_id()))),
        offset.to_string().into(),
    )
}

pub(super) fn control(
    markdown: &Entity<Markdown>,
    action: &'static str,
    offset: usize,
    icon: IconName,
    label: &'static str,
    on_click: impl Fn(&mut Window, &mut App) + 'static,
) -> Div {
    div()
        .debug_selector(move || format!("{action}-{offset}"))
        .child(
            IconButton::new(control_id(markdown, action, offset), icon)
                .icon_size(IconSize::Small)
                .tab_index(0_isize)
                .icon_color(Color::Muted)
                .aria_label(label)
                .tooltip(Tooltip::text(label))
                .on_click(move |_, window, cx| {
                    cx.stop_propagation();
                    on_click(window, cx);
                }),
        )
}

impl ParsedMarkdown {
    fn agent_code_contents(&self, event_index: usize) -> Option<SharedString> {
        let (range, MarkdownEvent::Start(MarkdownTag::CodeBlock { kind, metadata })) =
            self.events.get(event_index)?
        else {
            return None;
        };
        // Pulldown normalizes CRLF. Only a flush-left top-level fence can be sliced verbatim:
        // nested blocks must drop list indentation and quote markers using the parsed events.
        if !matches!(kind, CodeBlockKind::Indented)
            && event_index
                .checked_sub(1)
                .and_then(|index| self.events.get(index))
                .is_some_and(|(_, event)| matches!(event, MarkdownEvent::RootStart))
            && (range.start == 0 || self.source.get(..range.start)?.ends_with('\n'))
            && self.source.get(range.clone())?.contains('\n')
        {
            return self
                .source
                .get(metadata.content_range.clone())
                .map(SharedString::new);
        }
        let mut code = String::new();
        for (range, event) in self.events.iter().skip(event_index + 1) {
            match event {
                MarkdownEvent::Text => code.push_str(self.source.get(range.clone())?),
                MarkdownEvent::SubstitutedText(text) => code.push_str(text),
                MarkdownEvent::End(MarkdownTagEnd::CodeBlock) => break,
                _ => {}
            }
        }
        Some(code.into())
    }
}

impl MarkdownElement {
    pub(super) fn agent_controls(&self) -> Option<&OpenCodeCallback> {
        if self.style.prevent_mouse_interaction
            || !matches!(self.code_block_renderer, CodeBlockRenderer::Default { copy_button_visibility, .. } if copy_button_visibility != CopyButtonVisibility::Hidden)
        {
            return None;
        }
        self.open_agent_code.as_ref()
    }

    pub(super) fn agent_code_header(
        &self,
        open_code: OpenCodeCallback,
        index: usize,
        kind: &CodeBlockKind,
        range: Range<usize>,
        metadata: &CodeBlockMetadata,
        cx: &App,
    ) -> (Div, bool) {
        let offset = range.start;
        let markdown = self.markdown.read(cx);
        let parsed = markdown.parsed_markdown.clone();
        let wrapped = markdown.is_code_block_wrapped(offset);
        let expanded = markdown.expanded_code_blocks.contains(&offset);
        // The enclosing tool viewport scrolls to matches using the full block's layout.
        // A clipped code body would make its last rows unreachable during search.
        let has_match = markdown
            .search_highlights()
            .iter()
            .take_while(|hit| hit.start < range.end)
            .any(|hit| hit.end > range.start);
        let can_expand = !has_match
            && (metadata.line_count > CODE_PREVIEW_LINES
                || (wrapped && metadata.content_range.len() > 384)
                || (matches!(kind, CodeBlockKind::Indented)
                    && parsed.source.get(range.clone()).is_some_and(|code| {
                        code.lines().take(CODE_PREVIEW_LINES + 1).count() > CODE_PREVIEW_LINES
                    })));
        let language = match kind {
            CodeBlockKind::FencedSrc(path) => SharedString::from(path.path.clone()),
            CodeBlockKind::FencedLang(name) => name.clone(),
            _ => ui::t("Plain text").into(),
        };
        let contents = {
            let markdown = self.markdown.clone();
            move |cx: &App| {
                let current = markdown.read(cx);
                if current.source.get(range.clone())? != parsed.source.get(range.clone())? {
                    return None;
                }
                parsed.agent_code_contents(index)
            }
        };
        let row = h_flex()
            .debug_selector(move || format!("markdown-code-language-{offset}"))
            .w_full()
            .min_w_0()
            .mb_1()
            .gap_0p5()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(
                div().min_w_0().flex_1().child(
                    Label::new(language)
                        .size(LabelSize::Small)
                        .color(Color::Muted)
                        .truncate(),
                ),
            )
            .when(can_expand, |row| {
                let markdown = self.markdown.clone();
                let (icon, label) = if expanded {
                    (IconName::ChevronUp, ui::t("Collapse code block"))
                } else {
                    (IconName::ChevronDown, ui::t("Expand code block"))
                };
                row.child(control(
                    &self.markdown,
                    "agent-code-expand",
                    offset,
                    icon,
                    label,
                    move |_, cx| {
                        markdown.update(cx, |markdown, cx| {
                            if !markdown.expanded_code_blocks.remove(&offset) {
                                markdown.expanded_code_blocks.insert(offset);
                            }
                            cx.notify();
                        })
                    },
                ))
            })
            .child(control(
                &self.markdown,
                "agent-code-wrap",
                offset,
                if wrapped {
                    IconName::TextUnwrap
                } else {
                    IconName::TextWrap
                },
                if wrapped {
                    ui::t("Unwrap Content")
                } else {
                    ui::t("Wrap Content")
                },
                {
                    let markdown = self.markdown.clone();
                    move |_, cx| {
                        markdown.update(cx, |markdown, cx| {
                            markdown.toggle_code_block_wrap(offset);
                            cx.notify();
                        })
                    }
                },
            ))
            .child(control(
                &self.markdown,
                "agent-code-open",
                offset,
                IconName::FileCode,
                ui::t("Open code in editor"),
                {
                    let contents = contents.clone();
                    move |window, cx| {
                        if let Some(code) = contents(cx) {
                            open_code(code, window, cx);
                        }
                    }
                },
            ))
            .child(control(
                &self.markdown,
                "agent-code-copy",
                offset,
                IconName::Copy,
                ui::t("Copy Code"),
                move |_, cx| {
                    if let Some(code) = contents(cx) {
                        cx.write_to_clipboard(ClipboardItem::new_string(code.to_string()));
                    }
                },
            ));
        (row, can_expand && !expanded)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::TestAppContext;

    struct Conversation {
        markdown: Entity<Markdown>,
        opened: Rc<std::cell::RefCell<Option<SharedString>>>,
        inspected: Rc<Cell<bool>>,
    }

    impl Render for Conversation {
        fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let opened = self.opened.clone();
            let inspected = self.inspected.clone();
            div().size_full().child(
                MarkdownElement::new(
                    self.markdown.clone(),
                    MarkdownStyle::themed(MarkdownFont::Agent, window, cx),
                )
                .agent_content(move |code, _, _| *opened.borrow_mut() = Some(code))
                .on_image_click(move |image, _, _, _| {
                    inspected.set(matches!(image, ImageSource::Render(_)))
                }),
            )
        }
    }

    fn conversation<'a>(
        markdown: &Entity<Markdown>,
        cx: &'a mut TestAppContext,
    ) -> (Entity<Conversation>, &'a mut gpui::VisualTestContext) {
        let (view, cx) = cx.add_window_view(|_, cx| {
            cx.observe(markdown, |_, _, cx| cx.notify()).detach();
            Conversation {
                markdown: markdown.clone(),
                opened: Rc::default(),
                inspected: Rc::default(),
            }
        });
        cx.simulate_resize(size(px(320.), px(980.)));
        cx.run_until_parked();
        (view, cx)
    }

    fn click(cx: &mut gpui::VisualTestContext, selector: &'static str) {
        let bounds = cx
            .debug_bounds(selector)
            .unwrap_or_else(|| panic!("missing {selector}"));
        assert!(
            bounds.left() >= px(0.) && bounds.right() <= px(320.),
            "{selector} {bounds:?}"
        );
        cx.simulate_mouse_move(bounds.center(), None, gpui::Modifiers::none());
        cx.simulate_click(bounds.center(), gpui::Modifiers::none());
        cx.run_until_parked();
    }

    #[gpui::test]
    fn agent_code_preserves_fence_body_and_editor_target(cx: &mut TestAppContext) {
        let code = "    run(测试);\r\n".repeat(28);
        let markdown = message(&format!("~~~src/main.rs\r\n{code}"), cx);
        let (view, cx) = conversation(&markdown, cx);
        let short = cx
            .debug_bounds("markdown-code-body-0")
            .expect("partial fence");
        click(cx, "agent-code-wrap-0");
        click(cx, "agent-code-expand-0");
        let expanded = cx.debug_bounds("markdown-code-body-0").expect("expanded");
        assert!(expanded.size.height > short.size.height);
        markdown.update(cx, |markdown, cx| markdown.append("~~~", cx));
        cx.run_until_parked();
        assert_eq!(cx.debug_bounds("markdown-code-body-0"), Some(expanded));
        markdown.read_with(cx, |markdown, _| {
            assert!(markdown.is_code_block_wrapped(0));
            assert!(markdown.expanded_code_blocks.contains(&0));
        });
        click(cx, "agent-code-copy-0");
        assert_eq!(
            cx.read_from_clipboard().and_then(|item| item.text()),
            Some(code.clone())
        );
        click(cx, "agent-code-open-0");
        view.read_with(cx, |view, _| {
            assert_eq!(view.opened.borrow().as_deref(), Some(code.as_str()))
        });
        click(cx, "agent-code-expand-0");
        assert_eq!(
            cx.debug_bounds("markdown-code-body-0")
                .expect("collapsed")
                .size
                .height,
            short.size.height
        );
    }

    #[gpui::test]
    fn agent_code_search_reveals_collapsed_matches_temporarily(cx: &mut TestAppContext) {
        let source = format!("~~~text\n{}final-match\n~~~", "output line\n".repeat(599));
        let last = source.find("final-match").expect("last match");
        let markdown = message(&source, cx);
        let (_view, cx) = conversation(&markdown, cx);
        let collapsed = cx.debug_bounds("markdown-code-body-0").expect("preview");
        markdown.update(cx, |markdown, cx| {
            markdown.set_search_highlights(vec![last..last + "final-match".len()], Some(0), cx);
        });
        cx.run_until_parked();
        let full = cx
            .debug_bounds("markdown-code-body-0")
            .expect("matches visible");
        assert!(full.size.height > collapsed.size.height * 10.);
        assert!(cx.debug_bounds("agent-code-expand-0").is_none());
        markdown.update(cx, |markdown, cx| markdown.clear_search_highlights(cx));
        cx.run_until_parked();
        assert_eq!(cx.debug_bounds("markdown-code-body-0"), Some(collapsed));
    }

    #[gpui::test]
    fn agent_table_fills_the_response_and_reflows_after_resize(cx: &mut TestAppContext) {
        let markdown = message(
            "| 模块 | 技术选型 |\n| --- | --- |\n| 桌面端 | Tauri 2 + React + TypeScript |",
            cx,
        );
        let (_view, cx) = conversation(&markdown, cx);
        for width in [520., 960., 320., 280., 640.] {
            cx.simulate_resize(size(px(width), px(720.)));
            cx.run_until_parked();
            let table = cx.debug_bounds("markdown_table").expect("response table");
            let left = cx
                .debug_bounds("markdown_table_header_cell_0")
                .expect("left");
            let right = cx
                .debug_bounds("markdown_table_header_cell_1")
                .expect("right");
            let cell = cx.debug_bounds("markdown_table_cell_0_1").expect("value");
            assert!(
                (table.size.width - px(width)).abs() <= px(1.),
                "{table:?} at {width}"
            );
            assert!((table.left() - left.left()).abs() <= px(2.));
            assert!((right.left() - left.right()).abs() <= px(1.));
            assert!(
                (right.right() - table.right()).abs() <= px(2.),
                "{right:?} {table:?}"
            );
            assert_eq!(cell.left(), right.left());
            assert_eq!(cell.right(), right.right());
        }
    }

    #[gpui::test]
    fn agent_table_selection_exports_and_scrolls_inside_its_block(cx: &mut TestAppContext) {
        let source = "| 名称 | 值 | Status | 空 | 说明 |\n| --- | ---: | --- | --- | --- |\n| A\\|B | 23 | `x\\|y` | | 中文 |\n| 第二行";
        let markdown = message(source, cx);
        let (_view, cx) = conversation(&markdown, cx);
        let before = cx
            .debug_bounds("markdown_table_header_cell_0")
            .expect("first column");
        let table = cx.debug_bounds("markdown_table").expect("bounded table");
        assert!(table.size.width <= px(320.));
        let next = cx
            .debug_bounds("markdown_table_header_cell_1")
            .expect("second column");
        assert!(
            next.left() >= before.right() - px(1.),
            "{before:?} {next:?}"
        );
        assert!(
            cx.debug_bounds("markdown_table_header_cell_4")
                .expect("last column")
                .right()
                > table.right()
        );
        let tail = " | 4 | ok | | ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz |";
        markdown.update(cx, |markdown, cx| markdown.append(tail, cx));
        cx.run_until_parked();
        assert_eq!(
            cx.debug_bounds("markdown_table_header_cell_0"),
            Some(before)
        );
        click(cx, "agent-table-markdown-0");
        assert_eq!(
            cx.read_from_clipboard().and_then(|item| item.text()),
            Some(format!("{source}{tail}"))
        );
        click(cx, "agent-table-tsv-0");
        assert_eq!(
            cx.read_from_clipboard()
                .and_then(|item| item.text())
                .as_deref(),
            Some(
                "名称\t值\tStatus\t空\t说明\nA|B\t23\tx|y\t\t中文\n第二行\t4\tok\t\tABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz"
            )
        );
        click(cx, "agent-table-select-0");
        click(cx, "markdown_table_cell_0_0");
        cx.simulate_keystrokes("shift-right shift-down");
        click(cx, "agent-table-tsv-0");
        assert_eq!(
            cx.read_from_clipboard()
                .and_then(|item| item.text())
                .as_deref(),
            Some("A|B\t23\n第二行\t4")
        );
        click(cx, "agent-table-markdown-0");
        assert_eq!(
            cx.read_from_clipboard()
                .and_then(|item| item.text())
                .as_deref(),
            Some("| A\\|B | 23 |\n| --- | ---: |\n| 第二行 | 4 |")
        );
        cx.simulate_keystrokes("escape");
        markdown.read_with(cx, |markdown, _| assert!(markdown.selected_cells.is_none()));
        click(cx, "agent-table-zoom-0");
        assert!(
            cx.debug_bounds("markdown_table_header_cell_0")
                .expect("enlarged")
                .size
                .width
                > before.size.width
        );
        click(cx, "agent-table-zoom-0");
        cx.simulate_event(gpui::ScrollEvent {
            position: before.center(),
            delta: gpui::ScrollDelta::Pixels(point(px(-96.), px(0.))),
            modifiers: gpui::Modifiers::none(),
            touch_phase: gpui::TouchPhase::Moved,
            source: gpui::ScrollSource::Pointer,
        });
        cx.run_until_parked();
        assert!(
            cx.debug_bounds("markdown_table_header_cell_0")
                .expect("scrolled")
                .left()
                < before.left()
        );
        let after = cx.debug_bounds("markdown_table").expect("table");
        assert_eq!(after.origin, table.origin);
        assert_eq!(after.size.width, table.size.width);
    }

    #[gpui::test]
    fn agent_diagram_waits_for_fence_then_switches_copies_and_pans(cx: &mut TestAppContext) {
        let source = "flowchart LR\n Shopping --> Checkout --> Payment --> Delivery --> Received";
        let markdown = message(&format!("~~~mermaid\n{source}\n"), cx);
        let (view, cx) = conversation(&markdown, cx);
        assert!(cx.debug_bounds("mermaid-preview-0").is_none());
        assert!(cx.debug_bounds("agent-code-copy-0").is_some());
        markdown.update(cx, |markdown, cx| markdown.append("~~~", cx));
        cx.run_until_parked();
        assert!(cx.debug_bounds("mermaid-preview-0").is_some());
        cx.update(|window, cx| window.simulate_next_frame(cx));
        cx.run_until_parked();
        let scroll = markdown.update(cx, |markdown, _| markdown.mermaid_scroll_handle(0));
        assert!(scroll.max_offset().x <= px(1.), "first preview must fit");
        click(cx, "mermaid-source-0");
        assert!(cx.debug_bounds("mermaid-preview-0").is_none());
        click(cx, "agent-mermaid-copy-0");
        assert_eq!(
            cx.read_from_clipboard()
                .and_then(|item| item.text())
                .as_deref(),
            Some(source)
        );
        click(cx, "mermaid-diagram-0");
        click(cx, "agent-mermaid-inspect-0");
        view.read_with(cx, |view, _| assert!(view.inspected.get()));
        for _ in 0..4 {
            click(cx, "agent-mermaid-zoom-in-0");
        }
        markdown.read_with(cx, |markdown, _| {
            assert!(markdown.mermaid_zoom_level(0) > 1.)
        });
        let center = cx
            .debug_bounds("mermaid-preview-0")
            .expect("preview")
            .center();
        let left = center - point(px(54.), px(0.));
        cx.simulate_mouse_down(center, MouseButton::Left, gpui::Modifiers::none());
        cx.simulate_mouse_move(left, MouseButton::Left, gpui::Modifiers::none());
        cx.simulate_mouse_up(left, MouseButton::Left, gpui::Modifiers::none());
        cx.run_until_parked();
        let scroll = markdown.update(cx, |markdown, _| markdown.mermaid_scroll_handle(0));
        assert!(scroll.offset().x < px(0.));
        click(cx, "agent-mermaid-fit-0");
        markdown.read_with(cx, |markdown, _| {
            assert!(markdown.mermaid_zoom_level(0) < 1.)
        });
        cx.executor().advance_clock(MERMAID_ZOOM_DEBOUNCE);
        cx.run_until_parked();
        assert!(cx.debug_bounds("mermaid-preview-0").is_some());
        assert_eq!(scroll.offset().x, px(0.));
    }

    #[gpui::test]
    fn agent_damaged_diagram_replaces_pending_render_with_copyable_source(cx: &mut TestAppContext) {
        let markdown = message("~~~mermaid\nflowchart TD\n A --> B\n~~~", cx);
        let (_view, cx) = conversation(&markdown, cx);
        assert!(cx.debug_bounds("mermaid-preview-0").is_some());
        click(cx, "agent-mermaid-zoom-in-0");
        markdown.update(cx, |markdown, cx| {
            markdown.invalidate_mermaid_cache(cx);
            markdown.replace("~~~mermaid\nbad diagram\n~~~", cx);
        });
        cx.executor().advance_clock(MERMAID_ZOOM_DEBOUNCE);
        cx.run_until_parked();
        assert!(cx.debug_bounds("mermaid-error-0").is_some());
        assert!(cx.debug_bounds("mermaid-preview-0").is_none());
        assert!(cx.debug_bounds("agent-mermaid-inspect-0").is_none());
        click(cx, "agent-mermaid-copy-0");
        assert_eq!(
            cx.read_from_clipboard()
                .and_then(|item| item.text())
                .as_deref(),
            Some("bad diagram")
        );
        markdown.update(cx, |markdown, cx| {
            markdown.replace(
                format!("~~~mermaid\nflowchart TD\n{}~~~", " A --> B\n".repeat(400)),
                cx,
            )
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("mermaid-error-0").is_some());
        assert!(cx.debug_bounds("mermaid-preview-0").is_none());
        markdown.update(cx, |markdown, cx| {
            markdown.replace("~~~mermaid\nflowchart TD\n C --> D\n~~~", cx)
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("mermaid-preview-0").is_some());
        assert!(cx.debug_bounds("mermaid-error-0").is_none());
        click(cx, "agent-mermaid-copy-0");
        assert_eq!(
            cx.read_from_clipboard()
                .and_then(|item| item.text())
                .as_deref(),
            Some("flowchart TD\n C --> D")
        );
    }

    #[gpui::test]
    fn agent_mixed_prose_math_and_html_do_not_create_active_content(cx: &mut TestAppContext) {
        let markdown = message(
            "# 说明\n\n**测试。**继续 👍🏽 $x^2$ 和 [路径](C:/repo/OrderTest.java#L7)\n\n- [x] 已完成\n  - 复核\n\n> 重点 `code`[^a]\n\n[^a]: 说明\n\n<script>alert(1)</script>\n\n![bad](data:image/svg+xml;base64,PHN2Zy8+)",
            cx,
        );
        cx.run_until_parked();
        markdown.read_with(cx, |markdown, _| {
            let parsed = &markdown.parsed_markdown;
            assert!(parsed.html_blocks.is_empty());
            assert!(markdown.images_by_source_offset.is_empty());
            assert_eq!(parsed.formulas.len(), 1);
            assert!(parsed.formulas.values().all(Option::is_some));
            assert!(parsed.footnote_definitions.contains_key("a"));
            assert!(parsed.events.iter().any(|(_, event)| matches!(event, MarkdownEvent::TaskListMarker(true))));
            assert!(parsed.events.iter().any(|(_, event)| matches!(event, MarkdownEvent::Start(MarkdownTag::Strong))));
            assert!(parsed.events.iter().any(|(_, event)| matches!(event, MarkdownEvent::Start(MarkdownTag::Link { dest_url, .. }) if dest_url == "C:/repo/OrderTest.java#L7")));
        });
    }

    fn message(source: &str, cx: &mut TestAppContext) -> Entity<Markdown> {
        cx.update(|cx| {
            settings::init(cx);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
        });
        cx.new(|cx| {
            Markdown::new_with_options(
                source.to_owned().into(),
                None,
                None,
                MarkdownOptions {
                    agent_content: true,
                    allow_cjk_strong: true,
                    render_mermaid_diagrams: true,
                    render_metadata_blocks: true,
                    ..Default::default()
                },
                cx,
            )
        })
    }

    #[gpui::test]
    fn agent_waits_for_complete_links_and_rejects_active_content(cx: &mut TestAppContext) {
        let markdown = message("文档 [链接](https://example.org/查", cx);
        let destinations = |cx: &mut TestAppContext| {
            cx.run_until_parked();
            markdown.read_with(cx, |markdown, _| {
                markdown
                    .parsed_markdown
                    .events
                    .iter()
                    .filter_map(|(_, event)| {
                        if let MarkdownEvent::Start(MarkdownTag::Link { dest_url, .. }) = event {
                            Some(dest_url.to_string())
                        } else {
                            None
                        }
                    })
                    .collect::<Vec<_>>()
            })
        };
        assert!(destinations(cx).is_empty());
        markdown.update(cx, |markdown, cx| {
            markdown.append(
                "询) [不可信](JaVaScript:example) [x](data:text/plain,1)",
                cx,
            );
        });
        assert_eq!(destinations(cx), ["https://example.org/查询"]);
    }

    #[gpui::test]
    fn agent_coalesces_table_updates_before_publishing(cx: &mut TestAppContext) {
        let markdown = message("| 名称 | 状态 |\n", cx);
        cx.run_until_parked();
        markdown.read_with(cx, |markdown, _| {
            assert!(markdown.parsed_markdown.agent_tables.is_empty());
        });
        let published = Rc::new(std::cell::RefCell::new(Vec::new()));
        cx.update(|cx| {
            let published = published.clone();
            cx.observe(&markdown, move |markdown, cx| {
                published
                    .borrow_mut()
                    .push(markdown.read(cx).parsed_markdown.source.clone());
            })
            .detach();
        });
        markdown.update(cx, |markdown, cx| {
            markdown.append("| --- |", cx);
            markdown.append(" --- |\n| A |", cx);
            markdown.append(" 就绪 |", cx);
            assert!(markdown.source.ends_with("就绪 |"));
        });
        cx.run_until_parked();
        markdown.update(cx, |markdown, cx| {
            assert_eq!(
                published.borrow().as_slice(),
                std::slice::from_ref(&markdown.source)
            );
            assert_eq!(markdown.parsed_markdown.agent_tables.len(), 1);
            markdown.replace(markdown.source.clone(), cx);
            assert!(!markdown.has_pending_render());
        });
        let (_view, cx) = conversation(&markdown, cx);
        let initial = cx.debug_bounds("markdown_table").expect("late delimiter");
        markdown.update(cx, |markdown, cx| markdown.append("\n| B | 完成 |", cx));
        cx.run_until_parked();
        let expanded = cx.debug_bounds("markdown_table").expect("late row");
        assert_eq!(expanded.origin, initial.origin);
        assert!(expanded.size.height > initial.size.height);
        click(cx, "agent-table-tsv-0");
        assert_eq!(
            cx.read_from_clipboard()
                .and_then(|item| item.text())
                .as_deref(),
            Some("名称\t状态\nA\t就绪\nB\t完成")
        );
    }

    #[gpui::test]
    fn agent_reuses_stable_roots_across_delayed_diagram_and_correction(cx: &mut TestAppContext) {
        let table = "| Name | Status |\n| --- | --- |\n| A | ok |";
        let prefix = format!("{table}\n\n~~~mermaid\nflowchart TD\n A --> B\n");
        let markdown = message(&prefix, cx);
        let (_view, cx) = conversation(&markdown, cx);
        let previous = markdown.read_with(cx, |markdown, _| {
            assert!(markdown.parsed_markdown.mermaid_diagrams.is_empty());
            markdown
                .parsed_markdown
                .agent_tables
                .get(&0)
                .expect("table")
                .clone()
        });
        markdown.update(cx, |markdown, cx| {
            markdown.append("~~~\n\n旧结论", cx);
        });
        cx.run_until_parked();
        let offset = table.len() + 2;
        markdown.update(cx, |markdown, cx| {
            assert!(
                markdown
                    .parsed_markdown
                    .mermaid_diagrams
                    .contains_key(&offset)
            );
            assert!(
                markdown
                    .parsed_markdown
                    .agent_tables
                    .get(&0)
                    .is_some_and(|table| Arc::ptr_eq(&previous, table))
            );
            markdown.toggle_mermaid_tab(offset);
            markdown.enlarged_tables.insert(0);
            markdown.selection.start = 2;
            markdown.selection.end = 6;
            markdown.set_search_highlights(
                vec![2..6, prefix.len() + 5..markdown.source.len()],
                Some(0),
                cx,
            );
            markdown.reset(format!("{prefix}~~~\n\n新结论").into(), cx);
        });
        cx.run_until_parked();
        markdown.read_with(cx, |markdown, _| {
            assert!(markdown.parsed_markdown.source.ends_with("新结论"));
            assert!(
                markdown
                    .parsed_markdown
                    .agent_tables
                    .get(&0)
                    .is_some_and(|table| Arc::ptr_eq(&previous, table))
            );
            assert!(markdown.is_mermaid_showing_code(offset));
            assert!(markdown.enlarged_tables.contains(&0));
            assert_eq!(markdown.selected_source(), Some("Name"));
            assert_eq!(markdown.search_highlights(), &[2..6]);
            assert_eq!(markdown.active_search_highlight(), Some(0));
        });
        click(cx, "agent-table-markdown-0");
        assert_eq!(
            cx.read_from_clipboard()
                .and_then(|item| item.text())
                .as_deref(),
            Some(table)
        );
    }

    #[gpui::test]
    fn agent_does_not_publish_superseded_parse(cx: &mut TestAppContext) {
        let markdown = message("旧消息 [旧目标](https://example.org/old)", cx);
        let published = Rc::new(std::cell::RefCell::new(Vec::new()));
        cx.update(|cx| {
            let published = published.clone();
            cx.observe(&markdown, move |markdown, cx| {
                published
                    .borrow_mut()
                    .push(markdown.read(cx).parsed_markdown.source.clone());
            })
            .detach();
        });
        markdown.update(cx, |markdown, cx| markdown.replace("修订后的内容", cx));
        cx.run_until_parked();
        assert!(
            published
                .borrow()
                .iter()
                .all(|source| !source.contains("旧目标"))
        );
        markdown.read_with(cx, |markdown, _| {
            assert_eq!(markdown.parsed_markdown.source.as_ref(), "修订后的内容");
        });
    }
}
