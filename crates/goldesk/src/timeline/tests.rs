use super::*;
use goldbot_core::{
    LlmError, NoticeLevel, ToolName, ToolOrigin, ToolOutputPart, ToolUpdateRecord, WorkerEvent,
};

fn call() -> HistoryItem {
    HistoryItem::ToolCall(ToolCallRecord {
        id: "0".into(),
        name: None,
        title: "读取文件".into(),
        status: ToolStatus::InProgress,
        category: None,
        origin: ToolOrigin::Builtin,
        input: None,
        locations: vec![],
        outputs: vec![],
    })
}

fn update() -> HistoryItem {
    HistoryItem::ToolUpdate(ToolUpdateRecord {
        id: "0".into(),
        status: Some(ToolStatus::Completed),
        outputs: vec![ToolOutputPart::Text("完成".into())],
        exit_code: Some(0),
        timing: None,
        raw_output: None,
    })
}

fn worker(state: ActivityState) -> HistoryItem {
    HistoryItem::Worker {
        id: "same".into(),
        title: "检查 · 运行测试".into(),
        state,
        report: None,
    }
}

fn detail(detail: WorkerEvent) -> HistoryItem {
    HistoryItem::WorkerDetail {
        dispatch: 0,
        id: "same".into(),
        detail,
    }
}

fn assistant(text: &str) -> HistoryItem {
    HistoryItem::AssistantText { text: text.into() }
}

#[test]
fn compaction_replay_tracks_one_status_per_activity_and_forgets_it_on_clear() {
    let activity = |state| HistoryItem::Compaction {
        id: "image-pressure".into(),
        state,
        dropped: 5,
        details: Some(CompactionDetails {
            reason: goldbot_core::CompactionReason::Images,
            before: 12345,
            after: 9500,
            fallback: true,
            over_limit: true,
        }),
    };
    let mut log = Timeline::replay(vec![TurnHistory {
        status: TurnStatus::Completed,
        duration_ms: None,
        items: vec![
            activity(ActivityState::Running),
            activity(ActivityState::Completed),
        ],
    }]);
    assert_eq!(log.rows, [Row::Line(0)]);
    let label = log.compaction_status().unwrap();
    for part in [
        "历史图片",
        "已压缩 5 条",
        "估算 12345 → 9500",
        "本地摘录",
        "仍超限",
    ] {
        assert!(label.contains(part), "{label}");
    }
    assert!(!label.contains("正在"));
    for (id, state, outcome) in [
        ("legacy", ActivityState::Completed, "已压缩 4 条记录"),
        ("cancel", ActivityState::Cancelled, "已取消压缩"),
        ("failure", ActivityState::Failed, "未能压缩，已保留原上下文"),
    ] {
        log.apply(CoreEvent::HistoryAppended(HistoryItem::Compaction {
            id: id.into(),
            state,
            dropped: 4,
            details: None,
        }));
        assert_eq!(log.compaction_status(), Some(outcome));
    }
    log.apply(CoreEvent::HistoryAppended(HistoryItem::ContextCleared));
    assert!(log.compaction_status().is_none());
    assert_eq!(log.rows.len(), 5);
}

