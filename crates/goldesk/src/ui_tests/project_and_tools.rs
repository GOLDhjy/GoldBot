use super::*;
use crate::{preferences::Preferences, timeline::Line};
use goldbot_core::{
    ToolCallRecord, ToolOrigin, ToolOutputPart, ToolStatus, ToolUpdateRecord, types::ToolCategory,
};
use gpui_kit::{MouseButton, VisualTestContext};

fn start_removal(w: &mut Window, cx: &mut App, index: usize) {
    w.click(("project-options", index), cx);
    w.click("remove-project", cx);
    assert!(w.try_find("remove-project-dialog").is_some());
}

#[gpui_kit::test]
fn remove_project_from_either_menu_retains_files_history_and_can_restore(cx: &mut TestAppContext) {
    let model = TestModel::new(vec![json!({"role":"assistant","content":"保留的答复"})]);
    let host = Fixture::open(cx, Some(&model));
    let handle = cx.read(|cx| host.view.read(cx).chat().unwrap().handle.clone());
    let path = handle.cwd().to_owned();
    let file = path.join("保留.txt");
    fs::write(&file, "原始内容").unwrap();
    host.window(cx, |w, cx| {
        w.input("请保留我", cx);
        w.click("send", cx);
    });
    host.until(cx, |d| {
        !d.chat().unwrap().busy() && d.workspace.sessions.iter().any(|s| s.id == handle.id())
    });
    host.window(cx, |w, cx| {
        w.right_click(("project", 0usize), cx);
        assert!(w.try_find("project-actions").is_some());
        w.press("escape", cx);
        assert!(w.try_find("project-actions").is_none());
        start_removal(w, cx, 0);
        w.click("cancel-remove", cx);
        assert!(host.view.read(cx).chat().is_some());
        start_removal(w, cx, 0);
        w.click("confirm-remove", cx);
    });
    host.until(cx, |d| {
        !d.workspace.loading && !d.workspace.refreshing && d.active.is_none()
    });
    assert_eq!(fs::read_to_string(&file).unwrap(), "原始内容");
    host.window(cx, |w, cx| {
        let desk = host.view.read(cx);
        assert!(desk.visible_projects().is_empty());
        assert!(desk.workspace.prefs.projects.is_empty());
        assert!(desk.workspace.prefs.removed_projects.contains(&path));
        assert!(desk.workspace.sessions.iter().any(|s| s.id == handle.id()));
        assert!(
            desk.chats.is_empty()
                && desk.workspace.back.is_empty()
                && desk.workspace.forward.is_empty()
        );
        assert!(w.try_find(("project", 0usize)).is_none());
        w.click("refresh", cx);
    });
    host.until(cx, |d| !d.workspace.refreshing);
    host.window(cx, |w, cx| {
        assert!(host.view.read(cx).visible_projects().is_empty());
        w.click("removed-projects", cx);
        assert!(
            w.find("project-actions").bounds().top()
                >= w.find("removed-projects").bounds().bottom()
        );
        w.click(("restore-project", 0usize), cx);
        assert!(
            host.view
                .read(cx)
                .workspace
                .prefs
                .removed_projects
                .is_empty()
        );
        assert!(w.try_find(("project", 0usize)).is_some());
        host.view.update(cx, |desk, cx| {
            desk.open(path.clone(), Some(handle.id().to_owned()), w, cx)
        });
    });
    host.ready(cx);
    cx.read(|cx| {
        let chat = host.view.read(cx).chat().unwrap();
        assert_eq!(chat.handle.id(), handle.id());
        assert!(
            matches!(chat.history.lines.last(), Some(Line::Assistant(text)) if text == "保留的答复")
        );
    });
    host.close(cx);
    assert_eq!(model.requests().len(), 1);
}

