use goldbot_core::types::{TodoItem, TodoStatus};

use super::*;

fn item(label: &str, status: TodoStatus) -> TodoItem {
    TodoItem {
        label: label.into(),
        status,
    }
}

#[gpui_kit::test]
fn docked_todo_panel_stays_fixed_above_composer_and_updates_in_place(cx: &mut TestAppContext) {
    let host = Fixture::start(cx);
    host.window(cx, |w, cx| {
        let id = host.view.read(cx).active.clone().unwrap();
        let mut batch = vec![CoreEvent::TurnStarted {
            input: vec![HistoryItem::UserText {
                text: "完成多步重构".into(),
            }],
        }];
        // 填充足够多的历史行以便触发滚动，验证待办面板不会随消息流滚走。
        for i in 0..30 {
            batch.push(CoreEvent::HistoryAppended(HistoryItem::AssistantText {
                text: format!("过程说明第 {i} 行\n\n"),
            }));
        }
        batch.push(CoreEvent::TodosChanged(vec![
            item("解耦核心 Todo 事件", TodoStatus::Running),
            item("固定展示待办面板", TodoStatus::Pending),
        ]));
        host.view
            .update(cx, |desk, cx| desk.receive(&id, batch, cx));
        w.render_frame(cx);

        let before = w.find("todo-panel").bounds();
        let composer = w.find("composer-input").bounds();
        assert!(
            before.bottom() <= composer.top(),
            "todo panel should stay docked above composer: {before:?} vs {composer:?}"
        );
        assert!(w.find("todo-items").visible());
        let line_count = host.view.read(cx).chat().unwrap().history.lines.len();

        // 向上滚动消息列表后，固定待办面板位置不变。
        host.view
            .read(cx)
            .chat()
            .unwrap()
            .scroll
            .scroll_to_reveal_item(0);
        w.render_frame(cx);
        assert_eq!(w.find("todo-panel").bounds(), before);

        // 连续多次更新待办：原地刷新，不向消息流追加新行。
        host.view.update(cx, |desk, cx| {
            desk.receive(
                &id,
                vec![
                    CoreEvent::TodosChanged(vec![
                        item("解耦核心 Todo 事件", TodoStatus::Done),
                        item("固定展示待办面板", TodoStatus::Running),
                    ]),
                    CoreEvent::TodosChanged(vec![
                        item("解耦核心 Todo 事件", TodoStatus::Done),
                        item("固定展示待办面板", TodoStatus::Done),
                    ]),
                ],
                cx,
            );
        });
        w.render_frame(cx);
        assert_eq!(
            host.view.read(cx).chat().unwrap().history.lines.len(),
            line_count
        );
        assert!(w.find("todo-items").visible());

        // 全部完成后自动收起为固定单行摘要，点击可随时重新展开。
        host.view.update(cx, |desk, cx| {
            desk.receive(
                &id,
                vec![CoreEvent::TurnFinished {
                    final_reply: None,
                    status: TurnStatus::Completed,
                    duration_ms: Some(1500),
                }],
                cx,
            );
        });
        w.render_frame(cx);
        assert!(w.find("todo-panel").visible());
        assert!(w.try_find("todo-items").is_none());

        w.click("todo-toggle", cx);
        w.render_frame(cx);
        assert!(w.find("todo-items").visible());

        w.click("todo-toggle", cx);
        w.render_frame(cx);
        assert!(w.try_find("todo-items").is_none());

        // 开启下一轮新任务后自动清空旧待办。
        host.view.update(cx, |desk, cx| {
            desk.receive(
                &id,
                vec![CoreEvent::TurnStarted {
                    input: vec![HistoryItem::UserText {
                        text: "下一个问题".into(),
                    }],
                }],
                cx,
            );
        });
        w.render_frame(cx);
        assert!(w.try_find("todo-panel").is_none());
    });
    host.close(cx);
}

#[gpui_kit::test]
fn live_todo_tool_updates_docked_panel_and_persists_single_snapshot(cx: &mut TestAppContext) {
    let model = TestModel::new(vec![
        tool(
            "todo",
            json!({"items":[
                {"label":"核对事件流","status":"running"},
                {"label":"验证桌面面板","status":"pending"}
            ]}),
        ),
        tool(
            "todo",
            json!({"items":[
                {"label":"核对事件流","status":"done"},
                {"label":"验证桌面面板","status":"done"}
            ]}),
        ),
        json!({"role":"assistant","content":"全部完成"}),
    ]);
    let host = Fixture::open(cx, Some(&model));
    host.window(cx, |w, cx| {
        w.input("按步骤执行", cx);
        w.click("send", cx);
    });
    host.until(cx, |desk| {
        let Some(chat) = desk.chat() else {
            return false;
        };
        !chat.busy()
            && chat.history.lines.len() == 2
            && chat.history.todos.len() == 2
            && chat
                .history
                .todos
                .iter()
                .all(|todo| todo.status == TodoStatus::Done)
    });
    host.window(cx, |w, cx| {
        let (handle, snapshot_todos, live_todos) = {
            let chat = host.view.read(cx).chat().unwrap();
            (
                chat.handle.clone(),
                chat.handle.snapshot().todos,
                chat.history.todos.clone(),
            )
        };
        assert_eq!(snapshot_todos.len(), 2);
        assert!(
            snapshot_todos
                .iter()
                .all(|todo| todo.status == TodoStatus::Done)
        );
        let todo_bounds = w.find("todo-panel").bounds();
        let composer_bounds = w.find("composer-input").bounds();
        assert!(todo_bounds.bottom() <= composer_bounds.top());
        // 全部完成后自动收起为单行摘要，点击可展开查看明细。
        assert!(w.try_find("todo-items").is_none());
        w.click("todo-toggle", cx);
        w.render_frame(cx);
        assert!(w.find("todo-items").visible());

        // 历史仅保存一份最新 Todo 快照，且重放后状态一致。
        let turns = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(handle.history())
            .unwrap();
        let todo_events: Vec<_> = turns[0]
            .items
            .iter()
            .filter(|item| matches!(item, HistoryItem::Todo { .. }))
            .collect();
        assert_eq!(todo_events.len(), 1);
        let replayed = crate::timeline::Timeline::replay(turns);
        assert_eq!(replayed.todos, live_todos);
        assert!(!replayed.todo_expanded);
    });
    assert_eq!(model.requests().len(), 3);
    host.close(cx);
}