#[test]
fn replay_folds_each_process_without_hiding_user_input_or_merging_turns() {
    let mut log = Timeline::replay(vec![
        TurnHistory {
            duration_ms: Some(505_000),
            status: TurnStatus::Completed,
            items: vec![
                HistoryItem::UserText {
                    text: "检查".into(),
                },
                call(),
                update(),
                assistant("已定位"),
                HistoryItem::UserResource {
                    name: "说明".into(),
                    uri: "file:///说明".into(),
                },
                HistoryItem::UserText {
                    text: "再核实一下".into(),
                },
                assistant("继续复核"),
                worker(ActivityState::Completed),
                HistoryItem::Compaction {
                    id: "1".into(),
                    state: ActivityState::Completed,
                    dropped: 1,
                    details: None,
                },
                assistant("第一轮结论"),
            ],
        },
        TurnHistory {
            duration_ms: None,
            status: TurnStatus::Completed,
            items: vec![assistant("第二轮结论")],
        },
    ]);
    assert_eq!(
        log.rows,
        [
            Row::Line(0),
            Row::Process {
                start: 1,
                end: 3,
                open: false
            },
            Row::Line(3),
            Row::Line(4),
            Row::Process {
                start: 5,
                end: 8,
                open: false
            },
            Row::Line(8),
            Row::Line(9),
        ]
    );
    let source = log.source_rows[0].0;
    assert_eq!(
        log.turn_durations,
        HashMap::from([(5, Duration::from_secs(505))])
    );
    assert_eq!(log.row_for_line(source), Some(2));
    assert_eq!(log.row_for_line(1), None);
    assert_eq!(log.toggle_process(1), Some((true, 2)));
    assert_eq!(log.row_for_line(1), Some(2));
    assert_eq!(log.row_for_line(source), Some(4));
    assert_eq!(log.toggle_process(6), Some((true, 3)));
    assert_eq!(log.toggle_process(1), Some((false, 2)));
    assert_eq!(log.row_for_line(log.worker_rows[0]), Some(6));
    assert_eq!(log.row_for_line(8), Some(8));
}

#[test]
fn unfinished_turns_and_turns_without_an_answer_keep_their_progress() {
    for status in [
        TurnStatus::Cancelled,
        TurnStatus::Failed,
        TurnStatus::LimitReached,
        TurnStatus::WaitingForAnswer,
        TurnStatus::Completed,
    ] {
        let mut items = vec![assistant("继续排查"), call(), update()];
        if status != TurnStatus::Completed {
            items.push(assistant("部分输出"));
        }
        let log = Timeline::replay(vec![TurnHistory {
            status,
            duration_ms: None,
            items,
        }]);
        assert!(log.rows.iter().all(|row| matches!(row, Row::Line(_))));
    }
}

#[test]
fn replay_keeps_workers_in_their_turn_without_restarting_the_clock() {
    let mut log = Timeline::replay(vec![
        TurnHistory {
            duration_ms: None,
            status: TurnStatus::Completed,
            items: vec![
                worker(ActivityState::Running),
                detail(WorkerEvent::Message {
                    kind: goldbot_core::WorkerMessageKind::Progress,
                    text: "测试通过".into(),
                }),
                worker(ActivityState::Completed),
            ],
        },
        TurnHistory {
            duration_ms: None,
            status: TurnStatus::Failed,
            items: vec![worker(ActivityState::Running)],
        },
    ]);
    assert_eq!(log.active_workers(), 0);
    assert_eq!(log.worker_rows, [0, 1]);
    let Line::Worker {
        state: ActivityState::Completed,
        details,
        view,
        ..
    } = &log.lines[0]
    else {
        panic!("首轮的结果不应被下一轮覆盖")
    };
    assert_eq!(details, &["测试通过"]);
    assert_eq!(view.duration(), None);
    assert!(matches!(
        log.lines[1],
        Line::Worker {
            state: ActivityState::Failed,
            ..
        }
    ));
    log.apply(CoreEvent::TurnStarted { input: vec![] });
    log.apply(CoreEvent::HistoryAppended(worker(ActivityState::Running)));
    assert_eq!(log.active_workers(), 1);
    assert_eq!(log.worker_rows.len(), 3);
}