#[gpui_kit::test]
fn project_removal_checks_all_drafts_and_disambiguates_workspaces(cx: &mut TestAppContext) {
    let host = Fixture::start(cx);
    let first = cx.read(|cx| host.view.read(cx).chat().unwrap().handle.cwd().to_owned());
    let other = host.root.join("其他").join("测试工作区");
    fs::create_dir_all(&other).unwrap();
    let other = other.canonicalize().unwrap();
    host.window(cx, |w, cx| {
        w.input("不要丢弃的草稿", cx);
        host.view
            .update(cx, |desk, cx| desk.open(other.clone(), None, w, cx));
    });
    host.ready(cx);
    cx.simulate_window_resize(host.handle.into(), size(px(620.), px(500.)));
    host.window(cx, |w, cx| {
        w.render_frame(cx);
        assert_eq!(host.view.read(cx).visible_projects().len(), 2);
        start_removal(w, cx, 1);
        assert!(w.try_find("confirm-remove").is_none());
        w.press("escape", cx);
        assert!(host.view.read(cx).ui.overlay.is_none());
        start_removal(w, cx, 0);
        w.click("confirm-remove", cx);
    });
    host.until(cx, |d| !d.workspace.loading && !d.workspace.refreshing);
    host.window(cx, |w, cx| {
        let desk = host.view.read(cx);
        assert_eq!(desk.visible_projects(), vec![first.as_path()]);
        assert_eq!(desk.chat().unwrap().handle.cwd(), first);
        assert_eq!(
            desk.chat().unwrap().input.read(cx).value().as_str(),
            "不要丢弃的草稿"
        );
        assert!(desk.workspace.prefs.removed_projects.contains(&other));
        host.view
            .update(cx, |desk, cx| desk.open(other.clone(), None, w, cx));
    });
    host.ready(cx);
    cx.read(|cx| {
        let desk = host.view.read(cx);
        assert!(desk.workspace.prefs.removed_projects.is_empty());
        assert_eq!(desk.visible_projects().len(), 2);
    });
    host.close(cx);
}

#[gpui_kit::test]
fn project_order_survives_new_threads_and_header_drags(cx: &mut TestAppContext) {
    let host = Fixture::start(cx);
    let first = cx.read(|cx| host.view.read(cx).chat().unwrap().handle.cwd().to_owned());
    let mut open = |name: &str| {
        let path = host.root.join(name);
        fs::create_dir(&path).unwrap();
        let path = path.canonicalize().unwrap();
        host.window(cx, |w, cx| {
            host.view
                .update(cx, |desk, cx| desk.open(path.clone(), None, w, cx));
        });
        host.ready(cx);
        path
    };
    let second = open("第二个项目");
    let third = open("第三个项目");
    let (a, b, c) = (first.as_path(), second.as_path(), third.as_path());
    host.window(cx, |w, cx| {
        assert_eq!(host.view.read(cx).visible_projects(), [c, b, a]);
        w.click(("new-thread", 2usize), cx);
        // 保留草稿，确保下一次新建会真正创建会话。
        w.input("未发送的草稿", cx);
        w.click("new", cx);
    });
    host.ready(cx);
    host.window(cx, |w, cx| {
        let desk = host.view.read(cx);
        assert_eq!(desk.chat().unwrap().handle.cwd(), a);
        assert_eq!(desk.visible_projects(), [c, b, a]);
        let active = desk.active.clone();
        w.click(("project", 1usize), cx);
        assert!(host.view.read(cx).workspace.collapsed.contains(b));
        let header = |w: &Window, i: usize| w.find(("project", i)).bounds().center();
        w.drag(header(w, 0), header(w, 2), cx);
        assert_eq!(host.view.read(cx).visible_projects(), [b, a, c]);
        w.drag(header(w, 1), header(w, 0), cx);
        assert_eq!(host.view.read(cx).visible_projects(), [a, b, c]);
        w.drag(header(w, 0), point(px(600.), px(500.)), cx);
        let desk = host.view.read(cx);
        assert_eq!(desk.visible_projects(), [a, b, c]);
        assert_eq!(desk.active, active);
        assert_eq!(desk.workspace.collapsed.len(), 1);
        assert!(desk.workspace.collapsed.contains(b));
        w.click(("project", 1usize), cx);
        assert!(host.view.read(cx).workspace.collapsed.is_empty());
        w.click(("new-thread", 2usize), cx);
        w.input("第三个项目的草稿", cx);
        w.click("new", cx);
    });
    host.ready(cx);
    host.until(cx, |desk| {
        Preferences::load(desk.engine.data_dir()).project_order == [a, b, c]
    });
    let mut window = VisualTestContext::from_window(host.handle.into(), cx);
    let [from, to] =
        window.update(|w, _| [0usize, 1].map(|i| w.find(("project", i)).bounds().center()));
    window.simulate_mouse_down(from, MouseButton::Left, Default::default());
    window.simulate_mouse_move(to, MouseButton::Left, Default::default());
    assert!(cx.read(|cx| cx.has_active_drag()));
    window.simulate_keystrokes("escape");
    assert!(!cx.read(|cx| cx.has_active_drag()));
    window.simulate_mouse_up(to, MouseButton::Left, Default::default());
    cx.read(|cx| {
        let desk = host.view.read(cx);
        assert_eq!(desk.chat().unwrap().handle.cwd(), c);
        assert_eq!(desk.visible_projects(), [a, b, c]);
    });
    host.close(cx);
}

