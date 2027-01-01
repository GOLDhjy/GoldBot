use super::*;
use crate::composer::Menu;

impl Fixture {
    // 输入更新回到事件循环后，下一次按键才会经过新菜单的捕获处理器。
    pub(super) fn type_suggestion(&self, text: &str, cx: &mut TestAppContext) {
        self.window(cx, |w, cx| w.input(text, cx));
        self.until(cx, |desk| desk.ui.suggestions.has_choices());
    }
}

#[gpui_kit::test]
fn recall_skips_attachments_and_restores_the_draft_and_caret(cx: &mut TestAppContext) {
    let host = Fixture::start(cx);
    host.window(cx, |w, cx| {
        let id = host.view.read(cx).active.clone().unwrap();
        let older = "附件 · 这是我的原话";
        let latest = "再看一下 @src";
        let batch = vec![
            CoreEvent::TurnStarted {
                input: vec![HistoryItem::UserText { text: older.into() }],
            },
            CoreEvent::HistoryAppended(HistoryItem::AssistantText {
                text: "回复".into(),
            }),
            CoreEvent::HistoryAppended(HistoryItem::UserResource {
                name: "说明.md".into(),
                uri: "file:///说明.md".into(),
            }),
            CoreEvent::HistoryAppended(HistoryItem::UserText {
                text: latest.into(),
            }),
            CoreEvent::TurnFinished {
                final_reply: None,
                duration_ms: None,
                status: TurnStatus::Completed,
            },
        ];
        host.view
            .update(cx, |desk, cx| desk.receive(&id, batch, cx));
        let input = host.view.read(cx).chat().unwrap().input.clone();
        w.input("草稿", cx);
        w.press("left", cx);
        for (key, expected) in [
            ("up", latest),
            ("up", older),
            ("up", older),
            ("down", latest),
            ("down", "草稿"),
        ] {
            w.press(key, cx);
            assert_eq!(input.read(cx).value().as_str(), expected);
            assert!(host.view.read(cx).ui.menu.is_none());
        }
        assert_eq!(input.read(cx).cursor(), "草".len());
        w.press("up", cx);
        assert_eq!(input.read(cx).cursor(), latest.len());
        w.input(" 的实现", cx);
        w.press("up", cx);
        w.press("down", cx);
        assert_eq!(input.read(cx).value().as_str(), "再看一下 @src 的实现");
    });
    host.close(cx);
}

#[gpui_kit::test]
fn recall_respects_multiline_editing_and_suggestion_keys(cx: &mut TestAppContext) {
    let host = Fixture::start(cx);
    let input = cx.read(|cx| host.view.read(cx).chat().unwrap().input.clone());
    host.window(cx, |w, cx| {
        let id = host.view.read(cx).active.clone().unwrap();
        host.view.update(cx, |desk, cx| {
            desk.receive(
                &id,
                vec![CoreEvent::HistoryAppended(HistoryItem::UserText {
                    text: "历史输入".into(),
                })],
                cx,
            );
        });
        w.input("第一行", cx);
        w.press("shift-enter", cx);
        w.input("下一行", cx);
        w.press("up", cx);
        assert_eq!(input.read(cx).value().as_str(), "第一行\n下一行");
        assert!(input.read(cx).cursor() <= "第一行".len());
        w.press("up", cx);
        assert_eq!(input.read(cx).value().as_str(), "历史输入");
        w.press("down", cx);
        assert_eq!(input.read(cx).value().as_str(), "第一行\n下一行");
        let wrapped = "自动换行的长草稿".repeat(24);
        input.update(cx, |s, cx| s.set_value(wrapped.clone(), w, cx));
        w.render_frame(cx);
        w.press(MOVE_TO_END, cx);
        w.press("up", cx);
        assert_eq!(input.read(cx).value().as_str(), wrapped);
        assert!(input.read(cx).cursor() < wrapped.len());
        w.press("secondary-a", cx);
    });
    host.type_suggestion("@", cx);
    host.window(cx, |w, cx| {
        w.press("up", cx);
        assert_eq!(host.view.read(cx).ui.menu, Some(Menu::Files));
        assert_eq!(input.read(cx).value().as_str(), "@");
    });
    host.close(cx);
}

