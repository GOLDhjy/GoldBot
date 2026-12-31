#[cfg(windows)]
mod native;

use goldbot_core::{
    ActivityState, AgentView, TurnHistory, WorkerEvent, WorkerMessageKind, WorkerPhase,
    WorkerReport, usage::Counts,
};

use super::*;
use crate::timeline::{Line, Timeline};

fn worker(id: &str, state: ActivityState) -> CoreEvent {
    CoreEvent::HistoryAppended(HistoryItem::Worker {
        id: id.to_owned(),
        title: format!("{id} · 检查工作树"),
        state,
        report: None,
    })
}

#[gpui_kit::test]
fn worker_summary_groups_live_and_finished_jobs_and_keeps_details(cx: &mut TestAppContext) {
    let host = Fixture::start(cx);
    host.window(cx, |w, cx| {
        let id = host.view.read(cx).active.clone().unwrap();
        let events = vec![
            CoreEvent::TurnStarted { input: vec![] },
            worker("Trace ui", ActivityState::Running),
            CoreEvent::HistoryAppended(HistoryItem::WorkerDetail {
                dispatch: 0,
                id: "Trace ui".into(),
                detail: WorkerEvent::Message {
                    kind: WorkerMessageKind::Progress,
                    text: "检查结束".into(),
                },
            }),
            worker("Trace ui", ActivityState::Completed),
            worker("Core git", ActivityState::Running),
        ];
        host.view
            .update(cx, |desk, cx| desk.receive(&id, events, cx));
        w.render_frame(cx);
        if !host.view.read(cx).chat().unwrap().show_review {
            w.click("review", cx);
        }
        w.click("worker-summary", cx);
        assert!(w.find("workers-active").visible());
        assert!(w.find("workers-ended").visible());
        let done = ("worker", 0usize);
        let active = ("worker", 1usize);
        let detail = ("worker-details", 0usize);
        assert!(w.find(active).bounds().top() < w.find(done).bounds().top());
        w.click(done, cx);
        assert!(w.find(detail).visible());
        assert!(
            host.view
                .read(cx)
                .chat()
                .unwrap()
                .history
                .expanded
                .is_empty()
        );
        host.view.update(cx, |desk, cx| {
            desk.receive(
                &id,
                vec![CoreEvent::TurnFinished {
                    final_reply: None,
                    duration_ms: None,
                    status: TurnStatus::Cancelled,
                }],
                cx,
            )
        });
        w.render_frame(cx);
        assert!(w.try_find("workers-active").is_none());
        assert!(w.find("workers-ended").visible());
        assert!(w.find(detail).visible());
        w.click(done, cx);
        assert!(w.try_find(detail).is_none());
    });
    host.close(cx);
}

fn job(id: &str, title: &str, report: WorkerReport) -> HistoryItem {
    let state = match report.phase {
        WorkerPhase::Completed => ActivityState::Completed,
        WorkerPhase::Skipped | WorkerPhase::Cancelled => ActivityState::Cancelled,
        WorkerPhase::TimedOut | WorkerPhase::Failed | WorkerPhase::Incomplete => {
            ActivityState::Failed
        }
        _ => ActivityState::Running,
    };
    HistoryItem::Worker {
        id: id.to_owned(),
        title: title.to_owned(),
        state,
        report: Some(Box::new(report)),
    }
}

fn progress(id: &str, report: WorkerReport, current: &str) -> AgentView {
    AgentView {
        worker_id: id.to_owned(),
        active: true,
        current: current.into(),
        report: Some(Box::new(report)),
        ..Default::default()
    }
}

fn detail(id: &str, detail: WorkerEvent) -> HistoryItem {
    HistoryItem::WorkerDetail {
        dispatch: 0,
        id: id.into(),
        detail,
    }
}