fn tool_started(i: usize) -> CoreEvent {
    CoreEvent::HistoryAppended(HistoryItem::ToolCall(ToolCallRecord {
        id: i.to_string(),
        name: Some("shell".into()),
        title: format!("查看文件 {i}"),
        category: Some(ToolCategory::Execute),
        origin: ToolOrigin::Builtin,
        status: ToolStatus::InProgress,
        input: None,
        locations: vec![],
        outputs: vec![],
    }))
}

fn result(i: usize, failed: bool) -> CoreEvent {
    CoreEvent::HistoryAppended(HistoryItem::ToolUpdate(ToolUpdateRecord {
        id: i.to_string(),
        status: Some(if failed {
            ToolStatus::Failed
        } else {
            ToolStatus::Completed
        }),
        outputs: vec![ToolOutputPart::Text(format!("输出 {i}"))],
        exit_code: Some(i32::from(failed)),
        timing: None,
        raw_output: None,
    }))
}

#[gpui_kit::test]
fn consecutive_tools_fold_into_one_row_and_expand_independently(cx: &mut TestAppContext) {
    let host = Fixture::start(cx);
    host.window(cx, |w, cx| {
        let id = host.view.read(cx).active.clone().unwrap();
        let mut batch = vec![CoreEvent::TurnStarted {
            input: vec![HistoryItem::UserText {
                text: "这是什么项目".into(),
            }],
        }];
        batch.extend((0..9).map(tool_started));
        batch.push(CoreEvent::ShellOutput {
            id: "0".into(),
            text: "临时预览".into(),
        });
        host.view.update(cx, |d, cx| d.receive(&id, batch, cx));
        w.render_frame(cx);
        let chat = host.view.read(cx).chat().unwrap();
        assert_eq!(chat.scroll.item_count(), 3);
        assert!(chat.progress_tick.is_some());
        let Line::Tools(steps) = &chat.history.lines[1] else {
            panic!("工具调用应合并为一组");
        };
        assert_eq!(steps.len(), 9);
        assert_eq!(steps[0].preview, "临时预览");
        assert!(w.try_find("tool-step-1-0").is_none());
        w.click(("tool-group", 1usize), cx);
        assert!(w.try_find("tool-step-1-8").is_some());
        assert!(w.try_find("tool-output-1-0").is_none());
        w.click("tool-step-1-0", cx);
        assert!(w.try_find("tool-output-1-0").is_some());
        assert!(w.try_find("tool-output-1-1").is_none());
        let mut updates: Vec<_> = (0..9).rev().map(|i| result(i, i == 5)).collect();
        updates.push(CoreEvent::HistoryAppended(HistoryItem::AssistantText {
            text: "项目说明".into(),
        }));
        updates.push(CoreEvent::TurnFinished {
            final_reply: None,
            duration_ms: None,
            status: TurnStatus::Completed,
        });
        host.view.update(cx, |d, cx| d.receive(&id, updates, cx));
        w.render_frame(cx);
        let chat = host.view.read(cx).chat().unwrap();
        let Line::Tools(steps) = &chat.history.lines[1] else {
            panic!("收到回执后仍应保留原组");
        };
        assert_eq!(steps[5].call.status, ToolStatus::Failed);
        assert_eq!(
            steps[0].call.outputs,
            vec![ToolOutputPart::Text("输出 0".into())]
        );
        assert!(steps[0].preview.is_empty() && steps[0].expanded);
        assert!(chat.progress_tick.is_none() && chat.history.started.is_none());
        assert_eq!(chat.scroll.item_count(), 4);
        assert!(w.try_find("tool-output-1-0").is_none());
        assert!(w.try_find("tool-step-1-0").is_none());
        assert!(w.try_find("turn-progress").is_none());
        w.click(("tool-group", 1usize), cx);
        assert!(w.try_find("tool-output-1-0").is_some());
    });
    host.close(cx);
}