#[gpui_kit::test]
fn recall_from_reloaded_history_can_be_edited_and_resent(cx: &mut TestAppContext) {
    let model = TestModel::new(vec![json!({"role":"assistant","content":"收到"}); 2]);
    let host = Fixture::open(cx, Some(&model));
    host.window(cx, |w, cx| {
        w.input("分析光照", cx);
        w.click("send", cx);
    });
    host.until(cx, |d| {
        !d.chat().unwrap().busy() && !d.workspace.sessions.is_empty()
    });
    host.window(cx, |w, cx| {
        w.click("thread-settings", cx);
        w.click("reload-history", cx);
        w.click("confirm-operation", cx);
    });
    host.ready(cx);
    host.window(cx, |w, cx| {
        let input = host.view.read(cx).chat().unwrap().input.clone();
        w.press("up", cx);
        assert_eq!(input.read(cx).value().as_str(), "分析光照");
        w.input("和阴影", cx);
        w.press("enter", cx);
    });
    host.until(cx, |d| !d.chat().unwrap().busy());
    host.window(cx, |w, cx| {
        let input = host.view.read(cx).chat().unwrap().input.clone();
        w.press("up", cx);
        assert_eq!(input.read(cx).value().as_str(), "分析光照和阴影");
        w.press("down", cx);
        assert!(input.read(cx).value().is_empty());
    });
    host.close(cx);
    assert_eq!(model.requests().len(), 2);
}

#[gpui_kit::test]
fn slash_keyboard_click_and_submit_dispatch_locally(cx: &mut TestAppContext) {
    let host = Fixture::start(cx);
    host.type_suggestion("/模型", cx);
    host.window(cx, |w, cx| {
        w.press("enter", cx);
        let desk = host.view.read(cx);
        assert_eq!(desk.ui.menu, Some(Menu::Model));
        assert!(desk.chat().unwrap().input.read(cx).value().is_empty());
        assert!(w.find("popup").visible());
        w.press("escape", cx);
    });
    host.type_suggestion("/cl", cx);
    host.window(cx, |w, cx| {
        w.press("tab", cx);
        let desk = host.view.read(cx);
        assert!(desk.ui.menu.is_none());
        assert_eq!(
            desk.chat().unwrap().input.read(cx).value().as_str(),
            "/clear "
        );
        w.click("send", cx);
        assert_eq!(host.view.read(cx).ui.menu, Some(Menu::Clear));
        assert!(w.find("confirm-operation").visible());
        w.press("escape", cx);
    });
    host.type_suggestion("/status", cx);
    host.window(cx, |w, cx| {
        w.click(("suggestion", 0usize), cx);
        let chat = host.view.read(cx).chat().unwrap();
        assert!(chat.history.notice.as_ref().unwrap().contains("测试工作区"));
        assert!(chat.history.lines.is_empty() && !chat.busy());
    });
    host.type_suggestion("/new", cx);
    host.window(cx, |w, cx| {
        w.press("escape", cx);
        w.press("enter", cx);
    });
    host.ready(cx);
    cx.read(|cx| {
        let desk = host.view.read(cx);
        // 和侧栏「新建对话」一样，当前项目已有空白会话时直接复用。
        assert_eq!(desk.chats.len(), 1);
        for chat in desk.chats.values() {
            assert!(chat.history.lines.is_empty() && chat.input.read(cx).value().is_empty());
        }
    });
    host.close(cx);
}