#[test]
fn resumed_worker_preserves_details_and_stops_on_parent_cancellation() {
    let mut log = Timeline::default();
    log.apply(CoreEvent::TurnStarted { input: vec![] });
    for item in [
        worker(ActivityState::Running),
        detail(WorkerEvent::Message {
            kind: goldbot_core::WorkerMessageKind::Progress,
            text: "完成初查".into(),
        }),
        worker(ActivityState::Completed),
        worker(ActivityState::Running),
    ] {
        log.apply(CoreEvent::HistoryAppended(item));
    }
    assert_eq!(log.active_workers(), 1);
    assert_eq!(log.worker_rows, [0]);
    let Line::Worker { view, .. } = &log.lines[0] else {
        unreachable!()
    };
    assert!(view.duration().is_some() && view.since.is_some() && view.latest.is_none());
    let update = CoreEvent::HistoryAppended(detail(WorkerEvent::ToolStarted {
        call_id: "read".into(),
        name: "read".into(),
        category: Some(goldbot_core::ToolCategory::Read),
        target: Some("test.rs".into()),
    }));
    assert_eq!(log.updated_row(&update), Some(0));
    log.apply(update);
    log.apply(CoreEvent::HistoryAppended(detail(WorkerEvent::Usage {
        used: 4,
        size: 30,
    })));
    log.apply(CoreEvent::TurnFinished {
        final_reply: None,
        duration_ms: None,
        status: TurnStatus::Cancelled,
    });
    log.apply(CoreEvent::HistoryAppended(detail(WorkerEvent::Message {
        kind: goldbot_core::WorkerMessageKind::Progress,
        text: "晚到".into(),
    })));
    assert_eq!(log.active_workers(), 0);
    let Line::Worker {
        state: ActivityState::Cancelled,
        details,
        view,
        ..
    } = &log.lines[0]
    else {
        panic!("取消后不应保留运行状态")
    };
    assert!(view.since.is_none() && view.duration().is_some());
    assert_eq!(details.len(), 3);
    assert_eq!(details[view.latest.unwrap()], "读取文件 test.rs");
}

#[test]
fn worker_control_tools_are_hidden_unless_mcp_and_note_untracked_failures() {
    let make_call = |id: &str, name: &str, origin| {
        HistoryItem::ToolCall(ToolCallRecord {
            id: id.into(),
            name: Some(name.into()),
            title: name.into(),
            status: ToolStatus::InProgress,
            category: None,
            origin,
            input: None,
            locations: vec![],
            outputs: vec![],
        })
    };
    let make_update = |id: &str, status| {
        HistoryItem::ToolUpdate(ToolUpdateRecord {
            id: id.into(),
            status: Some(status),
            outputs: vec![],
            exit_code: Some(if status == ToolStatus::Completed {
                0
            } else {
                -1
            }),
            timing: None,
            raw_output: None,
        })
    };

    let mut log = Timeline::default();
    log.apply(CoreEvent::TurnStarted { input: vec![] });
    // 内置调度控制工具不生成普通工具卡片，失败且无新增节点时输出单行提示。
    log.apply(CoreEvent::HistoryAppended(make_call(
        "dag-bad",
        ToolName::SUB_AGENT,
        ToolOrigin::Builtin,
    )));
    assert!(log.lines.is_empty());
    log.apply(CoreEvent::HistoryAppended(make_update(
        "dag-bad",
        ToolStatus::Failed,
    )));
    assert!(matches!(&log.lines[..], [Line::Note(text)] if text == "子任务操作失败"));

    // 同名 MCP 工具属于外部工具，不得被内置调度规则隐藏。
    log.apply(CoreEvent::HistoryAppended(make_call(
        "mcp-call",
        ToolName::SPAWN_AGENT,
        ToolOrigin::Mcp,
    )));
    assert!(matches!(log.lines.last(), Some(Line::Tools(steps)) if steps.len() == 1));
}

#[test]
fn switching_focus_cannot_route_another_threads_text_or_cancel_to_this_view() {
    let mut a = Timeline::replay(vec![]);
    let mut b = Timeline::replay(vec![]);
    for (target, message) in [(&mut a, "项目 A"), (&mut b, "项目 B")] {
        target.apply(CoreEvent::TurnStarted {
            input: vec![HistoryItem::UserText {
                text: message.into(),
            }],
        });
    }
    b.apply(CoreEvent::TurnFinished {
        final_reply: None,
        duration_ms: None,
        status: TurnStatus::Cancelled,
    });
    a.apply(CoreEvent::HistoryAppended(HistoryItem::AssistantText {
        text: "成功".into(),
    }));
    a.apply(CoreEvent::TurnFinished {
        final_reply: None,
        duration_ms: None,
        status: TurnStatus::Completed,
    });
    assert!(matches!(&a.lines[..],[Line::User(_),Line::Assistant(s)] if s=="成功"));
    assert!(matches!(&b.lines[..],[Line::User(_),Line::Note(s)] if s.contains("取消")));
}

