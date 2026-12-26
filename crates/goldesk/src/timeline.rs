//! 用同一套规则把历史回放和实时事件转为对话行。此模块不持久化会话。
use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, OnceLock},
    time::{Duration, Instant},
};

use gpui_kit::{Entity, Image, ImageFormat, Pixels, component::diff::DiffState};

use goldbot_core::{
    ActivityState, ApprovalRequest, CoreEvent, HistoryItem, ImageInput, McpConsentRequest,
    NoticeKind, QuestionRequest, ToolCallRecord, ToolStatus, TurnHistory, TurnStatus, WorkerEvent,
    types::TodoItem,
};

// 核心保存压缩图片。只有进入可见范围的附件才需要解码，重复渲染复用同一个句柄。
pub struct Picture {
    source: ImageInput,
    decoded: OnceLock<Option<Arc<Image>>>,
}

impl Picture {
    pub fn preview(&self) -> Option<Arc<Image>> {
        self.decoded
            .get_or_init(|| {
                let format = match self.source.mime_type() {
                    "image/png" => ImageFormat::Png,
                    "image/jpeg" => ImageFormat::Jpeg,
                    "image/webp" => ImageFormat::Webp,
                    _ => return None,
                };
                Some(Arc::new(Image::from_bytes(
                    format,
                    self.source.decode_bytes().ok()?,
                )))
            })
            .clone()
    }
}

pub enum Line {
    Picture(Picture),
    Resource(String),
    User(String),
    Assistant(String),
    Tools(Vec<ToolStep>),
    Plan(Vec<TodoItem>),
    Worker {
        title: String,
        state: ActivityState,
        details: Vec<String>,
        view: WorkerView,
    },
    Note(String),
    Error(String),
}

/// 历史事件没有时间戳，仅在本窗口实际观察到运行时计时。恢复同一子任务时跳过空闲时间。
#[derive(Default)]
pub struct WorkerView {
    since: Option<Instant>,
    elapsed: Option<Duration>,
    pub latest: Option<usize>,
    pub expanded: bool,
}

impl WorkerView {
    fn transition(&mut self, state: ActivityState, live: bool) {
        if matches!(state, ActivityState::Running) {
            if live && self.since.is_none() {
                self.since = Some(Instant::now());
                self.latest = None;
            }
        } else if let Some(start) = self.since.take() {
            *self.elapsed.get_or_insert(Duration::ZERO) += start.elapsed();
        }
    }

    pub fn duration(&self) -> Option<Duration> {
        match self.since {
            Some(start) => Some(self.elapsed.unwrap_or_default() + start.elapsed()),
            None => self.elapsed,
        }
    }
}

/// 首次展开编辑记录时才解析差异。普通文本和多个文件保留原来的顺序。
pub enum ToolDetail {
    Text(String),
    Edit {
        path: String,
        patch: String,
        view: Option<Entity<DiffState>>,
        height: Pixels,
    },
}

/// 展开状态只属于当前窗口。回执和实时预览都按调用 ID 更新同一步。
pub struct ToolStep {
    pub call: ToolCallRecord,
    pub preview: String,
    pub exit_code: Option<i32>,
    pub duration_ms: Option<u64>,
    pub expanded: bool,
    pub stat: OnceLock<Option<(usize, usize)>>,
    pub details: OnceLock<Vec<ToolDetail>>,
    pub interrupted: bool,
}

impl ToolStep {
    pub fn running(&self) -> bool {
        !self.interrupted
            && matches!(
                self.call.status,
                ToolStatus::Pending | ToolStatus::InProgress
            )
    }
}

#[derive(Default)]
pub struct Timeline {
    pub lines: Vec<Line>,
    calls: HashMap<String, (usize, usize)>,
    workers: HashMap<String, usize>,
    // 面板按创建顺序索引全部轮次，活动事件只查当前轮的 ID。
    pub worker_rows: Vec<usize>,
    // 索引来源行与附件名，不复制图片或内嵌正文，也不从用户消息推断附件。
    pub source_rows: Vec<(usize, String)>,
    pub extra_sources: usize,
    pub expanded: HashSet<usize>,
    pub summary: String,
    pub approvals: Vec<ApprovalRequest>,
    pub question: Option<QuestionRequest>,
    pub consent: Option<McpConsentRequest>,
    pub notice: Option<String>,
    pub submitting: bool,
    pub started: Option<Instant>,
}