#[gpui_kit::test]
fn completed_turn_folds_progress_and_keeps_the_final_answer_visible(cx: &mut TestAppContext) {
    let host = Fixture::start(cx);
    host.window(cx, |w, cx| {
        let id = host.view.read(cx).active.clone().unwrap();
        let text =
            |s: &str| CoreEvent::HistoryAppended(HistoryItem::AssistantText { text: s.into() });
        let events = vec![
            CoreEvent::TurnStarted {
                input: vec![HistoryItem::UserText {
                    text: "为什么会提示？".into(),
                }],
            },
            tool_started(0),
            result(0, false),
            text("已找到来源，继续核实。"),
            tool_started(1),
            result(1, false),
            text("这是"),
            text("一条误报。"),
        ];
        host.view
            .update(cx, |desk, cx| desk.receive(&id, events, cx));
        w.render_frame(cx);
        let process = ("process", 1usize);
        let progress = ("copy", 2usize);
        let answer = ("copy", 4usize);
        assert!(w.try_find(process).is_none());
        assert!(w.find(progress).visible());
        assert!(w.find(answer).visible());

        host.view.update(cx, |desk, cx| {
            desk.receive(
                &id,
                vec![CoreEvent::TurnFinished {
                    final_reply: None,
                    duration_ms: Some(505_123),
                    status: TurnStatus::Completed,
                }],
                cx,
            )
        });
        w.render_frame(cx);
        let chat = host.view.read(cx).chat().unwrap();
        assert_eq!(
            chat.history.turn_durations[&1],
            Duration::from_millis(505_123)
        );
        let scroll = chat.scroll.clone();
        assert_eq!(scroll.item_count(), 4);
        assert!(w.find(("copy-user", 0usize)).visible());
        assert!(w.find(process).visible());
        assert!(w.try_find(progress).is_none());
        assert!(w.try_find(("tool-group", 1usize)).is_none());
        assert!(w.try_find(("tool-group", 3usize)).is_none());
        w.click(answer, cx);
        assert_eq!(
            cx.read_from_clipboard().unwrap().text().unwrap(),
            "这是一条误报。"
        );

        let top = w.find(process).bounds().top();
        w.click(process, cx);
        assert_eq!(w.find(process).bounds().top(), top);
        assert_eq!(scroll.item_count(), 7);
        assert!(w.find(progress).visible());
        assert!(w.find(("tool-group", 1usize)).visible());
        w.click(("tool-group", 3usize), cx);
        w.click("tool-step-3-0", cx);
        assert!(w.find("tool-output-3-0").visible());
        w.click(process, cx);
        assert_eq!(scroll.item_count(), 4);
        assert!(w.try_find("tool-output-3-0").is_none());
        assert!(w.find(answer).visible());
    });
    host.close(cx);
}