#[test]
fn transient_preview_and_summary_never_become_history() {
    let mut log = Timeline::replay(vec![]);
    log.apply(CoreEvent::ThoughtSummary("公开进度".into()));
    log.apply(CoreEvent::ShellOutput {
        id: "missing".into(),
        text: "临时".into(),
    });
    log.apply(CoreEvent::TurnFinished {
        final_reply: None,
        duration_ms: None,
        status: TurnStatus::Completed,
    });
    assert!(log.lines.is_empty() && log.summary.is_empty());
}

#[test]
fn replay_splits_groups_at_text_and_new_turns_and_routes_late_receipts() {
    let HistoryItem::ToolCall(mut another) = call() else {
        unreachable!()
    };
    another.id = "other".into();
    let log = Timeline::replay(vec![
        TurnHistory {
            duration_ms: None,
            status: TurnStatus::Completed,
            items: vec![
                call(),
                HistoryItem::AssistantText {
                    text: "接着看配置".into(),
                },
                HistoryItem::ToolCall(another),
                update(),
            ],
        },
        TurnHistory {
            duration_ms: None,
            status: TurnStatus::Completed,
            items: vec![call(), update()],
        },
    ]);
    let [
        Line::Tools(first),
        Line::Assistant(_),
        Line::Tools(second),
        Line::Tools(last),
    ] = log.lines.as_slice()
    else {
        panic!("正文和轮次之间的工具需要分别展示");
    };
    assert_eq!(first[0].call.status, ToolStatus::Completed);
    assert!(!first[0].interrupted);
    assert!(second[0].interrupted && !second[0].running());
    assert_eq!(last[0].call.status, ToolStatus::Completed);
    assert!(log.expanded.is_empty() && log.started.is_none());
}

#[test]
fn cancelling_a_running_tool_stops_progress_and_drops_the_live_preview() {
    let mut log = Timeline::default();
    log.apply(CoreEvent::TurnStarted { input: vec![] });
    log.apply(CoreEvent::HistoryAppended(call()));
    log.apply(CoreEvent::ShellOutput {
        id: "0".into(),
        text: "部分输出".into(),
    });
    assert!(log.started.is_some());
    log.apply(CoreEvent::TurnFinished {
        final_reply: None,
        duration_ms: None,
        status: TurnStatus::Cancelled,
    });
    log.apply(CoreEvent::ShellOutput {
        id: "0".into(),
        text: "延迟预览".into(),
    });
    let Line::Tools(steps) = &log.lines[0] else {
        panic!("取消后仍应展示工具组");
    };
    assert!(steps[0].interrupted && !steps[0].running());
    assert!(steps[0].preview.is_empty() && !steps[0].expanded);
    assert!(log.started.is_none());
}

#[test]
fn replay_merges_stream_and_keeps_reused_ids_in_their_turn() {
    let mut log = Timeline::replay(vec![TurnHistory {
        duration_ms: None,
        status: TurnStatus::Completed,
        items: vec![call(), update()],
    }]);
    log.apply(CoreEvent::TurnStarted {
        input: vec![HistoryItem::UserText {
            text: "继续".into(),
        }],
    });
    for t in ["我", "来了"] {
        log.apply(CoreEvent::HistoryAppended(HistoryItem::AssistantText {
            text: t.into(),
        }));
    }
    log.apply(CoreEvent::HistoryAppended(call()));
    log.apply(CoreEvent::ShellOutput {
        id: "0".into(),
        text: "临时".into(),
    });
    assert!(
        matches!(&log.lines[0],Line::Tools(steps) if steps[0].call.status == ToolStatus::Completed)
    );
    assert!(matches!(&log.lines[2],Line::Assistant(s) if s=="我来了"));
    assert!(matches!(&log.lines[3],Line::Tools(steps) if steps[0].preview == "临时"));
    log.apply(CoreEvent::HistoryAppended(update()));
    assert!(
        matches!(&log.lines[3],Line::Tools(steps) if steps[0].preview.is_empty() && steps[0].call.outputs.len()==1)
    );
}