// 模拟派发编号引入前的旧记录，任务图与同名动态成员有独立分组。
pub(crate) fn sample() -> Vec<CoreEvent> {
    let batch = WorkerReport {
        group_id: "review".into(),
        ..Default::default()
    };
    let graph = |name: &str| WorkerReport {
        node: Some(name.into()),
        group_id: "build".into(),
        ..Default::default()
    };
    let mut events = vec![CoreEvent::TurnStarted {
        input: vec![HistoryItem::UserText {
            text: "检查导出功能的改动，重点看权限和边界情况，再整理测试结果。".into(),
        }],
    }];
    let items = [
        HistoryItem::AssistantText {
            text: "我会并行检查导出权限、文件格式和空数据处理。等构建和回归测试都有结果后，再汇总需要修改的地方。".into(),
        },
        job("perm", "代码审查 · 导出权限", batch.clone()),
        job("format", "代码审查 · 文件格式", batch.clone()),
        job("empty", "边界检查 · 空数据导出", batch.clone()),
        detail("perm", WorkerEvent::ToolStarted {
            call_id: "read".into(), name: "read".into(),
            category: Some(goldbot_core::ToolCategory::Read),
            target: Some("src/export/policy.rs".into()),
        }),
        detail("perm", WorkerEvent::ToolFinished {
            call_id: "read".into(), exit_code: 0, summary: "已读取 86 行".into(),
        }),
        detail("perm", WorkerEvent::Usage { used: 17495, size: 128000 }),
        detail("format", WorkerEvent::Message {
            kind: WorkerMessageKind::Progress,
            text: "CSV 与 JSON 均保留了中文字段名。".into(),
        }),
        job("format", "代码审查 · 文件格式", WorkerReport {
            phase: WorkerPhase::Completed, runs: 1, elapsed_ms: 21420,
            usage: Counts { reported: 2, tokens: 8250, missing: 0 },
            ..batch.clone()
        }),
        job("build", "构建 · DAG · build", graph("build")),
        job("tests", "回归测试 · DAG · tests", graph("tests")),
        job("report", "汇总 · DAG · report", WorkerReport {
            phase: WorkerPhase::Waiting,
            dependencies: vec!["build".into(), "tests".into()],
            waiting_for: vec!["build".into(), "tests".into()],
            ..graph("report")
        }),
    ];
    events.extend(items.into_iter().map(CoreEvent::HistoryAppended));
    events.push(CoreEvent::AgentsChanged(vec![
        progress(
            "perm",
            WorkerReport {
                phase: WorkerPhase::Running,
                runs: 2,
                elapsed_ms: 73610,
                usage: Counts {
                    reported: 4,
                    tokens: 23160,
                    missing: 1,
                },
                ..batch
            },
            "搜索文件 src/export",
        ),
        progress(
            "build",
            WorkerReport {
                phase: WorkerPhase::Running,
                runs: 1,
                elapsed_ms: 18420,
                usage: Counts {
                    reported: 1,
                    tokens: 3722,
                    missing: 0,
                },
                ..graph("build")
            },
            "执行命令",
        ),
        progress(
            "tests",
            WorkerReport {
                phase: WorkerPhase::Retrying,
                runs: 1,
                elapsed_ms: 14325,
                usage: Counts {
                    reported: 0,
                    tokens: 0,
                    missing: 1,
                },
                ..graph("tests")
            },
            "重试模型请求",
        ),
    ]));
    events
}

