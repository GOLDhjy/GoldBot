//! 三个动态成员先各自读文件，再等待模型。主代理随后发言并进入等待。
use super::*;
use CoreEvent::HistoryAppended;
use goldbot_core::{
    AgentView, ToolCallRecord, ToolOrigin, ToolStatus, WorkerEvent, WorkerPhase::*,
};

const MEMBERS: [(&str, &str, &str); 3] = [
    ("core-arch-scout", "核心分层", "engine.rs"),
    ("entrypoints-scout", "入口接线", "main.rs"),
    ("runbook-scout", "本地运行手册", "README.md"),
];

fn report(i: usize, phase: WorkerPhase) -> Box<WorkerReport> {
    Box::new(WorkerReport {
        phase,
        dispatch: 1,
        runs: 1,
        elapsed_ms: (if phase == Completed { 33_000 } else { 27_000 }) - i as u64 * 2_000,
        group_id: "scouts".into(),
        ..Default::default()
    })
}

pub(super) fn member(i: usize, phase: WorkerPhase) -> CoreEvent {
    let (name, task, _) = MEMBERS[i];
    HistoryAppended(HistoryItem::Worker {
        id: name.into(),
        title: format!("{name} · {task}"),
        state: match phase {
            Completed => ActivityState::Completed,
            Failed | TimedOut => ActivityState::Failed,
            Cancelled => ActivityState::Cancelled,
            _ => ActivityState::Running,
        },
        report: Some(report(i, phase)),
    })
}

fn call(name: &str) -> CoreEvent {
    HistoryAppended(HistoryItem::ToolCall(ToolCallRecord {
        id: name.into(),
        name: Some(name.into()),
        title: "主代理工具".into(),
        origin: ToolOrigin::Builtin,
        category: None,
        status: ToolStatus::InProgress,
        input: None,
        locations: vec![],
        outputs: vec![],
    }))
}

pub(super) fn scenario() -> Vec<CoreEvent> {
    let mut batch = vec![CoreEvent::TurnStarted {
        input: vec![HistoryItem::UserText {
            text: "请并行梳理核心分层、入口接线和本地运行手册。".into(),
        }],
    }];
    batch.extend((0..3).map(|i| member(i, Running)));
    let mut agents = Vec::new();
    for (i, (name, _, file)) in MEMBERS.into_iter().enumerate() {
        for detail in [
            WorkerEvent::ToolStarted {
                call_id: name.into(),
                name: "read".into(),
                category: Some(goldbot_core::ToolCategory::Read),
                target: Some(file.into()),
            },
            WorkerEvent::ToolFinished {
                call_id: name.into(),
                exit_code: 0,
                summary: "已读取文件内容".into(),
            },
        ] {
            batch.push(HistoryAppended(HistoryItem::WorkerDetail {
                id: name.into(),
                dispatch: 1,
                detail,
            }));
        }
        agents.push(AgentView {
            worker_id: name.into(),
            current: "等待模型响应".into(),
            active: true,
            report: Some(report(i, Running)),
            ..Default::default()
        });
    }
    batch.extend([
        CoreEvent::AgentsChanged(agents),
        HistoryAppended(HistoryItem::AssistantText {
            text: "三个子智能体已并行开工，分别负责核心分层、入口接线和本地运行手册。我先等它们返回结果。".into(),
        }),
        call("wait_agent"),
    ]);
    batch
}

pub(super) fn finish() -> Vec<CoreEvent> {
    vec![
        member(1, Completed),
        member(2, Completed),
        HistoryAppended(HistoryItem::AssistantText {
            text: "\n\n已核对三处入口。终端和桌面共用核心引擎，本地运行步骤见 `README.md`。".into(),
        }),
        CoreEvent::TurnFinished {
            status: TurnStatus::Completed,
            duration_ms: Some(117_000),
            final_reply: None,
        },
    ]
}

pub(super) fn check_waiting(w: &Window) {
    let header = ("detail", 1usize);
    assert_eq!(w.find_all(header).len(), 1);
    assert!(w.find(header).label().unwrap().contains("本轮"));
    assert!(w.find(header).bounds().top() >= w.find(("copy", 4usize)).bounds().bottom());
    assert!(w.try_find("turn-progress").is_none());
    for (i, (name, _, file)) in MEMBERS.iter().enumerate() {
        let link = ("worker-link", i + 1);
        assert_eq!(w.find_all(link).len(), 1);
        let row = w.find(link);
        let text = row.label().unwrap();
        assert!(row.visible() && text.contains(name) && text.contains("等待模型响应"));
        assert!(text.contains(file) && !text.contains("已读取文件内容"));
    }
}