#[test]
fn mcp_discovery_notice_is_filtered_by_structured_kind_not_message_prefix() {
    let mut log = Timeline::default();
    log.apply(CoreEvent::Notice {
        level: NoticeLevel::Warning,
        kind: NoticeKind::McpDiscoveryFailed,
        message: "任意中文或英文 MCP 连接失败告警".into(),
    });
    assert_eq!(log.notice, None);

    log.apply(CoreEvent::Notice {
        level: NoticeLevel::Warning,
        kind: NoticeKind::General,
        message: "Failed to load MCP tools from `demo`".into(),
    });
    assert_eq!(
        log.notice.as_deref(),
        Some("Failed to load MCP tools from `demo`")
    );
    assert_eq!(log.notice_kind, NoticeKind::General);
}

#[test]
fn structured_llm_errors_distinguish_severity_and_surface_metadata() {
    use goldbot_core::TransportKind;

    let action_required = [
        LlmError::MissingCredential {
            provider: "GLM".into(),
            env_var: "BIGMODEL_API_KEY".into(),
        },
        LlmError::InvalidCredential {
            provider: "Kimi".into(),
            detail: "invalid api key".into(),
        },
        LlmError::QuotaExhausted {
            detail: "insufficient_quota".into(),
        },
        LlmError::ContextWindowExceeded {
            detail: "max context exceeded".into(),
        },
        LlmError::UnknownModel {
            provider: "GLM".into(),
            model: "glm-99".into(),
            detail: "not found".into(),
        },
        LlmError::Http {
            status: 400,
            detail: "bad request".into(),
            request_id: Some("req-400".into()),
        },
    ];
    for err in action_required {
        let mut log = Timeline::default();
        log.apply(CoreEvent::Failed {
            message: "fallback".into(),
            llm_error: Some(err),
        });
        let Some(Line::Error(display)) = log.lines.pop() else {
            panic!("expected Line::Error");
        };
        assert_eq!(display.level, FailureLevel::ActionRequired);
    }

    let transient = [
        LlmError::RateLimited {
            retry_after: Some(Duration::from_secs(15)),
            request_id: Some("req-rate-1".into()),
            detail: "slow down".into(),
        },
        LlmError::Transport {
            kind: TransportKind::Timeout,
            message: "timed out".into(),
        },
        LlmError::Http {
            status: 503,
            detail: "upstream busy".into(),
            request_id: Some("req-503".into()),
        },
        LlmError::StreamRead {
            message: "reset".into(),
        },
        LlmError::Incomplete("流中断"),
    ];
    for err in transient {
        let mut log = Timeline::default();
        log.apply(CoreEvent::Failed {
            message: "fallback".into(),
            llm_error: Some(err),
        });
        let Some(Line::Error(display)) = log.lines.pop() else {
            panic!("expected Line::Error");
        };
        assert_eq!(display.level, FailureLevel::Transient);
    }

    // 验证 retry_after 与 request_id 展示以及纯字符串回退。
    let rate_limited = FailureDisplay::from_event(
        "fallback".into(),
        Some(LlmError::RateLimited {
            retry_after: Some(Duration::from_secs(20)),
            request_id: Some("req-abc".into()),
            detail: "too many requests".into(),
        }),
    );
    assert_eq!(rate_limited.level, FailureLevel::Transient);
    assert_eq!(rate_limited.retry_after_secs, Some(20));
    assert_eq!(rate_limited.request_id.as_deref(), Some("req-abc"));
    let meta = rate_limited.metadata_line().unwrap();
    assert!(meta.contains("20 秒") && meta.contains("req-abc"), "{meta}");

    let http_502 = FailureDisplay::from_event(
        "fallback".into(),
        Some(LlmError::Http {
            status: 502,
            detail: "bad gateway".into(),
            request_id: Some("req-gw".into()),
        }),
    );
    assert_eq!(http_502.retry_after_secs, None);
    assert_eq!(
        http_502.metadata_line().as_deref(),
        Some("request_id: req-gw")
    );

    let plain = FailureDisplay::from_event("纯文本失败".into(), None);
    assert_eq!(plain.level, FailureLevel::ActionRequired);
    assert_eq!(plain.message, "纯文本失败");
    assert_eq!(plain.metadata_line(), None);
}