#[gpui_kit::test]
fn compact_command_updates_the_ring_without_sending_or_indexing_private_text(
    cx: &mut TestAppContext,
) {
    use crate::timeline::Line;

    let summary = "已核对蓝图，下一步整理表格";
    let mut replies =
        vec![json!({"role": "assistant", "content": "已完成本轮核对。".repeat(20)}); 5];
    replies.push(json!({"role": "assistant", "content": summary}));
    let model = TestModel::new(replies);
    let host = Fixture::open(cx, Some(&model));
    for i in 1..=5 {
        host.window(cx, |w, cx| {
            w.input(&format!("第 {i} 轮检查"), cx);
            w.click("send", cx);
        });
        host.until(cx, |desk| {
            let chat = desk.chat().unwrap();
            !chat.busy() && chat.history.started.is_none() && chat.history.lines.len() == 2 * i
        });
    }
    let before = cx.read(|cx| {
        host.view
            .read(cx)
            .chat()
            .unwrap()
            .handle
            .snapshot()
            .context_usage
            .unwrap()
    });
    assert!(!before.should_compact);
    host.type_suggestion("/compact", cx);
    host.window(cx, |w, cx| {
        w.press("enter", cx);
        assert!(
            host.view
                .read(cx)
                .chat()
                .unwrap()
                .input
                .read(cx)
                .value()
                .is_empty()
        );
        assert!(w.try_find("confirm-operation").is_none());
    });
    host.until(cx, |desk| {
        let chat = desk.chat().unwrap();
        !chat.busy()
            && chat
                .history
                .compaction_status()
                .is_some_and(|s| s.contains("已压缩"))
    });
    host.window(cx, |w, cx| {
        let chat = host.view.read(cx).chat().unwrap();
        let after = chat.handle.snapshot().context_usage.unwrap();
        assert!(after.used < before.used);
        let label = chat.history.compaction_status().unwrap();
        assert!(
            label.contains("手动压缩")
                && label.contains(&format!("{} → {}", before.used, after.used)),
            "{label}"
        );
        assert!(!label.contains(summary));
        assert_eq!(after.breakdown.total(), after.used);
        assert!(after.breakdown.summaries > 0);
        eprintln!("ring_before={before:?} ring_after={after:?}");
        assert!(after.last_request.is_some_and(|last| last.summaries == 0));
        assert!(w.try_find("context-usage-details").is_none());
        assert!(chat.history.notice.is_none());
        assert_eq!(chat.history.lines.len(), 11);
        assert!(matches!(
            chat.history.lines.last(),
            Some(Line::Compaction(_))
        ));
        assert_eq!(
            chat.handle.context_summary_preview().as_deref(),
            Some(summary)
        );
        assert!(w.try_find("context-summary-preview").is_none());
        w.hover("context-status", cx);
    });
    cx.run_until_parked();
    cx.executor().advance_clock(Duration::from_secs(1));
    cx.run_until_parked();
    host.window(cx, |w, cx| {
        w.render_frame(cx);
        assert!(w.find("context-summary-preview").visible());
        let details = w.find("context-usage-details");
        let preview = w.find("context-summary-preview");
        assert!(details.visible());
        assert!(details.bounds().bottom() <= preview.bounds().top());
        assert!(details.bounds().size.height >= px(18. * 9.));
        eprintln!(
            "ring_details={:?} preview={:?}",
            details.bounds(),
            preview.bounds()
        );
        w.press("secondary-f", cx);
        w.input(summary, cx);
    });
    host.until(cx, |desk| {
        desk.chat().unwrap().find.as_ref().unwrap().label() == "无结果"
    });
    host.window(cx, |w, cx| {
        w.press("escape", cx);
        w.click("new", cx);
    });
    host.ready(cx);
    host.window(cx, |w, cx| {
        let chat = host.view.read(cx).chat().unwrap();
        assert!(chat.history.compaction_status().is_none());
        assert!(chat.handle.context_summary_preview().is_none());
        assert!(
            chat.handle
                .snapshot()
                .context_usage
                .unwrap()
                .last_request
                .is_none()
        );
        assert!(w.try_find("context-summary-preview").is_none());
        assert!(w.try_find("context-usage-details").is_none());
    });
    host.close(cx);
    let requests = model.requests();
    assert_eq!(requests.len(), 6);
    assert!(requests.last().unwrap().get("tools").is_none());
    assert!(!requests.iter().any(|r| {
        r["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["content"] == "/compact")
    }));
}

#[gpui_kit::test]
fn image_pressure_compacts_automatically_and_keeps_local_excerpts_private(cx: &mut TestAppContext) {
    let mut replies =
        vec![json!({"role": "assistant", "content": "处理图片的本地摘录标记"}); 8];
    // 第九张图片触发压缩。摘要服务断线后应直接继续本轮。
    replies.push(json!({"disconnect": true}));
    replies.push(json!({"role": "assistant", "content": "图片已核对"}));
    let model = TestModel::new(replies);
    let host = Fixture::open(cx, Some(&model));
    for i in 1..=9 {
        paste_bitmap(&host, cx);
        host.window(cx, |w, cx| {
            w.input(&format!("请核对第 {i} 张图片"), cx);
            w.press("enter", cx);
        });
        host.until(cx, |desk| {
            let chat = desk.chat().unwrap();
            !chat.busy() && chat.history.started.is_none() && chat.history.source_rows.len() == i
        });
        cx.read(|cx| {
            let chat = host.view.read(cx).chat().unwrap();
            assert!(!chat.history.last_failed() && !chat.history.needs_attention());
            assert_eq!(chat.history.compaction_status().is_some(), i == 9);
        });
    }
    cx.read(|cx| {
        let chat = host.view.read(cx).chat().unwrap();
        let label = chat.history.compaction_status().unwrap();
        for part in ["历史图片", "本地摘录", "估算", "→"] {
            assert!(label.contains(part), "{label}");
        }
        assert!(!label.contains("标记"));
        assert!(
            chat.handle
                .context_summary_preview()
                .is_none_or(|s| !s.contains("标记"))
        );
        assert!(!chat.handle.snapshot().context_usage.unwrap().should_compact);
    });
    host.close(cx);
    let requests = model.requests();
    assert_eq!(requests.len(), 10);
    assert!(requests[8].get("tools").is_none());
    let wire = requests[9]["messages"].to_string();
    assert_eq!(wire.matches("data:image/png;base64,").count(), 8);
    assert!(wire.contains("请核对第 1 张图片") && wire.contains("请核对第 9 张图片"));
}

#[gpui_kit::test]
fn new_command_keeps_the_committed_chat_and_starts_a_blank_one(cx: &mut TestAppContext) {
    let model = TestModel::new(vec![json!({"role":"assistant","content":"已完成"})]);
    let host = Fixture::open(cx, Some(&model));
    let id = host.window(cx, |w, cx| {
        w.input("保存历史", cx);
        w.click("send", cx);
        host.view.read(cx).active.clone().unwrap()
    });
    host.until(cx, |d| {
        !d.chat().unwrap().busy() && d.workspace.sessions.iter().any(|s| s.id == id)
    });
    host.type_suggestion("/new", cx);
    host.window(cx, |w, cx| w.press("enter", cx));
    host.ready(cx);
    cx.read(|cx| {
        let desk = host.view.read(cx);
        assert_ne!(desk.active.as_ref(), Some(&id));
        assert_eq!(desk.chats.len(), 2);
        assert_eq!(
            desk.chats[&id].handle.cwd(),
            desk.chat().unwrap().handle.cwd()
        );
        assert!(!desk.chats[&id].history.lines.is_empty());
        assert!(desk.chat().unwrap().history.lines.is_empty());
    });
    host.close(cx);
    assert_eq!(model.requests().len(), 1);
}

#[gpui_kit::test]
fn slash_and_dollar_have_separate_suggestions(cx: &mut TestAppContext) {
    let host = Fixture::start(cx);
    let project = host.root.join("单独技能");
    let dir = project.join(".agents/skills/isolated-sample");
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join("SKILL.md"),
        "---\nname: isolated-sample\ndescription: 测试技能\n---\n技能正文",
    )
    .unwrap();
    host.window(cx, |w, cx| {
        host.view
            .update(cx, |desk, cx| desk.open(project, None, w, cx))
    });
    host.ready(cx);
    host.window(cx, |w, cx| w.input("/isolated-sample", cx));
    cx.run_until_parked();
    host.window(cx, |w, cx| {
        assert!(host.view.read(cx).ui.menu.is_none());
        w.press("secondary-a", cx);
    });
    host.type_suggestion("$isolated", cx);
    host.window(cx, |w, cx| {
        assert!(host.view.read(cx).ui.suggestions.skills());
        w.press("enter", cx);
        let chat = host.view.read(cx).chat().unwrap();
        assert_eq!(chat.input.read(cx).value().as_str(), "$isolated-sample ");
        assert!(chat.history.lines.is_empty() && !chat.busy());
    });
    host.close(cx);
}