impl Timeline {
    pub fn replay(turns: Vec<TurnHistory>) -> Self {
        let mut history = Self::default();
        for turn in turns {
            history.start_turn();
            for item in turn.items {
                history.append(item);
            }
            history.finish(turn.status);
        }
        history
    }

    pub fn waiting(&self) -> Option<&'static str> {
        if !self.approvals.is_empty() {
            Some("等待你的批准")
        } else if self.question.is_some() {
            Some("等待你的回答")
        } else if self.consent.is_some() {
            Some("等待确认 MCP 服务")
        } else {
            None
        }
    }

    pub fn needs_attention(&self) -> bool {
        self.waiting().is_some()
    }

    pub fn active_workers(&self) -> usize {
        self.workers
            .values()
            .filter(|&&i| {
                matches!(
                    self.lines[i],
                    Line::Worker {
                        state: ActivityState::Running,
                        ..
                    }
                )
            })
            .count()
    }

    pub fn awaiting_approval(&self, step: &ToolStep) -> bool {
        step.running()
            && self
                .approvals
                .iter()
                .any(|req| req.tool_call.id == step.call.id)
    }

    fn start_turn(&mut self) {
        self.calls.clear();
        self.stop_workers(TurnStatus::Cancelled);
        self.summary.clear();
        self.notice = None;
    }

    // 旧历史或被中断的轮次可能没有最后一条子任务回执，不能留下永远运行的行。
    fn stop_workers(&mut self, status: TurnStatus) {
        for (_, i) in self.workers.drain() {
            if let Line::Worker { state, view, .. } = &mut self.lines[i]
                && matches!(*state, ActivityState::Running)
            {
                *state = match status {
                    TurnStatus::Failed | TurnStatus::LimitReached => ActivityState::Failed,
                    _ => ActivityState::Cancelled,
                };
                view.transition(*state, false);
            }
        }
    }

    fn finish(&mut self, status: TurnStatus) {
        for &(row, step) in self.calls.values() {
            if let Line::Tools(steps) = &mut self.lines[row] {
                let item = &mut steps[step];
                item.interrupted |= item.running();
                item.preview.clear();
            }
        }
        self.calls.clear();
        self.stop_workers(status);
        self.started = None;
        self.approvals.clear();
        self.question = None;
        self.summary.clear();
        if let Some(message) = status.interruption() {
            self.lines.push(Line::Note(message.into()));
        } else if status == TurnStatus::ContextCleared
            && !matches!(self.lines.last(),Some(Line::Assistant(t)) if t.contains("上下文已清空"))
        {
            self.lines.push(Line::Note("上下文已清空".into()));
        }
    }

    fn tool_mut(&mut self, id: &str) -> Option<&mut ToolStep> {
        let &(row, step) = self.calls.get(id)?;
        let Line::Tools(steps) = self.lines.get_mut(row)? else {
            return None;
        };
        steps.get_mut(step)
    }

    // 回执可能晚于后续正文。展开的工具行需要单独重算高度。
    pub fn updated_row(&self, event: &CoreEvent) -> Option<usize> {
        let id = match event {
            CoreEvent::HistoryAppended(
                HistoryItem::Worker { id, .. } | HistoryItem::WorkerDetail { id, .. },
            ) => return self.workers.get(id).copied(),
            CoreEvent::HistoryAppended(HistoryItem::ToolUpdate(update)) => &update.id,
            CoreEvent::ShellOutput { id, .. } => id,
            _ => return None,
        };
        self.calls.get(id).map(|&(row, _)| row)
    }

    fn add_resource(&mut self, name: &str) {
        self.source_rows.push((self.lines.len(), name.to_owned()));
        self.lines.push(Line::Resource(format!("附件 · {name}")));
    }

    fn append(&mut self, item: HistoryItem) {
        match item {
            HistoryItem::UserText { text } => self.lines.push(Line::User(text)),
            HistoryItem::UserImage { image } => {
                self.source_rows.push((self.lines.len(), "图片附件".into()));
                self.lines.push(Line::Picture(Picture {
                    source: image,
                    decoded: OnceLock::new(),
                }));
            }
            HistoryItem::UserResource { name, .. } => self.add_resource(&name),
            HistoryItem::UserEmbeddedResource { resource } => self.add_resource(resource.uri()),
            HistoryItem::AssistantText { text } => {
                if let Some(Line::Assistant(last)) = self.lines.last_mut() {
                    last.push_str(&text)
                } else {
                    self.lines.push(Line::Assistant(text))
                }
            }
            HistoryItem::ToolCall(call) => {
                // 仅合并当前轮的相邻工具。正文、计划、子任务和新轮次都会开启新组。
                if self.calls.is_empty() || !matches!(self.lines.last(), Some(Line::Tools(_))) {
                    self.lines.push(Line::Tools(Vec::new()));
                }
                let row = self.lines.len() - 1;
                if let Line::Tools(steps) = &mut self.lines[row] {
                    self.calls.insert(call.id.clone(), (row, steps.len()));
                    steps.push(ToolStep {
                        call,
                        preview: String::new(),
                        exit_code: None,
                        duration_ms: None,
                        expanded: false,
                        stat: OnceLock::new(),
                        details: OnceLock::new(),
                        interrupted: false,
                    });
                }
            }
            HistoryItem::ToolUpdate(update) => {
                if let Some(step) = self.tool_mut(&update.id) {
                    if let Some(status) = update.status {
                        step.call.status = status;
                    }
                    if !update.outputs.is_empty() {
                        step.call.outputs = update.outputs;
                        step.stat.take();
                        step.details.take();
                    }
                    if let Some(timing) = update.timing {
                        step.duration_ms = Some(timing.duration_ms);
                        step.interrupted = timing.interrupted;
                    }
                    if !step.running() {
                        step.preview.clear();
                    }
                    step.exit_code = update.exit_code.or(step.exit_code);
                }
            }
            HistoryItem::Plan { items } => self.lines.push(Line::Plan(items)),
            HistoryItem::Worker { id, title, state } => {
                let live = self.started.is_some();
                if let Some(&i) = self.workers.get(&id)
                    && let Line::Worker {
                        state: old, view, ..
                    } = &mut self.lines[i]
                {
                    view.transition(state, live);
                    *old = state;
                } else {
                    let mut view = WorkerView::default();
                    view.transition(state, live);
                    self.workers.insert(id, self.lines.len());
                    self.worker_rows.push(self.lines.len());
                    self.lines.push(Line::Worker {
                        title,
                        state,
                        details: vec![],
                        view,
                    });
                }
            }
            HistoryItem::WorkerDetail { id, detail } => {
                if let Some(&i) = self.workers.get(&id)
                    && let Line::Worker { details, view, .. } = &mut self.lines[i]
                {
                    if !matches!(detail, WorkerEvent::Usage { .. }) {
                        view.latest = Some(details.len());
                    }
                    details.push(match detail {
                        WorkerEvent::ToolStarted { name, target, .. } => {
                            let verb = match name.as_str() {
                                "read" => "读取文件",
                                "write" => "写入文件",
                                "update" => "修改文件",
                                "shell" => "执行命令",
                                "glob" => "查找文件",
                                "search" => "搜索内容",
                                "web_search" => "联网搜索",
                                "skill" => "加载技能",
                                name => name,
                            };
                            match target {
                                Some(target) => format!("{verb} {target}"),
                                None => verb.to_owned(),
                            }
                        }
                        WorkerEvent::ToolFinished {
                            exit_code, summary, ..
                        } => format!("[{exit_code}] {summary}"),
                        WorkerEvent::Message { text } => text,
                        WorkerEvent::Usage { used, size } => format!("上下文 {used} / {size}"),
                    });
                }
            }
            HistoryItem::Compaction { state, dropped, .. } => {
                let label = match state {
                    ActivityState::Running => "正在压缩上下文".to_owned(),
                    ActivityState::Completed => format!("已压缩 {dropped} 条记录"),
                    ActivityState::Cancelled => "已取消压缩".into(),
                    ActivityState::Failed => "压缩失败".into(),
                };
                self.lines.push(Line::Note(label));
            }
        }
    }

    pub fn apply(&mut self, event: CoreEvent) {
        match event {
            CoreEvent::TurnStarted { input } => {
                self.start_turn();
                self.started = Some(Instant::now());
                for item in input {
                    self.append(item);
                }
            }
            CoreEvent::HistoryAppended(item) => {
                if matches!(
                    item,
                    HistoryItem::UserText { .. }
                        | HistoryItem::UserImage { .. }
                        | HistoryItem::UserEmbeddedResource { .. }
                        | HistoryItem::UserResource { .. }
                ) {
                    self.summary.clear();
                }
                self.append(item);
            }
            CoreEvent::TurnFinished { status } => self.finish(status),
            CoreEvent::ThoughtSummary(text) | CoreEvent::WorkerProgress(text) => {
                self.summary = text
            }
            CoreEvent::ShellOutput { id, text } => {
                if let Some(step) = self.tool_mut(&id)
                    && step.running()
                {
                    step.preview = text;
                }
            }
            CoreEvent::Failed(text) => self.lines.push(Line::Error(text)),
            // 连接失败已经由快照的 mcp_status 逐项呈现。不要把服务启动命令和参数回显到输入区。
            CoreEvent::Notice {
                kind: NoticeKind::McpDiscoveryFailed,
                ..
            } => {}
            CoreEvent::Notice { message, .. } => self.notice = Some(message),
            CoreEvent::ApprovalRequested(req) => self.approvals.push(req),
            CoreEvent::ApprovalCancelled { id } => self.approvals.retain(|r| r.id != id),
            CoreEvent::QuestionRequested(req) => self.question = Some(req),
            CoreEvent::QuestionCancelled { id } => {
                if self.question.as_ref().is_some_and(|q| q.id == id) {
                    self.question = None;
                }
            }
            CoreEvent::McpConsentRequested(req) => self.consent = Some(req),
            CoreEvent::QueuedMessagesReturned(messages) => {
                self.notice = Some(format!("未发送的内容\n{}", messages.join("\n")))
            }
            // 设置、模型用量、实时状态与 MCP 状态以核心快照为准。
            CoreEvent::ModelStarted
            | CoreEvent::ModelProgress(_)
            | CoreEvent::Status(_)
            | CoreEvent::AgentsChanged(_)
            | CoreEvent::SettingsChanged(_)
            | CoreEvent::TitleChanged(_)
            | CoreEvent::ContextUsage(_)
            | CoreEvent::McpStatusChanged(_)
            | CoreEvent::QueueChanged(_) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use goldbot_core::{NoticeLevel, ToolOrigin, ToolOutputPart, ToolUpdateRecord};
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
        }
    }

    fn detail(detail: WorkerEvent) -> HistoryItem {
        HistoryItem::WorkerDetail {
            id: "same".into(),
            detail,
        }
    }

    #[test]
    fn replay_keeps_workers_in_their_turn_without_restarting_the_clock() {
        let mut log = Timeline::replay(vec![
            TurnHistory {
                status: TurnStatus::Completed,
                items: vec![
                    worker(ActivityState::Running),
                    detail(WorkerEvent::Message {
                        text: "测试通过".into(),
                    }),
                    worker(ActivityState::Completed),
                ],
            },
            TurnHistory {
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
            target: Some("test.rs".into()),
        }));
        assert_eq!(log.updated_row(&update), Some(0));
        log.apply(update);
        log.apply(CoreEvent::HistoryAppended(detail(WorkerEvent::Usage {
            used: 4,
            size: 30,
        })));
        log.apply(CoreEvent::TurnFinished {
            status: TurnStatus::Cancelled,
        });
        log.apply(CoreEvent::HistoryAppended(detail(WorkerEvent::Message {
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
            status: TurnStatus::Cancelled,
        });
        a.apply(CoreEvent::HistoryAppended(HistoryItem::AssistantText {
            text: "成功".into(),
        }));
        a.apply(CoreEvent::TurnFinished {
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
    }
}
