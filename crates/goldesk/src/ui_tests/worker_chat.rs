use super::*;
mod live;

#[cfg(windows)]
mod native;

use crate::timeline::{Line, Row, Timeline};
use goldbot_core::{ActivityState, WorkerPhase, WorkerReport};

/// 派发和等待同批返回，避免主代理与子智能体竞速消费回环响应。
fn delegate(name: &str, args: Value) -> Value {
    let mut calls = tool(name, args);
    let mut wait = tool("wait_agent", json!({}));
    wait["tool_calls"][0]["id"] = json!(format!("wait_{name}"));
    calls["tool_calls"]
        .as_array_mut()
        .unwrap()
        .push(wait["tool_calls"][0].take());
    calls
}

fn worker(id: &str, phase: WorkerPhase) -> HistoryItem {
    HistoryItem::Worker {
        id: id.into(),
        title: "审查 · 导出权限".into(),
        state: match phase {
            WorkerPhase::TimedOut | WorkerPhase::Failed => ActivityState::Failed,
            WorkerPhase::Completed => ActivityState::Completed,
            _ => ActivityState::Running,
        },
        report: Some(Box::new(WorkerReport {
            group_id: "batch".into(),
            dispatch: 1,
            phase,
            runs: 1,
            elapsed_ms: 3400,
            ..Default::default()
        })),
    }
}

#[test]
fn replay_keeps_group_heads_across_turns_and_hides_dispatch_payloads() {
    use goldbot_core::{HistoryEvent, TurnHistory};
    let command =
        |value| HistoryItem::from_event(&serde_json::from_value::<HistoryEvent>(value).unwrap());
    // 旧记录可能跨轮重复 ID 和组名，不能把缺少派发编号的记录当成可续派成员。
    let worker = |id, phase| {
        let mut item = worker(id, phase);
        if let HistoryItem::Worker {
            report: Some(report),
            ..
        } = &mut item
        {
            report.dispatch = 0;
        }
        item
    };
    let turn = TurnHistory {
        status: TurnStatus::Completed,
        duration_ms: Some(1234),
        items: vec![
            HistoryItem::UserText {
                text: "审查代码".into(),
            },
            command(json!({"event":"tool","toolCallId":"1","title":"调度",
                "name":"spawn_agent","rawInput":{"prompt":"隐藏任务指令"}})),
            worker("a", WorkerPhase::Running),
            command(
                json!({"event":"tool_update","toolCallId":"1","status":"completed",
                "rawOutput":{"output":"隐藏原始回执"}}),
            ),
            HistoryItem::AssistantText {
                text: "另一个模块也需要核对".into(),
            },
            worker("b", WorkerPhase::Running),
            worker("a", WorkerPhase::Completed),
            worker("b", WorkerPhase::TimedOut),
            HistoryItem::AssistantText {
                text: "部分超时".into(),
            },
        ],
    };
    let log = Timeline::replay(vec![turn.clone(), turn]);
    assert_eq!(log.worker_rows, [1, 3, 6, 8]);
    assert_eq!(log.worker_groups[&1], [1, 3]);
    assert_eq!(log.worker_groups[&6], [6, 8]);
    assert_eq!(log.row_for_line(3), log.row_for_line(1));
    assert_eq!(log.row_for_line(8), log.row_for_line(6));
    assert!(log.rows.contains(&Row::Line(1)));
    assert!(!log.rows.contains(&Row::Line(3)));
    assert!(!log.lines.iter().any(|line| matches!(line, Line::Tools(_))));
}