#[gpui_kit::test]
fn worker_panel_keeps_batches_while_hiding_and_switching_chats(cx: &mut TestAppContext) {
    let host = Fixture::start(cx);
    let (key, first) = host.window(cx, |w, cx| {
        let key = host.view.read(cx).active.clone().unwrap();
        host.view
            .update(cx, |desk, cx| desk.receive(&key, sample(), cx));
        w.render_frame(cx);
        let chat = host.view.read(cx).chat().unwrap();
        assert!(chat.show_review && chat.summary.automatic);
        let rows = &chat.history.worker_rows;
        assert_eq!(rows.len(), 6);
        let (first, finished, queue, graph) = (rows[0], rows[1], rows[2], rows[3]);
        w.click("worker-summary", cx);
        assert!(w.find(("worker-group", first)).visible());
        assert!(w.find(("worker-group", graph)).visible());
        let metrics = w.find(("worker", first)).label().unwrap().to_owned();
        assert!(metrics.contains("已知 23,160 Token · 缺报 1 次"));
        assert!(!metrics.contains("17,495"));
        let waiting = w.find(("worker", queue)).label().unwrap().to_owned();
        assert!(waiting.contains("排队中 · 未请求模型"));
        assert!(!waiting.contains("0s"));
        assert!(w.try_find("workers-ended").is_none());
        assert!(
            w.find(("worker", first)).bounds().top() < w.find(("worker", finished)).bounds().top()
        );
        assert!(
            w.find(("worker", finished)).bounds().top() < w.find(("worker", queue)).bounds().top()
        );
        w.click(("worker", first), cx);
        assert!(w.find(("worker-context", first)).visible());
        assert!(w.try_find(("worker-details", finished)).is_none());
        w.click("hide-review", cx);
        host.view.update(cx, |desk, cx| {
            desk.receive(&key, vec![worker("后来派发", ActivityState::Running)], cx);
        });
        w.render_frame(cx);
        assert!(!host.view.read(cx).chat().unwrap().show_review);
        assert!(w.try_find("worker-summary").is_none());
        w.click("review", cx);
        assert!(w.find(("worker-details", first)).visible());
        w.click("new", cx);
        (key, first)
    });
    host.ready(cx);
    host.window(cx, |w, cx| {
        assert_ne!(host.view.read(cx).active.as_deref(), Some(key.as_str()));
        host.view.update(cx, |desk, cx| {
            crate::workers::reveal(desk, &key, first, w, cx)
        });
        w.render_frame(cx);
        assert!(
            host.view
                .read(cx)
                .chat()
                .unwrap()
                .history
                .worker_rows
                .is_empty()
        );
        assert!(w.try_find(("worker", first)).is_none());
        w.click("back", cx);
        assert!(w.find(("worker-details", first)).visible());
        w.click(("worker", first), cx);
        assert!(w.try_find(("worker-details", first)).is_none());
    });
    host.close(cx);
}

#[gpui_kit::test]
fn worker_reveal_opens_a_distant_row_in_a_narrow_window(cx: &mut TestAppContext) {
    let host = Fixture::start(cx);
    host.window(cx, |w, cx| {
        w.resize(size(px(620.), px(580.)));
        let key = host.view.read(cx).active.clone().unwrap();
        let mut events = sample();
        events.extend((0..26).map(|n| worker(&format!("任务 {n}"), ActivityState::Running)));
        host.view
            .update(cx, |desk, cx| desk.receive(&key, events, cx));
        w.render_frame(cx);
        let last = *host
            .view
            .read(cx)
            .chat()
            .unwrap()
            .history
            .worker_rows
            .last()
            .unwrap();
        host.view.update(cx, |desk, cx| {
            crate::workers::reveal(desk, &key, last, w, cx)
        });
        w.render_frame(cx);
        w.render_frame(cx);
        assert!(w.find(("worker", last)).visible());
        assert!(w.find(("worker-details", last)).visible());
        let pane = w.find("review-pane").bounds();
        let status = w.find(("worker-status", last)).bounds();
        assert!(status.right() <= pane.right() && status.left() >= pane.left());
        w.click("hide-review", cx);
        assert!(!host.view.read(cx).chat().unwrap().show_review);
    });
    host.close(cx);
}

fn view(log: &Timeline, index: usize) -> &crate::timeline::WorkerView {
    let Line::Worker { view, .. } = &log.lines[log.worker_rows[index]] else {
        unreachable!()
    };
    view
}