#[gpui_kit::test]
fn at_menu_searches_paths_and_keeps_text_after_the_cursor(cx: &mut TestAppContext) {
    let host = Fixture::start(cx);
    let project = host.root.join("测试工作区");
    fs::create_dir(project.join("文 档")).unwrap();
    fs::write(project.join("文 档/CoreMinimal.h"), "本地正文").unwrap();
    host.window(cx, |w, cx| {
        w.input("查看 末尾", cx);
        for _ in 0..3 {
            w.press("left", cx);
        }
    });
    host.type_suggestion("＠", cx);
    host.window(cx, |w, cx| {
        assert!(host.view.read(cx).ui.suggestions.adding());
        assert!(w.find(("suggestion", 3usize)).visible());
        w.click(("suggestion", 0usize), cx);
        assert!(!host.view.read(cx).ui.suggestions.adding());
        w.input("CrMnml.h", cx);
    });
    host.until(cx, |d| {
        d.ui.menu == Some(Menu::Files) && d.ui.suggestions.has_choices()
    });
    host.window(cx, |w, cx| {
        w.press("enter", cx);
        let chat = host.view.read(cx).chat().unwrap();
        assert_eq!(
            chat.input.read(cx).value().as_str(),
            "查看@\"文 档/CoreMinimal.h\" 末尾"
        );
        assert!(chat.files.is_empty() && chat.history.lines.is_empty());
        w.press(MOVE_TO_END, cx);
        w.press("ctrl-u", cx);
        assert_eq!(host.view.read(cx).ui.menu, Some(Menu::Files));
        assert!(!host.view.read(cx).ui.suggestions.adding());
        w.input("文档", cx);
    });
    host.until(cx, |d| d.ui.suggestions.has_choices());
    host.window(cx, |w, cx| {
        w.press("tab", cx);
        let chat = host.view.read(cx).chat().unwrap();
        assert!(chat.input.read(cx).value().ends_with("末尾 @\"文 档/\" "));
        assert!(chat.files.is_empty() && chat.history.lines.is_empty());
    });
    host.close(cx);
}