#[gpui_kit::test]
fn parallel_batches_share_one_clock_and_leave_graph_in_place(cx: &mut TestAppContext) {
    let host = Fixture::start(cx);
    host.window(cx, |w, cx| {
        let key = host.view.read(cx).active.clone().unwrap();
        let batch = |id: &str, graph: bool, phase| {
            let mut item = worker(id, phase);
            let HistoryItem::Worker {
                report: Some(report),
                ..
            } = &mut item
            else {
                unreachable!()
            };
            report.group_id = id.to_owned();
            report.node = graph.then(|| "检查配置".into());
            HistoryAppended(item)
        };
        host.view.update(cx, |d, cx| {
            d.receive(
                &key,
                vec![
                    CoreEvent::TurnStarted { input: vec![] },
                    batch("first", false, Running),
                    batch("graph", true, Running),
                    batch("second", false, Queued),
                    HistoryAppended(HistoryItem::AssistantText {
                        text: "等待结果".into(),
                    }),
                ],
                cx,
            )
        });
        w.render_frame(cx);
        w.click("review", cx);
        let first = ("detail", 0usize);
        let graph = ("detail", 1usize);
        let second = ("detail", 2usize);
        assert!(w.find(graph).label().unwrap().contains("任务图"));
        assert!(w.try_find(("worker-link", 1usize)).is_none());
        assert!(w.find(graph).bounds().bottom() < w.find(("copy", 3usize)).bounds().top());
        assert!(w.find(first).label().unwrap().contains("本轮"));
        assert!(!w.find(second).label().unwrap().contains("本轮"));
        w.click(first, cx);
        assert!(
            w.find(("worker-link", 2usize))
                .label()
                .unwrap()
                .contains("排队中")
        );
        host.view.update(cx, |d, cx| {
            d.receive(&key, vec![batch("first", false, Failed)], cx)
        });
        w.render_frame(cx);
        assert!(w.find(first).label().unwrap().contains("失败"));
        assert!(w.find(first).bounds().bottom() < w.find(graph).bounds().top());
        assert!(w.find(second).label().unwrap().contains("本轮"));
        assert!(w.find(("worker-link", 2usize)).visible());
    });
    host.close(cx);
}

#[gpui_kit::test]
fn live_workers_follow_text_then_return_once_to_dispatch(cx: &mut TestAppContext) {
    let host = Fixture::start(cx);
    host.window(cx, |w, cx| {
        let key = host.view.read(cx).active.clone().unwrap();
        let receive =
            |events, cx: &mut App| host.view.update(cx, |d, cx| d.receive(&key, events, cx));
        let mut events = scenario();
        let text = events.split_off(events.len() - 2);
        receive(events, cx);
        w.render_frame(cx);
        w.click("review", cx);
        w.click("composer-input", cx);
        let focus = w.focused(cx);
        receive(text, cx);
        w.render_frame(cx);
        assert_eq!(focus, w.focused(cx));
        check_waiting(w);
        w.click(("worker-link", 2usize), cx);
        assert!(w.find(("worker-details", 2usize)).visible());
        w.click("hide-review", cx);
        receive(vec![member(0, Completed)], cx);
        w.render_frame(cx);
        let header = ("detail", 1usize);
        assert!(w.find(header).label().unwrap().contains("完成 1"));
        assert!(
            w.find(("worker-link", 1usize))
                .label()
                .unwrap()
                .contains("已完成")
        );
        assert!(w.find(("worker-link", 3usize)).visible());
        receive(finish(), cx);
        w.render_frame(cx);
        assert_eq!(w.find_all(header).len(), 1);
        assert!(w.find(header).bounds().bottom() < w.find(("copy", 4usize)).bounds().top());
        assert!(w.find(header).label().unwrap().contains("全部完成"));
        assert!(w.try_find(("worker-link", 2usize)).is_none());
        w.click(header, cx);
        assert!(w.find(("worker-link", 2usize)).visible());
    });
    host.close(cx);
}