#[test]
fn worker_reports_route_by_uuid_and_only_tick_active_legs() {
    let mut log = Timeline::default();
    for event in sample() {
        log.apply(event);
    }
    assert_eq!(view(&log, 0).current, "搜索文件 src/export");
    assert_eq!(view(&log, 0).context, Some((17495, 128000)));
    assert_eq!(view(&log, 0).steps.len(), 2);
    assert_eq!(view(&log, 1).duration(), Some(Duration::from_millis(21420)));
    assert_eq!(view(&log, 2).duration(), Some(Duration::ZERO));
    assert_eq!(view(&log, 5).duration(), Some(Duration::ZERO));
    assert_eq!(
        view(&log, 5).report.as_ref().unwrap().waiting_for,
        ["build", "tests"]
    );
    let snapshot = |phase, runs, elapsed_ms| WorkerReport {
        phase,
        runs,
        elapsed_ms,
        group_id: "review".into(),
        usage: Counts {
            tokens: 12345,
            reported: 3,
            missing: 1,
        },
        ..Default::default()
    };
    let update = |phase, runs, ms| {
        CoreEvent::AgentsChanged(vec![progress(
            "format",
            snapshot(phase, runs, ms),
            "等待模型响应",
        )])
    };
    let saved = |phase, runs, ms| {
        CoreEvent::HistoryAppended(job(
            "format",
            "代码审查 · 文件格式",
            snapshot(phase, runs, ms),
        ))
    };
    // 迟到的活动不能让已结束的任务擅自恢复，继续执行由历史事件开始。
    log.apply(update(WorkerPhase::Running, 1, 23000));
    assert_eq!(view(&log, 1).duration(), Some(Duration::from_millis(21420)));
    assert!(view(&log, 1).current.is_empty());
    log.apply(saved(WorkerPhase::Queued, 1, 21420));
    assert_eq!(view(&log, 1).duration(), Some(Duration::from_millis(21420)));
    assert!(view(&log, 1).latest.is_none());
    assert_eq!(view(&log, 1).steps.len(), 1);
    for phase in [
        WorkerPhase::Running,
        WorkerPhase::Retrying,
        WorkerPhase::Cancelling,
    ] {
        log.apply(update(phase, 2, 27500));
        assert_eq!(view(&log, 1).report.as_ref().unwrap().phase, phase);
        assert!(view(&log, 1).duration().unwrap() >= Duration::from_millis(27500));
    }
    log.apply(saved(WorkerPhase::TimedOut, 2, 27900));
    assert_eq!(view(&log, 1).duration(), Some(Duration::from_millis(27900)));
    assert_eq!(view(&log, 1).report.as_ref().unwrap().usage.tokens, 12345);
    assert!(view(&log, 1).current.is_empty());
    assert_eq!(log.worker_rows.len(), 6);
    assert_eq!(view(&log, 0).current, "搜索文件 src/export");
}

#[test]
fn worker_panel_replay_keeps_same_named_groups_separate_and_never_restarts() {
    let phases = [
        WorkerPhase::Skipped,
        WorkerPhase::Cancelled,
        WorkerPhase::Incomplete,
        WorkerPhase::Failed,
        WorkerPhase::TimedOut,
        WorkerPhase::Completed,
    ];
    let turns = phases
        .into_iter()
        .map(|phase| TurnHistory {
            duration_ms: None,
            status: TurnStatus::Completed,
            items: vec![job(
                "same",
                "检查",
                WorkerReport {
                    group_id: "same-group".into(),
                    phase,
                    runs: 1,
                    elapsed_ms: 835,
                    usage: Counts {
                        tokens: 0,
                        reported: 1,
                        missing: 0,
                    },
                    ..Default::default()
                },
            )],
        })
        .collect();
    let log = Timeline::replay(turns);
    assert_eq!(log.active_workers(), 0);
    assert_eq!(log.worker_groups.len(), phases.len());
    for (n, phase) in phases.into_iter().enumerate() {
        let v = view(&log, n);
        assert_eq!(v.report.as_ref().unwrap().phase, phase);
        assert_eq!(v.duration(), Some(Duration::from_millis(835)));
        assert!(v.current.is_empty());
    }
}