#[gpui_kit::test]
fn at_search_refines_a_filename_outside_git(cx: &mut TestAppContext) {
    let host = Fixture::start(cx);
    let project = host.root.join("测试工作区");
    let path = "FYGame/Source/FY/QuestSystem/Tasks/Bases/QuestTaskBase.cpp";
    let file = project.join(path);
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(file, "").unwrap();
    fs::write(project.join(".gitignore"), "FY*/\n").unwrap();
    fs::write(project.join("QuestTaskBase.h"), "").unwrap();

    host.type_suggestion("查看 @QuestTaskBase", cx);
    host.window(cx, |w, cx| {
        for ch in [".", "c", "p", "p"] {
            w.input(ch, cx);
        }
    });
    host.until(cx, |d| d.ui.suggestions.has_choices());
    host.window(cx, |w, cx| {
        w.press("tab", cx);
        let chat = host.view.read(cx).chat().unwrap();
        assert_eq!(
            chat.input.read(cx).value().as_str(),
            format!("查看 @{path} ")
        );
    });
    host.close(cx);
}

#[gpui_kit::test]
fn at_attachment_and_plugin_actions_preserve_the_draft(cx: &mut TestAppContext) {
    let host = Fixture::start(cx);
    host.type_suggestion("保留这段@", cx);
    host.window(cx, |w, cx| {
        w.press("down", cx);
        w.press("enter", cx);
    });
    assert!(cx.did_prompt_for_paths());
    cx.simulate_path_prompt_response(|options| {
        assert!(options.files && options.multiple);
        None
    });
    for (index, search) in [(2usize, "mcp-search"), (3, "skill-search")] {
        host.type_suggestion("@", cx);
        host.window(cx, |w, cx| w.click(("suggestion", index), cx));
        host.until(cx, |d| d.ui.settings.as_ref().is_some_and(|s| !s.busy()));
        host.window(cx, |w, cx| {
            assert!(w.find(search).visible());
            w.press("escape", cx);
            let chat = host.view.read(cx).chat().unwrap();
            assert_eq!(chat.input.read(cx).value().as_str(), "保留这段");
            assert!(chat.files.is_empty() && chat.history.lines.is_empty());
        });
    }
    host.close(cx);
}