#[test]
fn todo_updates_in_place_without_polluting_lines_and_replays_consistently() {
    let todo = |label: &str, status| TodoItem {
        label: label.into(),
        status,
    };
    let mut log = Timeline::default();
    log.apply(CoreEvent::TurnStarted {
        input: vec![HistoryItem::UserText {
            text: "重构待办".into(),
        }],
    });
    log.apply(CoreEvent::TodosChanged(vec![
        todo("梳理事件", TodoStatus::Running),
        todo("实现固定面板", TodoStatus::Pending),
    ]));
    assert_eq!(log.lines.len(), 1);
    assert_eq!(log.todos.len(), 2);
    assert!(log.todo_expanded);

    // 用户手动折叠后，后续原地更新不应强行重新展开。
    log.toggle_todo();
    assert!(!log.todo_expanded);
    log.apply(CoreEvent::TodosChanged(vec![
        todo("梳理事件", TodoStatus::Done),
        todo("实现固定面板", TodoStatus::Running),
    ]));
    assert_eq!(log.lines.len(), 1);
    assert!(!log.todo_expanded);
    assert_eq!(log.todos[0].status, TodoStatus::Done);
    assert_eq!(log.todos[1].status, TodoStatus::Running);

    // 等待回答跨轮续聊时，待办清单保留。
    log.apply(CoreEvent::TurnFinished {
        final_reply: None,
        status: TurnStatus::WaitingForAnswer,
        duration_ms: None,
    });
    log.apply(CoreEvent::TurnStarted {
        input: vec![HistoryItem::UserText {
            text: "继续".into(),
        }],
    });
    assert_eq!(log.todos.len(), 2);

    // 正常完成且全部完成时，未手动折叠的面板自动收起为单行摘要。
    let mut done_log = Timeline::default();
    done_log.apply(CoreEvent::TurnStarted { input: vec![] });
    done_log.apply(CoreEvent::TodosChanged(vec![
        todo("一步", TodoStatus::Done),
        todo("二步", TodoStatus::Done),
    ]));
    assert!(done_log.todo_expanded);
    done_log.apply(CoreEvent::TurnFinished {
        final_reply: None,
        status: TurnStatus::Completed,
        duration_ms: Some(1200),
    });
    assert_eq!(done_log.todos.len(), 2);
    assert!(!done_log.todo_expanded);

    // 开启下一轮新任务时清空上一轮待办。
    done_log.apply(CoreEvent::TurnStarted { input: vec![] });
    assert!(done_log.todos.is_empty());

    // 中断轮次回放时将运行中的条目归回待办，并保持展开以便查看剩余项。
    let replayed = Timeline::replay(vec![TurnHistory {
        status: TurnStatus::Cancelled,
        duration_ms: None,
        items: vec![
            HistoryItem::UserText {
                text: "检查".into(),
            },
            HistoryItem::Todo {
                items: vec![
                    todo("步骤一", TodoStatus::Done),
                    todo("步骤二", TodoStatus::Running),
                ],
            },
        ],
    }]);
    assert_eq!(replayed.lines.len(), 2); // 用户输入 + 中断提示，无 todo 消息行
    assert!(replayed.todo_expanded);
    assert_eq!(replayed.todos[0].status, TodoStatus::Done);
    assert_eq!(replayed.todos[1].status, TodoStatus::Pending);
}