#[gpui_kit::test]
fn worker_panel_replays_ended_graph_and_legacy_rows_without_inventing_metrics(
    cx: &mut TestAppContext,
) {
    let host = Fixture::start(cx);
    let report = WorkerReport {
        group_id: "ship".into(),
        node: Some("check".into()),
        phase: WorkerPhase::Failed,
        failure: Some(goldbot_core::WorkerFailure::ModelRequest),
        runs: 1,
        elapsed_ms: 7800,
        usage: Counts {
            reported: 1,
            tokens: 1420,
            missing: 0,
        },
        ..Default::default()
    };
    let skip = WorkerReport {
        group_id: "ship".into(),
        node: Some("release".into()),
        dependencies: vec!["check".into()],
        waiting_for: vec!["check".into()],
        phase: WorkerPhase::Skipped,
        ..Default::default()
    };
    let history = Timeline::replay(vec![TurnHistory {
        duration_ms: Some(8000),
        status: TurnStatus::Completed,
        items: vec![
            job("check", "DAG · check", report),
            job("release", "DAG · release", skip),
            HistoryItem::Worker {
                id: "legacy".into(),
                state: ActivityState::Completed,
                title: "早期记录".into(),
                report: None,
            },
            job(
                "partial",
                "回执中断",
                WorkerReport {
                    group_id: "partial".into(),
                    phase: WorkerPhase::Running,
                    runs: 1,
                    ..Default::default()
                },
            ),
            HistoryItem::AssistantText {
                text: "构建检查未通过".into(),
            },
        ],
    }]);
    host.window(cx, |w, cx| {
        host.view.update(cx, |desk, cx| {
            let chat = desk.active_chat_mut().unwrap();
            chat.scroll.reset(history.rows.len() + 1);
            chat.history = history;
            desk.show_tab(crate::summary::Tab::Workers, w, cx);
        });
        w.render_frame(cx);
        assert!(w.try_find("workers-active").is_none());
        assert!(w.find("workers-ended").visible());
        assert!(w.find(("worker-group", 0usize)).visible());
        assert!(
            w.find(("detail", 0usize))
                .label()
                .unwrap()
                .contains("任务图 · 2 项")
        );
        assert!(
            w.find(("worker", 0usize))
                .label()
                .unwrap()
                .contains("任务图 · check")
        );
        assert!(
            w.find(("worker", 2usize))
                .label()
                .unwrap()
                .starts_with("子任务 · ")
        );
        assert!(w.try_find(("worker-group", 2usize)).is_none());
        assert!(
            w.find(("worker", 3usize))
                .label()
                .unwrap()
                .contains("耗时未知 · 用量未知")
        );
        assert!(
            w.find(("worker", 2usize))
                .label()
                .unwrap()
                .contains("耗时未知 · 用量未知")
        );
        w.click(("worker", 1usize), cx);
        assert!(w.find(("worker-details", 1usize)).visible());
        let log = &host.view.read(cx).chat().unwrap().history;
        assert_eq!(view(log, 0).duration(), Some(Duration::from_millis(7800)));
        assert_eq!(view(log, 1).report.as_ref().unwrap().waiting_for, ["check"]);
        assert!(view(log, 2).report.is_none() && view(log, 2).duration().is_none());
        assert!(view(log, 3).interrupted);
        assert!(
            crate::workers::reason(view(log, 0).report.as_ref().unwrap())
                .unwrap()
                .contains("模型请求失败")
        );
        assert!(log.started.is_none());
    });
    host.close(cx);
}

fn dispatch(number: u32, phase: WorkerPhase) -> WorkerReport {
    WorkerReport {
        dispatch: number,
        group_id: format!("batch-{number}"),
        runs: number,
        phase,
        ..Default::default()
    }
}

fn message(dispatch: u32, kind: WorkerMessageKind, text: &str) -> HistoryItem {
    HistoryItem::WorkerDetail {
        id: "member".into(),
        dispatch,
        detail: WorkerEvent::Message {
            kind,
            text: text.into(),
        },
    }
}