#[gpui_kit::test]
fn expanded_edit_colors_changed_lines_and_copies_the_original_patch(cx: &mut TestAppContext) {
    use goldbot_core::FileDiff;
    use gpui_kit::component::Theme;

    let host = Fixture::start(cx);
    host.window(cx, |w, cx| {
        let id = host.view.read(cx).active.clone().unwrap();
        let edit = ToolCallRecord {
            id: "edit".into(),
            name: Some("update".into()),
            title: "修改 docs/说明.md 第 2 行".into(),
            category: Some(ToolCategory::Edit),
            origin: ToolOrigin::Builtin,
            status: ToolStatus::InProgress,
            input: None,
            locations: vec![],
            outputs: vec![ToolOutputPart::Diff(FileDiff {
                path: "docs/说明.md".into(),
                old_text: Some("上下文\n旧版本\n".into()),
                new_text: "上下文\n新版本\n".into(),
            })],
        };
        let original = format!(
            "{}\n{}",
            edit.title,
            crate::conversation::outputs(&edit.outputs)
        );
        let batch = vec![
            CoreEvent::TurnStarted {
                input: vec![HistoryItem::UserText {
                    text: "更新说明".into(),
                }],
            },
            CoreEvent::HistoryAppended(HistoryItem::ToolCall(edit)),
        ];
        host.view
            .update(cx, |desk, cx| desk.receive(&id, batch, cx));
        w.render_frame(cx);
        w.click(("tool-group", 1usize), cx);
        assert!(w.try_find("diff-body").is_none());
        w.click("tool-step-1-0", cx);
        for switch in [false, true] {
            if switch {
                w.click("theme", cx);
            }
            w.render_frame(cx);
            assert!(w.find("diff-body").visible());
            let quads = w.painted_quads();
            let theme = Theme::global(cx);
            for color in [theme.danger, theme.success] {
                // 必须画出整行底色，标题里的红绿统计不能代替行高亮。
                assert!(quads.iter().any(|q| {
                    q.bounds.size.width.0 > 100.
                        && q.background
                            .as_solid()
                            .is_some_and(|bg| bg.a > 0. && bg.a < 1. && bg == color.opacity(bg.a))
                }));
            }
        }
        w.click("tool-copy-1-0", cx);
        assert_eq!(cx.read_from_clipboard().unwrap().text().unwrap(), original);

        // 失败回执会替换原差异。普通文本中的加减号不应触发差异视图。
        let update = CoreEvent::HistoryAppended(HistoryItem::ToolUpdate(ToolUpdateRecord {
            id: "edit".into(),
            status: Some(ToolStatus::Failed),
            outputs: vec![ToolOutputPart::Text("-失败\n+请重试".into())],
            exit_code: None,
            timing: None,
            raw_output: None,
        }));
        host.view
            .update(cx, |desk, cx| desk.receive(&id, vec![update], cx));
        w.render_frame(cx);
        assert!(w.find("tool-output-1-0").visible());
        assert!(w.try_find("diff-body").is_none());
    });
    host.close(cx);
}

#[gpui_kit::test]
fn completed_new_file_diff_scrolls_and_copies_all_lines(cx: &mut TestAppContext) {
    let host = Fixture::start(cx);
    host.window(cx, |w, cx| {
        let id = host.view.read(cx).active.clone().unwrap();
        let call = ToolCallRecord {
            id: "write".into(),
            name: Some("write".into()),
            title: "新建 main.rs".into(),
            category: Some(ToolCategory::Edit),
            origin: ToolOrigin::Builtin,
            status: ToolStatus::Completed,
            input: None,
            locations: vec![],
            outputs: vec![ToolOutputPart::Diff(goldbot_core::FileDiff {
                path: "main.rs".into(),
                old_text: None,
                new_text: format!(
                    "// {}\r\n{}fn main() {{}}",
                    "长行".repeat(100),
                    "// 注释\r\n".repeat(58)
                ),
            })],
        };
        let batch = vec![
            CoreEvent::TurnStarted {
                input: vec![HistoryItem::UserText {
                    text: "新建文件".into(),
                }],
            },
            CoreEvent::HistoryAppended(HistoryItem::ToolCall(call)),
            CoreEvent::TurnFinished {
                final_reply: None,
                duration_ms: None,
                status: TurnStatus::Completed,
            },
        ];
        host.view
            .update(cx, |desk, cx| desk.receive(&id, batch, cx));
        w.render_frame(cx);
        w.click(("tool-group", 1usize), cx);
        w.click("tool-step-1-0", cx);
        w.render_frame(cx);
        assert!(w.find("diff-body").bounds().size.height <= px(300.));
        let left = w.find(("line", 0usize)).bounds().left();
        w.scroll(
            "diff-body",
            ScrollDelta::Pixels(point(px(-120.), px(0.))),
            cx,
        );
        w.render_frame(cx);
        assert!(w.find(("line", 0usize)).bounds().left() < left);
        w.scroll(
            "diff-body",
            ScrollDelta::Pixels(point(px(120.), px(0.))),
            cx,
        );
        w.scroll(
            "diff-body",
            ScrollDelta::Pixels(point(px(0.), px(-1500.))),
            cx,
        );
        w.render_frame(cx);
        assert!(w.find(("line", 59usize)).visible());
        w.click("tool-copy-1-0", cx);
        let patch = cx.read_from_clipboard().unwrap().text().unwrap();
        assert!(patch.contains("@@ -0,0 +1,60 @@\n+// 长行"));
        assert!(patch.contains("+fn main() {}\n\\ No newline at end of file"));
    });
    host.close(cx);
}