#[gpui_kit::test]
fn manual_fold_survives_switch_and_fresh_dispatch_ignores_late_frames(cx: &mut TestAppContext) {
    let host = Fixture::start(cx);
    let header = ("detail", 1usize);
    let key = host.window(cx, |w, cx| {
        let key = host.view.read(cx).active.clone().unwrap();
        host.view
            .update(cx, |d, cx| d.receive(&key, scenario(), cx));
        w.render_frame(cx);
        w.click("review", cx);
        w.click(header, cx);
        w.click("new", cx);
        key
    });
    host.ready(cx);
    host.window(cx, |w, cx| {
        let other = host.view.read(cx).active.clone().unwrap();
        assert_ne!(key, other);
        host.view.update(cx, |d, cx| {
            d.receive(&key, vec![member(0, TimedOut), member(1, Cancelled)], cx);
            d.receive(&other, scenario(), cx);
        });
        w.render_frame(cx);
        w.click("review", cx);
        check_waiting(w);
        w.click("back", cx);
        assert!(w.find(header).label().unwrap().contains("超时 1"));
        assert!(w.try_find(("worker-link", 1usize)).is_none());
        let mut next = member(0, Running);
        let HistoryAppended(HistoryItem::Worker {
            report: Some(r), ..
        }) = &mut next
        else {
            unreachable!()
        };
        r.dispatch = 2;
        r.group_id = "next".into();
        host.view.update(cx, |d, cx| {
            d.receive(
                &key,
                vec![
                    member(2, Completed),
                    CoreEvent::TurnFinished {
                        status: TurnStatus::Completed,
                        duration_ms: None,
                        final_reply: None,
                    },
                    CoreEvent::TurnStarted { input: vec![] },
                    next,
                    member(0, Failed),
                    CoreEvent::AgentsChanged(vec![AgentView {
                        active: true,
                        worker_id: MEMBERS[0].0.into(),
                        current: "迟到".into(),
                        report: Some(report(0, Running)),
                        ..Default::default()
                    }]),
                    call("read"),
                ],
                cx,
            )
        });
        w.render_frame(cx);
        assert!(w.try_find(("worker-link", 1usize)).is_none());
        assert!(w.find(("tool-group", 6usize)).visible());
        let link = w.find(("worker-link", 5usize));
        let label = link.label().unwrap();
        assert!(link.visible() && label.contains("运行中") && !label.contains("迟到"));
        assert!(!label.contains("engine.rs"));
        assert!(link.bounds().top() > w.find(("tool-group", 6usize)).bounds().top());
    });
    host.close(cx);
}

#[gpui_kit::test]
fn delegated_write_keeps_approval_and_live_progress_together(cx: &mut TestAppContext) {
    let model = TestModel::new(vec![
        delegate(
            "spawn_agent",
            json!({
                "name":"示例", "description":"整理清单", "prompt":"内部指令，写入测试清单"
            }),
        ),
        tool("write", json!({"path":"pending.txt","content":"不应写入"})),
    ]);
    let host = Fixture::open(cx, Some(&model));
    let handle = cx.read(|cx| host.view.read(cx).chat().unwrap().handle.clone());
    tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap()
        .block_on(handle.set_mode(goldbot_core::types::AssistMode::Off))
        .unwrap();
    host.window(cx, |w, cx| {
        w.input("请子智能体整理清单", cx);
        w.click("send", cx);
    });
    host.until(cx, |desk| {
        !desk.chat().unwrap().history.approvals.is_empty()
    });
    host.window(cx, |w, cx| {
        assert!(w.find(("decision", 3usize)).visible());
        let line = host.view.read(cx).chat().unwrap().history.worker_rows[0];
        let link = w.find(("worker-link", line));
        let text = link.label().unwrap();
        assert!(link.visible() && text.contains("整理清单"));
        assert!(!text.contains("内部指令") && !text.contains("不应写入"));
        assert!(w.find("turn-progress").visible());
        w.click("stop", cx);
    });
    host.until(cx, |desk| !desk.chat().unwrap().busy());
    host.window(cx, |w, _| {
        assert!(w.try_find("turn-progress").is_none());
        assert!(w.try_find(("decision", 3usize)).is_none());
        assert!(!handle.cwd().join("pending.txt").exists());
    });
    host.close(cx);
    assert_eq!(model.requests().len(), 2);
}