#[test]
fn worker_only_accepts_activity_for_the_current_dispatch() {
    use CoreEvent::{AgentsChanged, HistoryAppended};
    use WorkerMessageKind::{Compaction, Final, Progress};
    use WorkerPhase::*;
    let mut log = Timeline::default();
    log.apply(CoreEvent::TurnStarted { input: vec![] });
    let event = |number, phase| HistoryAppended(job("member", "检查", dispatch(number, phase)));
    log.apply(event(1, Running));
    log.apply(HistoryAppended(message(1, Progress, "不是最终答复")));
    log.apply(event(1, Retrying));
    log.apply(HistoryAppended(message(1, Compaction, "已压缩上下文")));
    log.apply(event(1, TimedOut));
    log.apply(event(2, Queued));
    log.apply(event(2, Running));
    for stale in [0, 1] {
        log.apply(event(stale, TimedOut));
        log.apply(HistoryAppended(message(stale, Final, "晚到的上轮答复")));
        log.apply(HistoryAppended(message(stale, Progress, "上轮步骤")));
        log.apply(HistoryAppended(HistoryItem::WorkerDetail {
            id: "member".into(),
            dispatch: stale,
            detail: WorkerEvent::Usage {
                used: 123,
                size: 1234,
            },
        }));
    }
    log.apply(AgentsChanged(vec![
        progress("member", dispatch(1, Running), "过期进度"),
        AgentView {
            report: None,
            ..progress("member", dispatch(2, Running), "缺失身份")
        },
    ]));
    assert_eq!(log.active_workers(), 1);
    let current = view(&log, 1);
    assert!(current.current.is_empty() && current.steps.is_empty());
    assert!(current.reply.is_none() && current.context.is_none());
    log.apply(HistoryAppended(message(
        2,
        WorkerMessageKind::Incomplete,
        "仅完成初查",
    )));
    log.apply(event(2, WorkerPhase::Incomplete));
    log.apply(HistoryAppended(job(
        "other",
        "检查",
        dispatch(1, Completed),
    )));
    assert_eq!(log.latest_worker(0), 1);
    assert_eq!(log.latest_worker(2), 2);
    assert_eq!(view(&log, 0).steps.len(), 2);
    assert_eq!(view(&log, 0).reply, None);
    assert_eq!(
        view(&log, 1).reply,
        Some((0, WorkerMessageKind::Incomplete))
    );
    log.apply(CoreEvent::TurnFinished {
        status: TurnStatus::Completed,
        duration_ms: None,
        final_reply: None,
    });
    log.apply(CoreEvent::TurnStarted { input: vec![] });
    log.apply(event(1, Running));
    log.apply(HistoryAppended(message(1, Final, "跨轮迟到")));
    assert_eq!(log.active_workers(), 0);
    assert_eq!(log.latest_worker(0), 1);
    assert_eq!(log.worker_rows.len(), 3);
}

#[gpui_kit::test]
fn worker_replay_always_links_and_copies_the_latest_reply(cx: &mut TestAppContext) {
    let host = Fixture::start(cx);
    let full = format!("**范围**\n\n{}\n\n末行内容。", "已核对边界。".repeat(50));
    let turn = |number, task: &str, reply: &str| TurnHistory {
        duration_ms: Some(5000),
        status: TurnStatus::Completed,
        items: vec![
            job("member", task, dispatch(number, WorkerPhase::Running)),
            message(number, WorkerMessageKind::Final, reply),
            message(number, WorkerMessageKind::Compaction, "仅是压缩提醒"),
            job("member", task, dispatch(number, WorkerPhase::Completed)),
            HistoryItem::AssistantText {
                text: "主代理的回复".into(),
            },
        ],
    };
    let history = Timeline::replay(vec![
        turn(1, "核对订单", "第一次结果"),
        turn(2, "复查运费", &full),
    ]);
    let [first, latest] = history.worker_rows[..] else {
        unreachable!()
    };
    assert_eq!(history.latest_worker(first), latest);
    host.window(cx, |w, cx| {
        host.view.update(cx, |desk, cx| {
            let chat = desk.active_chat_mut().unwrap();
            chat.scroll.reset(history.rows.len() + 1);
            chat.history = history;
            desk.show_tab(crate::summary::Tab::Workers, w, cx);
        });
        w.render_frame(cx);
        assert!(w.try_find(("worker", first)).is_none());
        let header = w.find(("worker", latest));
        let label = header.label().unwrap();
        assert!(label.contains("仅可回看") && label.contains("复查运费"));
        assert!(
            w.find(("detail", first))
                .label()
                .unwrap()
                .contains("子智能体 · 核对订单")
        );
        w.click(("detail", first), cx);
        w.click(("worker-link", first), cx);
        w.render_frame(cx);
        assert!(w.try_find(("worker-result", first)).is_none());
        assert!(w.try_find(("worker-copy", first)).is_none());
        assert!(w.find(("worker-result", latest)).visible());
        assert!(w.try_find(("worker-process", latest)).is_none());
        w.click(("worker-copy", latest), cx);
        assert_eq!(cx.read_from_clipboard().unwrap().text().unwrap(), full);
        w.click(("worker-steps", latest), cx);
        assert!(w.find(("worker-process", latest)).visible());
        w.click(("worker", latest), cx);
        w.click(("worker", latest), cx);
        assert!(w.find(("worker-process", latest)).visible());
    });
    host.close(cx);
}