#[gpui_kit::test]
fn opening_long_tool_history_keeps_the_clicked_row_in_place(cx: &mut TestAppContext) {
    let host = Fixture::start(cx);
    cx.simulate_window_resize(host.handle.into(), size(px(780.), px(520.)));
    host.window(cx, |w, cx| {
        let id = host.view.read(cx).active.clone().unwrap();
        let mut batch = vec![CoreEvent::TurnStarted {
            input: vec![HistoryItem::UserText {
                text: "查找入口".into(),
            }],
        }];
        for i in 0..25 {
            batch.push(tool_started(i));
            batch.push(result(i, false));
        }
        batch.push(CoreEvent::TurnFinished {
            final_reply: None,
            duration_ms: None,
            status: TurnStatus::Completed,
        });
        host.view
            .update(cx, |desk, cx| desk.receive(&id, batch, cx));
        w.render_frame(cx);
        let group = ("tool-group", 1usize);
        let top = w.find(group).bounds().top();
        let scroll = host.view.read(cx).chat().unwrap().scroll.clone();
        assert_eq!(scroll.max_offset_for_scrollbar().y, px(0.));
        w.click(group, cx);
        assert_eq!(w.find(group).bounds().top(), top);
        assert!(scroll.max_offset_for_scrollbar().y > px(0.));
        assert!(!scroll.is_following_tail());
        let first = w.find("tool-step-1-0").bounds().top();
        w.click("tool-step-1-0", cx);
        assert_eq!(w.find("tool-step-1-0").bounds().top(), first);
        assert!(w.find("tool-output-1-0").visible());
        w.click(group, cx);
        w.render_frame(cx);
        assert_eq!(scroll.max_offset_for_scrollbar().y, px(0.));
        assert!(scroll.is_following_tail());
        assert!(w.try_find("to-end").is_none());
    });
    host.close(cx);
}

pub(super) fn awaiting_write(
    cx: &mut TestAppContext,
    reply: Option<Value>,
) -> (Fixture, TestModel, goldbot_core::SessionHandle) {
    use goldbot_core::types::AssistMode;

    let mut responses = vec![tool(
        "write",
        json!({"path":"pending.txt","content":"not approved"}),
    )];
    responses.extend(reply);
    let model = TestModel::new(responses);
    let host = Fixture::open(cx, Some(&model));
    let handle = cx.read(|cx| host.view.read(cx).chat().unwrap().handle.clone());
    tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap()
        .block_on(handle.set_mode(AssistMode::Off))
        .unwrap();
    host.window(cx, |w, cx| {
        w.input("测试待审批写入", cx);
        w.click("send", cx);
    });
    host.until(cx, |d| {
        let history = &d.chat().unwrap().history;
        !history.submitting && !history.approvals.is_empty()
    });
    (host, model, handle)
}