#[gpui_kit::test]
fn file_results_scroll_past_five_entries_and_escape_preserves_draft(cx: &mut TestAppContext) {
    let host = Fixture::start(cx);
    for i in 0..10 {
        fs::write(host.root.join(format!("测试工作区/target{i}.rs")), "").unwrap();
    }
    host.type_suggestion("检查@target", cx);
    host.window(cx, |w, cx| {
        for _ in 0..7 {
            w.press("down", cx);
        }
        assert!(w.find(("suggestion", 7usize)).visible());
        w.press("tab", cx);
    });
    host.type_suggestion("@", cx);
    host.window(cx, |w, cx| {
        w.press("escape", cx);
        let desk = host.view.read(cx);
        assert!(desk.ui.menu.is_none());
        assert_eq!(
            desk.chat().unwrap().input.read(cx).value().as_str(),
            "检查@target7.rs @"
        );
    });
    host.close(cx);
}

#[gpui_kit::test]
fn full_access_is_explicit_and_never_restored_from_an_old_preference(cx: &mut TestAppContext) {
    use goldbot_core::types::AssistMode;

    let model = TestModel::new(vec![json!({"role":"assistant","content":"收到"}); 2]);
    let host = Fixture::open(cx, Some(&model));
    let send = |cx: &mut TestAppContext, text: &str, expected: AssistMode| {
        let id = host.window(cx, |w, cx| {
            let chat = host.view.read(cx).chat().unwrap();
            assert_eq!(chat.handle.snapshot().settings.mode, expected);
            let id = chat.handle.id().to_owned();
            w.input(text, cx);
            w.click("send", cx);
            id
        });
        host.until(cx, |d| {
            !d.chat().unwrap().busy() && d.workspace.sessions.iter().any(|s| s.id == id)
        });
        id
    };
    let reopen = |cx: &mut TestAppContext, id: &str, expected: AssistMode| {
        host.window(cx, |w, cx| {
            assert_eq!(host.view.read(cx).active.as_deref(), Some(id));
            w.click("thread-settings", cx);
            w.click("close-thread", cx);
        });
        host.until(cx, |d| {
            !d.workspace.loading && !d.workspace.refreshing && !d.chats.contains_key(id)
        });
        host.window(cx, |w, cx| {
            w.click(SharedString::from(format!("thread-{id}")), cx);
        });
        host.ready(cx);
        cx.read(|cx| {
            let chat = host.view.read(cx).chat().unwrap();
            assert_eq!(chat.handle.id(), id);
            assert_eq!(chat.handle.snapshot().settings.mode, expected);
        });
    };

    // 初始只提供三种模式，完全访问必须主动选择。
    host.window(cx, |w, cx| {
        let chat = host.view.read(cx).chat().unwrap();
        assert_eq!(chat.handle.snapshot().settings.mode, AssistMode::Off);
        w.click("mode", cx);
        for (i, title) in ["计划模式", "需要审批", "完全访问"].into_iter().enumerate() {
            assert!(w.find(("option", i)).label().unwrap().contains(title));
        }
        assert!(w.try_find(("option", 3usize)).is_none());
        w.click(("option", 2usize), cx);
        w.click("confirm-full", cx);
    });
    host.until(cx, |d| !d.chat().unwrap().changing);
    let explicit = send(cx, "手动选择完全访问", AssistMode::Yolo);
    let (engine, root) = cx.read(|cx| {
        let desk = host.view.read(cx);
        (
            desk.engine.clone(),
            desk.chat().unwrap().handle.cwd().to_owned(),
        )
    });
    let legacy_mode = engine
        .data_dir()
        .join("session-modes")
        .join(format!("{explicit}.json"));
    assert!(!legacy_mode.exists());
    reopen(cx, &explicit, AssistMode::Yolo);
    host.window(cx, |w, cx| {
        w.click("mode", cx);
        w.click(("option", 1usize), cx);
    });
    host.until(cx, |d| !d.chat().unwrap().changing);
    // 模拟升级之前留下的同会话、同工作区自动批准记录，重开仍应回到需要审批。
    fs::create_dir_all(legacy_mode.parent().unwrap()).unwrap();
    fs::write(
        &legacy_mode,
        serde_json::to_vec(&json!({
            "cwd": root,
            "additional_directories": [],
        }))
        .unwrap(),
    )
    .unwrap();
    assert!(legacy_mode.is_file());
    reopen(cx, &explicit, AssistMode::Off);
    host.window(cx, |w, cx| w.click("new", cx));
    host.ready(cx);
    let other = send(cx, "同一项目的另一条会话", AssistMode::Off);
    assert_ne!(explicit, other);
    reopen(cx, &other, AssistMode::Off);

    host.window(cx, |w, cx| {
        w.click(SharedString::from(format!("thread-{explicit}")), cx);
    });
    reopen(cx, &explicit, AssistMode::Off);
    for (index, selected, expected) in [
        (1usize, AssistMode::Off, AssistMode::Off),
        (2, AssistMode::Yolo, AssistMode::Yolo),
        (0, AssistMode::Plan, AssistMode::Plan),
    ] {
        host.window(cx, |w, cx| {
            w.click("settings", cx);
            w.click(("mode", index), cx);
            w.press("escape", cx);
        });
        host.until(cx, |d| !d.chat().unwrap().changing);
        cx.read(|cx| {
            assert_eq!(
                host.view
                    .read(cx)
                    .chat()
                    .unwrap()
                    .handle
                    .snapshot()
                    .settings
                    .mode,
                selected
            )
        });
        reopen(cx, &explicit, expected);
    }
    host.close(cx);
    assert_eq!(model.requests().len(), 2);
}