#[test]
fn duplicate_requests_and_spurious_finish_are_idempotent_in_timeline() {
    use goldbot_core::{ApprovalKind, Question};

    let approval = ApprovalRequest {
        id: ApprovalId(uuid::Uuid::new_v4()),
        kind: ApprovalKind::ShellCommand {
            command: "cargo test".into(),
            cwd: None,
            once_only: false,
        },
        worker_id: None,
        tool_call: ToolCallRecord {
            id: "call-1".into(),
            name: Some("shell".into()),
            title: "执行命令".into(),
            status: ToolStatus::InProgress,
            category: None,
            origin: ToolOrigin::Builtin,
            input: None,
            locations: vec![],
            outputs: vec![],
        },
    };
    let first_q = QuestionRequest {
        id: QuestionId(uuid::Uuid::new_v4()),
        question: Question {
            text: "问题 1".into(),
            options: vec!["甲".into()],
            allow_custom: false,
            recommended: false,
        },
    };
    let second_q = QuestionRequest {
        id: QuestionId(uuid::Uuid::new_v4()),
        question: Question {
            text: "问题 2".into(),
            options: vec!["乙".into()],
            allow_custom: false,
            recommended: false,
        },
    };
    let consent = McpConsentRequest {
        id: McpConsentId(uuid::Uuid::new_v4()),
        workspace: std::path::PathBuf::from("."),
        servers: vec!["demo".into()],
        config_paths: vec![],
    };

    let mut log = Timeline::default();
    // 轮次外忽略审批与提问，但保留会话级 MCP 授权请求且按 ID 去重。
    log.apply(CoreEvent::ApprovalRequested(approval.clone()));
    log.apply(CoreEvent::QuestionRequested(first_q.clone()));
    log.apply(CoreEvent::McpConsentRequested(consent.clone()));
    assert!(log.approvals.is_empty());
    assert!(log.question.is_none());
    assert_eq!(log.consent.as_ref().map(|c| c.id), Some(consent.id));
    log.consent = None;
    log.apply(CoreEvent::McpConsentRequested(consent));
    assert!(log.consent.is_none());

    log.apply(CoreEvent::TurnStarted { input: vec![] });
    log.apply(CoreEvent::ApprovalRequested(approval.clone()));
    log.apply(CoreEvent::ApprovalRequested(approval.clone()));
    assert_eq!(log.approvals.len(), 1);
    log.apply(CoreEvent::ApprovalCancelled { id: approval.id });
    log.apply(CoreEvent::ApprovalRequested(approval));
    assert!(log.approvals.is_empty());

    log.apply(CoreEvent::QuestionRequested(first_q.clone()));
    log.apply(CoreEvent::QuestionCancelled { id: first_q.id });
    log.apply(CoreEvent::QuestionRequested(second_q.clone()));
    log.apply(CoreEvent::QuestionRequested(first_q));
    assert_eq!(log.question.as_ref().map(|q| q.id), Some(second_q.id));

    log.apply(CoreEvent::TurnFinished {
        final_reply: None,
        status: TurnStatus::Failed,
        duration_ms: None,
    });
    log.apply(CoreEvent::TurnFinished {
        final_reply: None,
        status: TurnStatus::Failed,
        duration_ms: None,
    });
    assert_eq!(log.lines.len(), 1);
}

#[test]
fn context_cleared_uses_structured_item_without_duplicate_note() {
    let structured = Timeline::replay(vec![TurnHistory {
        status: TurnStatus::ContextCleared,
        duration_ms: None,
        items: vec![HistoryItem::ContextCleared],
    }]);
    assert_eq!(structured.lines.len(), 1);
    assert!(matches!(&structured.lines[0], Line::Note(text) if text == "上下文已清空"));

    let bare = Timeline::replay(vec![TurnHistory {
        status: TurnStatus::ContextCleared,
        duration_ms: None,
        items: vec![],
    }]);
    assert_eq!(bare.lines.len(), 1);
    assert!(matches!(&bare.lines[0], Line::Note(text) if text == "上下文已清空"));

    let mut live = Timeline::default();
    live.apply(CoreEvent::HistoryAppended(HistoryItem::ContextCleared));
    live.apply(CoreEvent::TurnFinished {
        final_reply: None,
        status: TurnStatus::ContextCleared,
        duration_ms: None,
    });
    assert_eq!(live.lines.len(), 1);
    assert!(matches!(&live.lines[0], Line::Note(text) if text == "上下文已清空"));

    live.apply(CoreEvent::TurnFinished {
        final_reply: None,
        status: TurnStatus::ContextCleared,
        duration_ms: None,
    });
    assert_eq!(live.lines.len(), 2);
    assert!(matches!(&live.lines[1], Line::Note(text) if text == "上下文已清空"));
}