#[gpui_kit::test]
fn worker_progress_is_live_then_folds_once_per_dispatch_even_without_reply(
    cx: &mut TestAppContext,
) {
    use CoreEvent::HistoryAppended;
    use WorkerMessageKind::{Final, Progress};
    use WorkerPhase::*;
    let host = Fixture::start(cx);
    host.window(cx, |w, cx| {
        let key = host.view.read(cx).active.clone().unwrap();
        let event = |n, phase| HistoryAppended(job("member", "检查", dispatch(n, phase)));
        let apply = |events: Vec<CoreEvent>, w: &mut Window, cx: &mut App| {
            host.view
                .update(cx, |desk, cx| desk.receive(&key, events, cx));
            w.render_frame(cx);
        };
        apply(
            vec![
                CoreEvent::TurnStarted { input: vec![] },
                event(1, Running),
                HistoryAppended(message(1, Progress, "旧步骤")),
                HistoryAppended(message(1, Final, "旧答复")),
                event(1, Completed),
            ],
            w,
            cx,
        );
        host.view
            .update(cx, |desk, cx| crate::workers::reveal(desk, &key, 0, w, cx));
        w.render_frame(cx);
        assert!(w.find(("worker-result", 0usize)).visible());
        w.click(("worker-steps", 0usize), cx);
        assert!(w.find(("worker-process", 0usize)).visible());
        apply(vec![event(2, Queued)], w, cx);
        assert!(w.try_find(("worker-result", 0usize)).is_none());
        assert!(w.try_find(("worker-copy", 1usize)).is_none());
        assert!(w.try_find(("worker-empty", 1usize)).is_none());
        assert!(w.find(("worker-details", 1usize)).visible());
        assert!(
            view(&host.view.read(cx).chat().unwrap().history, 1)
                .steps
                .is_empty()
        );
        apply(
            vec![
                event(2, Running),
                HistoryAppended(message(2, Progress, "正在核对")),
                CoreEvent::AgentsChanged(vec![progress(
                    "member",
                    dispatch(2, Running),
                    "读取目录",
                )]),
            ],
            w,
            cx,
        );
        assert!(w.find(("worker-process", 1usize)).visible());
        assert!(w.try_find(("worker-steps", 1usize)).is_none());
        w.click(("worker", 1usize), cx);
        assert_eq!(
            w.find(("worker-preview", 1usize)).label().unwrap(),
            "读取目录"
        );
        host.view
            .update(cx, |desk, cx| crate::workers::reveal(desk, &key, 0, w, cx));
        w.render_frame(cx);
        assert!(w.find(("worker-process", 1usize)).visible());
        apply(vec![event(2, Failed)], w, cx);
        assert!(w.try_find(("worker-process", 1usize)).is_none());
        assert!(w.try_find(("worker-empty", 1usize)).is_none());
        assert!(
            w.find(("worker-steps", 1usize))
                .label()
                .unwrap()
                .contains("1 条记录")
        );
        w.click(("worker-steps", 1usize), cx);
        apply(
            vec![event(2, Failed), CoreEvent::AgentsChanged(vec![])],
            w,
            cx,
        );
        assert!(w.find(("worker-process", 1usize)).visible());
        apply(
            vec![event(3, Queued), event(3, Running), event(3, Completed)],
            w,
            cx,
        );
        assert!(w.find(("worker-empty", 2usize)).visible());
        assert!(w.try_find(("worker-copy", 2usize)).is_none());
        assert!(
            w.find(("worker-steps", 2usize))
                .label()
                .unwrap()
                .contains("0 条记录")
        );
        assert!(w.try_find(("worker-process", 2usize)).is_none());
    });
    host.close(cx);
}