#[gpui_kit::test]
fn followup_suggestion_distinguishes_default_placeholder_and_accepts_on_tab(
    cx: &mut TestAppContext,
) {
    use crate::composer::DEFAULT_COMPOSER_PLACEHOLDER;

    let model = TestModel::new(vec![
        json!({
            "role": "assistant",
            "content": "分析完成。\n\n<goldbot_followup>帮我运行测试并提交</goldbot_followup>"
        }),
        json!({
            "role": "assistant",
            "content": "测试全部通过。"
        }),
        json!({
            "role": "assistant",
            "content": "已整理变更。\n\n<goldbot_followup>生成提交说明</goldbot_followup>"
        }),
    ]);
    let host = Fixture::open(cx, Some(&model));

    // 无建议时显示默认提示，按 Tab 不能把默认提示填入输入框。
    host.window(cx, |w, cx| {
        let input = {
            let chat = host.view.read(cx).chat().unwrap();
            assert_eq!(chat.placeholder.as_ref(), DEFAULT_COMPOSER_PLACEHOLDER);
            chat.input.clone()
        };
        assert!(w.try_find("followup-tab-hint").is_none());
        w.press("tab", cx);
        assert!(input.read(cx).value().is_empty());
    });

    // 第一轮完成后：正文不含标签，输入框占位切换为追问建议且展示 Tab 提示。
    let first_id = host.window(cx, |w, cx| {
        w.input("分析改动", cx);
        w.click("send", cx);
        host.view.read(cx).active.clone().unwrap()
    });
    host.until(cx, |d| {
        !d.chat().unwrap().busy() && d.chat().unwrap().history.followup.is_some()
    });
    host.window(cx, |w, cx| {
        let input = {
            let chat = host.view.read(cx).chat().unwrap();
            assert_eq!(chat.placeholder.as_ref(), "帮我运行测试并提交");
            assert!(chat.history.lines.iter().all(|line| match line {
                crate::timeline::Line::Assistant(text) => !text.contains("<goldbot_followup>"),
                _ => true,
            }));
            chat.input.clone()
        };
        assert!(w.find("followup-tab-hint").visible());

        // 输入内容后提示消失，按 Tab 不会覆盖用户输入；删光后重新出现。
        w.input("自己写", cx);
        assert!(w.try_find("followup-tab-hint").is_none());
        w.press("tab", cx);
        assert!(input.read(cx).value().contains("自己写"));
        assert!(!input.read(cx).value().contains("帮我运行测试并提交"));
        w.press("secondary-a", cx);
        w.press("backspace", cx);
        assert!(input.read(cx).value().is_empty());
        assert!(w.find("followup-tab-hint").visible());
        assert_eq!(
            host.view.read(cx).chat().unwrap().placeholder.as_ref(),
            "帮我运行测试并提交"
        );

        // 空输入框按 Tab 一键填入建议，光标在末尾。
        w.press("tab", cx);
        assert_eq!(input.read(cx).value().as_str(), "帮我运行测试并提交");
        assert_eq!(input.read(cx).cursor(), "帮我运行测试并提交".len());
        assert!(w.try_find("followup-tab-hint").is_none());

        // 删光已采纳的文本后，建议与 Tab 提示再次出现。
        w.press("secondary-a", cx);
        w.press("backspace", cx);
        assert!(input.read(cx).value().is_empty());
        assert!(w.find("followup-tab-hint").visible());
    });

    // 切换到新建对话时回到默认提示；切回原对话仍保留原建议。
    host.window(cx, |w, cx| w.click("new", cx));
    host.ready(cx);
    host.window(cx, |w, cx| {
        {
            let desk = host.view.read(cx);
            assert_ne!(desk.active.as_deref(), Some(first_id.as_str()));
            assert_eq!(
                desk.chat().unwrap().placeholder.as_ref(),
                DEFAULT_COMPOSER_PLACEHOLDER
            );
        }
        assert!(w.try_find("followup-tab-hint").is_none());
        w.click(SharedString::from(format!("thread-{first_id}")), cx);
    });
    let lines_before_second = host.window(cx, |w, cx| {
        let count = {
            let desk = host.view.read(cx);
            assert_eq!(desk.active.as_deref(), Some(first_id.as_str()));
            let chat = desk.chat().unwrap();
            assert_eq!(chat.placeholder.as_ref(), "帮我运行测试并提交");
            chat.history.lines.len()
        };
        assert!(w.find("followup-tab-hint").visible());

        // 按 Tab 填入并发送第二轮（第二轮模型无追问建议）。
        w.press("tab", cx);
        w.click("send", cx);
        count
    });
    host.until(cx, |d| {
        let chat = d.chat().unwrap();
        !chat.busy() && chat.history.lines.len() > lines_before_second + 1
    });
    host.window(cx, |w, cx| {
        let input = {
            let chat = host.view.read(cx).chat().unwrap();
            assert_eq!(chat.history.followup, None);
            assert_eq!(chat.placeholder.as_ref(), DEFAULT_COMPOSER_PLACEHOLDER);
            chat.input.clone()
        };
        assert!(w.try_find("followup-tab-hint").is_none());
        w.press("tab", cx);
        assert!(input.read(cx).value().is_empty());
    });

    // 第三轮产生建议后重新加载，内存建议应清空并恢复默认提示。
    let lines_before_third = host.window(cx, |w, cx| {
        let count = host.view.read(cx).chat().unwrap().history.lines.len();
        w.input("整理变更", cx);
        w.click("send", cx);
        count
    });
    host.until(cx, |d| {
        let chat = d.chat().unwrap();
        !chat.busy()
            && chat.history.lines.len() > lines_before_third + 1
            && chat.history.followup.as_deref() == Some("生成提交说明")
    });
    host.window(cx, |w, cx| {
        assert!(w.find("followup-tab-hint").visible());
        w.click("thread-settings", cx);
        w.click("reload-history", cx);
        w.click("confirm-operation", cx);
    });
    host.ready(cx);
    host.window(cx, |w, cx| {
        let input = {
            let chat = host.view.read(cx).chat().unwrap();
            assert_eq!(chat.history.followup, None);
            assert_eq!(chat.placeholder.as_ref(), DEFAULT_COMPOSER_PLACEHOLDER);
            chat.input.clone()
        };
        assert!(w.try_find("followup-tab-hint").is_none());
        w.press("tab", cx);
        assert!(input.read(cx).value().is_empty());
    });

    host.close(cx);
    assert_eq!(model.requests().len(), 3);
}