#[gpui_kit::test]
fn streaming_worker_updates_keep_the_reading_position(cx: &mut TestAppContext) {
    use CoreEvent::HistoryAppended;
    let host = Fixture::start(cx);
    host.window(cx, |w, cx| {
        let key = host.view.read(cx).active.clone().unwrap();
        let mut batch = vec![CoreEvent::TurnStarted { input: Vec::new() }];
        batch.extend((0..200).map(|i| {
            HistoryAppended(HistoryItem::UserText {
                text: format!("上文第 {i} 条"),
            })
        }));
        batch.push(HistoryAppended(worker("a", WorkerPhase::Running)));
        host.view
            .update(cx, |desk, cx| desk.receive(&key, batch, cx));
        w.render_frame(cx);
        w.click("review", cx);
        assert!(w.find(("worker-link", 200usize)).visible());
        let scroll = host.view.read(cx).chat().unwrap().scroll.clone();
        w.scroll(
            SharedString::from(format!("messages-{key}")),
            ScrollDelta::Pixels(point(px(0.), px(1250.))),
            cx,
        );
        let reading = scroll.logical_scroll_top();
        assert!(!scroll.is_following_tail());
        host.view.update(cx, |desk, cx| {
            desk.receive(
                &key,
                vec![
                    HistoryAppended(worker("b", WorkerPhase::Running)),
                    HistoryAppended(worker("a", WorkerPhase::Completed)),
                    HistoryAppended(HistoryItem::WorkerDetail {
                        dispatch: 1,
                        id: "b".into(),
                        detail: goldbot_core::WorkerEvent::Message {
                            kind: goldbot_core::WorkerMessageKind::Progress,
                            text: "检查中".into(),
                        },
                    }),
                ],
                cx,
            )
        });
        w.render_frame(cx);
        assert_eq!(scroll.logical_scroll_top(), reading);
        assert!(!scroll.is_following_tail());
        host.view.update(cx, |desk, cx| {
            desk.receive(
                &key,
                vec![
                    HistoryAppended(HistoryItem::AssistantText {
                        text: "等最后一项结果。".into(),
                    }),
                    HistoryAppended(worker("b", WorkerPhase::TimedOut)),
                ],
                cx,
            )
        });
        w.render_frame(cx);
        assert_eq!(scroll.logical_scroll_top(), reading);
        assert!(!scroll.is_following_tail());
        w.click("to-end", cx);
        assert!(
            w.find(("detail", 200usize))
                .label()
                .unwrap()
                .contains("超时 1")
        );
        assert!(w.try_find(("worker-link", 201usize)).is_none());
    });
    host.close(cx);
}

#[gpui_kit::test]
fn worker_summary_keyboard_selection_survives_receipts_and_locates_member(cx: &mut TestAppContext) {
    use CoreEvent::HistoryAppended;
    let host = Fixture::start(cx);
    let header = ("detail", 1usize);
    let link = ("worker-link", 2usize);
    let key = host.window(cx, |w, cx| {
        let key = host.view.read(cx).active.clone().unwrap();
        host.view.update(cx, |desk, cx| {
            desk.receive(
                &key,
                vec![
                    CoreEvent::TurnStarted {
                        input: vec![HistoryItem::UserText {
                            text: "审查导出".into(),
                        }],
                    },
                    HistoryAppended(worker("a", WorkerPhase::Running)),
                ],
                cx,
            )
        });
        w.render_frame(cx);
        w.click("review", cx);
        assert!(w.find(header).label().unwrap().contains("审查 · 导出权限"));
        w.focus(&host.view.read(cx).ui.focus.clone(), cx);
        key
    });
    for _ in 0..32 {
        if host.window(cx, |w, cx| {
            w.press("tab", cx);
            w.find(header).focused() == Some(true)
        }) {
            break;
        }
    }
    host.window(cx, |w, cx| {
        assert_eq!(w.find(header).focused(), Some(true));
        assert!(w.find(("worker-link", 1usize)).visible());
        w.press("enter", cx);
        assert!(w.try_find(("worker-link", 1usize)).is_none());
        w.press("enter", cx);
        assert!(w.find(("worker-link", 1usize)).visible());
        host.view.update(cx, |desk, cx| {
            desk.receive(
                &key,
                vec![
                    HistoryAppended(worker("b", WorkerPhase::Running)),
                    HistoryAppended(worker("a", WorkerPhase::Completed)),
                    HistoryAppended(worker("b", WorkerPhase::TimedOut)),
                    HistoryAppended(HistoryItem::AssistantText {
                        text: "第二项超时。".into(),
                    }),
                    CoreEvent::TurnFinished {
                        status: TurnStatus::Completed,
                        duration_ms: Some(5000),
                        final_reply: None,
                    },
                ],
                cx,
            )
        });
        w.render_frame(cx);
        assert!(w.find(link).visible());
        assert!(w.try_find(("detail", 2usize)).is_none());
        w.click(header, cx);
        assert!(w.find(header).label().unwrap().contains("子智能体 · 2 项"));
        assert!(w.find(header).label().unwrap().contains("超时 1"));
        assert!(w.try_find(link).is_none());
        w.click(header, cx);
        w.click(link, cx);
        assert!(w.find(("worker-details", 2usize)).visible());
        assert!(w.try_find(("worker-details", 1usize)).is_none());
        assert_eq!(
            host.view.read(cx).chat().unwrap().input.read(cx).value(),
            ""
        );
    });
    host.close(cx);
}