#[gpui_kit::test]
fn guiding_in_a_narrow_window_replaces_stop_and_waits_for_acceptance(cx: &mut TestAppContext) {
    let reply = json!({"role":"assistant","content":"已改为只读分析"});
    let (host, model, handle) = awaiting_write(cx, Some(reply));
    let draft = "只分析，不写文件";
    cx.simulate_window_resize(host.handle.into(), size(px(620.), px(500.)));
    host.window(cx, |w, cx| {
        w.render_frame(cx);
        let stop = w.find("stop").bounds();
        assert!(stop.right() <= px(620.) && stop.bottom() <= px(500.));
        w.input(draft, cx);
        w.render_frame(cx);
        assert_eq!(w.find("send").bounds(), stop);
        assert!(w.try_find("stop").is_none() && w.try_find("enqueue").is_none());
        w.click("send", cx);
    });
    host.until(cx, |d| d.chat().unwrap().history.submitting);
    host.window(cx, |w, cx| {
        let chat = host.view.read(cx).chat().unwrap();
        assert_eq!(chat.input.read(cx).value().as_str(), draft);
        assert_eq!(chat.history.approvals.len(), 1);
        assert!(w.try_find("stop").is_none());
        w.click("send", cx);
        assert!(handle.snapshot().running && handle.snapshot().queued_messages.is_empty());
        w.click(("decision", 2usize), cx);
    });
    host.until(cx, |d| {
        let chat = d.chat().unwrap();
        !chat.busy() && chat.history.started.is_none()
    });
    cx.read(|cx| {
        let chat = host.view.read(cx).chat().unwrap();
        assert!(chat.input.read(cx).value().is_empty());
        let users: Vec<_> = chat
            .history
            .lines
            .iter()
            .filter_map(|line| match line {
                Line::User(text) => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(users, ["测试待审批写入", draft]);
    });
    let turns = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap()
        .block_on(handle.history())
        .unwrap();
    assert_eq!(turns.len(), 1);
    assert_eq!(turns[0].status, TurnStatus::Completed);
    assert!(!handle.cwd().join("pending.txt").exists());
    host.close(cx);
    let requests = model.requests();
    let last = requests[1]["messages"].as_array().unwrap().last().unwrap();
    assert_eq!(last["role"], "user");
    assert!(last["content"].as_str().unwrap().contains(draft));
}

#[gpui_kit::test]
fn sending_a_screenshot_and_text_during_a_turn_keeps_the_next_draft(cx: &mut TestAppContext) {
    let reply = json!({"role":"assistant","content":"已收到截图"});
    let (host, model, _) = awaiting_write(cx, Some(reply));
    let expected = paste_bitmap(&host, cx);
    host.window(cx, |w, cx| {
        w.input("看这张截图", cx);
        w.render_frame(cx);
        w.click("send", cx);
    });
    host.until(cx, |desk| desk.chat().unwrap().history.submitting);
    host.window(cx, |w, cx| {
        let chat = host.view.read(cx).chat().unwrap();
        assert_eq!(chat.files.len(), 1);
        assert_eq!(chat.input.read(cx).value().as_str(), "看这张截图");
        w.input("下一条草稿", cx);
        w.click(("decision", 2usize), cx);
    });
    host.until(cx, |desk| !desk.chat().unwrap().busy());
    cx.read(|cx| {
        let chat = host.view.read(cx).chat().unwrap();
        assert_eq!(chat.input.read(cx).value().as_str(), "下一条草稿");
        assert!(
            chat.history
                .lines
                .iter()
                .any(|line| matches!(line, Line::Picture(_)))
        );
    });
    host.close(cx);
    let requests = model.requests();
    let last = requests[1]["messages"].as_array().unwrap().last().unwrap();
    assert_eq!(last["content"][0]["image_url"]["url"], expected);
    assert_eq!(last["content"][1]["text"], "看这张截图");
}

#[gpui_kit::test]
fn stopping_before_an_enter_interjection_is_received_preserves_the_draft(cx: &mut TestAppContext) {
    let (host, model, handle) = awaiting_write(cx, None);
    paste_bitmap(&host, cx);
    let draft = "保留这条未送达的补充";
    host.window(cx, |w, cx| {
        w.input(draft, cx);
        w.press("enter", cx);
    });
    host.until(cx, |d| d.chat().unwrap().history.submitting);
    host.window(cx, |w, cx| {
        assert_eq!(
            host.view
                .read(cx)
                .chat()
                .unwrap()
                .input
                .read(cx)
                .value()
                .as_str(),
            draft
        );
        assert!(w.find("send").visible() && w.try_find("stop").is_none());
        w.press("escape", cx);
    });
    host.until(cx, |d| {
        let chat = d.chat().unwrap();
        !chat.busy() && chat.history.started.is_none()
    });
    cx.read(|cx| {
        let chat = host.view.read(cx).chat().unwrap();
        assert_eq!(chat.input.read(cx).value().as_str(), draft);
        assert_eq!(chat.files.len(), 1);
        assert!(chat.files[0].preview.is_some());
        assert!(
            !chat
                .history
                .lines
                .iter()
                .any(|line| matches!(line, Line::User(s) if s == draft))
        );
    });
    assert!(!handle.cwd().join("pending.txt").exists());
    host.close(cx);
    assert_eq!(model.requests().len(), 1);
}

#[gpui_kit::test]
fn skipping_a_question_with_an_interjection_does_not_resume_the_batch(cx: &mut TestAppContext) {
    let mut batch = tool(
        "question",
        json!({"text":"要继续吗？","options":["是","否"]}),
    );
    let write = tool(
        "write",
        json!({"path":"skipped.txt","content":"unexpected"}),
    );
    batch["tool_calls"]
        .as_array_mut()
        .unwrap()
        .push(write["tool_calls"][0].clone());
    let model = TestModel::new(vec![batch]);
    let host = Fixture::open(cx, Some(&model));
    host.window(cx, |w, cx| {
        w.input("先问我", cx);
        w.click("send", cx);
    });
    host.until(cx, |d| d.chat().unwrap().history.question.is_some());
    host.window(cx, |w, cx| w.input("/clear", cx));
    cx.run_until_parked();
    host.window(cx, |w, cx| {
        assert!(host.view.read(cx).ui.menu.is_none());
        w.press("enter", cx);
    });
    host.until(cx, |d| d.chat().unwrap().history.submitting);
    host.window(cx, |w, cx| w.input("还没发的新草稿", cx));
    host.window(cx, |w, cx| w.click("decline", cx));
    host.until(cx, |d| !d.chat().unwrap().busy());
    cx.read(|cx| {
        let chat = host.view.read(cx).chat().unwrap();
        assert_eq!(chat.input.read(cx).value().as_str(), "还没发的新草稿");
        assert_eq!(chat.drafts.returned[0].text, "/clear");
        assert!(!chat.handle.cwd().join("skipped.txt").exists());
    });
    host.close(cx);
    assert_eq!(model.requests().len(), 1);
}

#[gpui_kit::test]
fn cancelling_a_folded_approval_stops_activity_and_unblocks_project_removal(
    cx: &mut TestAppContext,
) {
    let (host, model, handle) = awaiting_write(cx, None);
    host.window(cx, |w, cx| {
        let chat = host.view.read(cx).chat().unwrap();
        assert!(chat.progress_tick.is_some());
        assert!(w.find(("tool-group", 1usize)).visible());
        assert!(w.try_find("tool-step-1-0").is_none());
        assert!(w.try_find("turn-progress").is_none());
        assert!(w.find(("decision", 3usize)).visible());
        start_removal(w, cx, 0);
        assert!(w.try_find("confirm-remove").is_none());
        w.press("escape", cx);
        w.input("撤回草稿", cx);
        w.render_frame(cx);
        w.press("secondary-a", cx);
        w.press("backspace", cx);
        w.render_frame(cx);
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
        w.click("stop", cx);
    });
    host.until(cx, |d| {
        let chat = d.chat().unwrap();
        !chat.busy() && chat.progress_tick.is_none() && !chat.history.needs_attention()
    });
    host.window(cx, |w, cx| {
        let chat = host.view.read(cx).chat().unwrap();
        assert!(chat.history.started.is_none());
        assert!(matches!(&chat.history.lines[1], Line::Tools(steps) if !steps[0].running()));
        assert!(w.try_find("turn-progress").is_none());
        assert!(w.try_find(("decision", 3usize)).is_none());
        start_removal(w, cx, 0);
        assert!(w.find("confirm-remove").visible());
        w.click("cancel-remove", cx);
    });
    assert!(!handle.cwd().join("pending.txt").exists());
    host.close(cx);
    assert_eq!(model.requests().len(), 1);
}
