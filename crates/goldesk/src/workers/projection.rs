//! 子智能体面板纯数据投影、状态分组与文案格式化（无 GPUI 渲染依赖）。

use std::time::Duration;

use goldbot_core::{ActivityState, WorkerFailure, WorkerPhase, WorkerReport, usage::Counts};

use crate::timeline::{Line, Timeline, WorkerView};

pub(crate) fn status_label(state: ActivityState) -> &'static str {
    match state {
        ActivityState::Running => "处理中",
        ActivityState::Completed => "已完成",
        ActivityState::Cancelled => "已取消",
        ActivityState::Failed => "失败",
    }
}

pub(crate) fn elapsed(duration: Duration) -> String {
    let seconds = duration.as_secs();
    if seconds == 0 && !duration.is_zero() {
        format!("{} ms", duration.as_millis())
    } else if seconds < 60 {
        format!("{seconds}s")
    } else {
        format!("{}m {:02}s", seconds / 60, seconds % 60)
    }
}

pub(super) fn number(n: u64) -> String {
    let mut text = n.to_string();
    for index in (1..text.len()).rev().skip(2).step_by(3) {
        text.insert(index, ',');
    }
    text
}

pub(super) fn usage(
    Counts {
        reported,
        missing,
        tokens,
    }: Counts,
    live: bool,
) -> String {
    match (reported, missing) {
        (0, 0) if live => "等待用量回执".into(),
        (0, 0) => "未请求模型".into(),
        (0, n) => format!("用量缺报 {n} 次"),
        (_, 0) => format!("{} Token", number(tokens)),
        (_, n) => format!("已知 {} Token · 缺报 {n} 次", number(tokens)),
    }
}

pub(super) fn is_running(line: &Line) -> bool {
    matches!(
        line,
        Line::Worker {
            state: ActivityState::Running,
            ..
        }
    )
}

pub(super) struct Group {
    pub label: Option<String>,
    pub active: usize,
    pub rows: Vec<usize>,
}

// 同一组只要有一项未结束，就整体保留在活跃区。旧记录不按标题或相邻位置猜测批次。
pub(super) fn groups(log: &Timeline) -> impl Iterator<Item = Group> {
    let mut graphs = 0;
    log.worker_groups.values().filter_map(move |all| {
        let rows = all
            .iter()
            .copied()
            .filter(|&i| log.latest_worker(i) == i)
            .collect::<Vec<_>>();
        let &first = rows.first()?;
        let Line::Worker { view, .. } = &log.lines[first] else {
            unreachable!()
        };
        let label = view
            .report
            .as_ref()
            .filter(|r| !r.group_id.is_empty())
            .map(|r| {
                if r.node.is_some() {
                    graphs += 1;
                    format!("任务图 {graphs}")
                } else {
                    "子智能体".to_owned()
                }
            });
        let active = rows.iter().filter(|&&i| is_running(&log.lines[i])).count();
        Some(Group {
            label,
            active,
            rows,
        })
    })
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum PanelItem {
    Section {
        active: bool,
        count: usize,
    },
    Header {
        label: String,
        first: usize,
        active: usize,
        total: usize,
    },
    Worker {
        index: Option<usize>,
        line: usize,
    },
}

// 列表直接子项的顺序与定位使用相同的投影，状态变化后不复用旧的坐标。
pub(super) fn panel_items(log: &Timeline) -> Vec<PanelItem> {
    let mut rows = Vec::new();
    let (active, mut ended): (Vec<_>, Vec<_>) = groups(log).partition(|g| g.active > 0);
    ended.reverse();
    for (live, groups) in [(true, active), (false, ended)] {
        if groups.is_empty() {
            continue;
        }
        let count = groups
            .iter()
            .map(|g| if live { g.active } else { g.rows.len() })
            .sum();
        rows.push(PanelItem::Section {
            active: live,
            count,
        });
        for group in groups {
            if let Some(label) = group.label {
                rows.push(PanelItem::Header {
                    label,
                    first: group.rows[0],
                    active: group.active,
                    total: group.rows.len(),
                });
            }
            for (index, &line) in group.rows.iter().enumerate() {
                rows.push(PanelItem::Worker {
                    index: (group.rows.len() > 1).then_some(index),
                    line,
                });
            }
        }
    }
    rows
}

pub(crate) fn reason(r: &WorkerReport) -> Option<String> {
    use WorkerPhase::*;
    Some(match r.phase {
        Waiting if !r.waiting_for.is_empty() => format!("等待 {}", r.waiting_for.join("、")),
        Waiting => "等待上游任务结束".into(),
        Queued if r.runs > 0 => "等待继续执行".into(),
        Queued => "等待可用的执行名额".into(),
        Skipped if !r.waiting_for.is_empty() => {
            format!("上游未成功 · {}", r.waiting_for.join("、"))
        }
        Skipped => "未满足执行条件".into(),
        Cancelled => "任务已停止".into(),
        Cancelling => "正在停止任务".into(),
        TimedOut => "已超过执行时限".into(),
        Failed => match r.failure {
            Some(WorkerFailure::Initialization) => "未能初始化子任务",
            Some(WorkerFailure::ModelRequest) => "模型请求失败，请检查模型配置和网络连接",
            Some(WorkerFailure::InvalidResponse) => "模型未返回有效答复",
            Some(WorkerFailure::ToolExit) => "工具异常退出",
            Some(WorkerFailure::StepLimit) => "达到步数上限",
            Some(WorkerFailure::WorkerExit) => "子任务异常退出",
            None => "任务执行失败",
        }
        .into(),
        _ => return None,
    })
}

pub(crate) fn task_label(
    title: &str,
    report: Option<&WorkerReport>,
    index: Option<usize>,
) -> String {
    if let Some(node) = report.and_then(|r| r.node.as_deref()) {
        // 优先使用结构化角色名；旧历史缺失 role 时仅保留最小标题回退。
        let role = report
            .and_then(|r| r.role.as_deref())
            .filter(|r| !r.is_empty())
            .or_else(|| {
                (!title.starts_with("DAG · "))
                    .then(|| title.split_once(" · DAG · ").map(|(name, _)| name))
                    .flatten()
            });
        return match role {
            Some(name) => format!("{node} · {name}"),
            None => node.to_owned(),
        };
    }
    match index {
        Some(i) if report.is_some() => format!("#{}  {title}", i + 1),
        _ => title.to_owned(),
    }
}

pub(super) fn legacy_title_parts<'a>(
    title: &'a str,
    report: Option<&WorkerReport>,
) -> Option<(&'a str, &'a str)> {
    report
        .is_none()
        .then(|| title.split_once(" · ").unwrap_or((title, "")))
}

pub(super) fn worker_metadata(view: &WorkerView, running: bool, available: &[String]) -> String {
    let report = view.report.as_deref();
    let time = view
        .duration()
        .map(elapsed)
        .unwrap_or_else(|| "耗时未知".into());
    let tokens = report.filter(|_| !view.interrupted).map_or_else(
        || "用量未知".into(),
        |r| usage(r.usage, r.phase.is_running()),
    );
    let metadata = match report {
        Some(r) if r.runs > 1 => format!("累计 {time} · {tokens}"),
        Some(r) if r.runs == 0 => tokens,
        _ => format!("{time} · {tokens}"),
    };
    if view.dynamic() && !running {
        let state = if available.contains(&view.id) {
            "可续派"
        } else {
            "仅可回看"
        };
        format!("{metadata} · {state}")
    } else {
        metadata
    }
}

#[cfg(test)]
mod tests {
    use goldbot_core::{CoreEvent, HistoryItem};

    use super::*;

    #[test]
    fn token_receipts_distinguish_unknown_missing_and_zero() {
        let counts = Counts::default();
        assert_eq!(usage(counts, false), "未请求模型");
        assert_eq!(usage(counts, true), "等待用量回执");
        assert_eq!(
            usage(
                Counts {
                    reported: 1,
                    ..counts
                },
                false
            ),
            "0 Token"
        );
        assert_eq!(
            usage(
                Counts {
                    missing: 2,
                    ..counts
                },
                false
            ),
            "用量缺报 2 次"
        );
        assert_eq!(
            usage(
                Counts {
                    reported: 1,
                    tokens: 1234567,
                    missing: 1
                },
                false
            ),
            "已知 1,234,567 Token · 缺报 1 次"
        );
    }

    #[test]
    fn waiting_and_skipped_show_only_the_outstanding_dependencies() {
        let mut report = WorkerReport {
            phase: WorkerPhase::Waiting,
            dependencies: vec!["build".into(), "test".into()],
            waiting_for: vec!["test".into()],
            ..Default::default()
        };
        assert_eq!(reason(&report).as_deref(), Some("等待 test"));
        report.phase = WorkerPhase::Skipped;
        assert_eq!(reason(&report).as_deref(), Some("上游未成功 · test"));
    }

    #[test]
    fn task_label_prefers_structured_role_and_falls_back_for_legacy_history() {
        let structured = WorkerReport {
            node: Some("review".into()),
            role: Some("代码评审".into()),
            dispatch: 1,
            ..Default::default()
        };
        // 新派发记录不再依赖标题中的 " · DAG · " 分隔符。
        assert_eq!(
            task_label("自定义标题格式", Some(&structured), Some(0)),
            "review · 代码评审"
        );

        let legacy = WorkerReport {
            node: Some("report".into()),
            role: None,
            ..Default::default()
        };
        assert_eq!(
            task_label("汇总 · DAG · report", Some(&legacy), None),
            "report · 汇总"
        );
        assert_eq!(task_label("DAG · report", Some(&legacy), None), "report");
    }

    #[test]
    fn panel_items_partition_active_and_ended_groups_in_stable_order() {
        let mut log = Timeline::default();
        log.apply(CoreEvent::TurnStarted { input: vec![] });
        log.apply(CoreEvent::HistoryAppended(HistoryItem::Worker {
            id: "done".into(),
            title: "已完成成员".into(),
            state: ActivityState::Completed,
            report: Some(Box::new(WorkerReport {
                group_id: "g-done".into(),
                phase: WorkerPhase::Completed,
                dispatch: 1,
                ..Default::default()
            })),
        }));
        log.apply(CoreEvent::HistoryAppended(HistoryItem::Worker {
            id: "live".into(),
            title: "DAG · build".into(),
            state: ActivityState::Running,
            report: Some(Box::new(WorkerReport {
                group_id: "g-live".into(),
                node: Some("build".into()),
                phase: WorkerPhase::Running,
                dispatch: 1,
                ..Default::default()
            })),
        }));
        assert_eq!(
            panel_items(&log),
            vec![
                PanelItem::Section {
                    active: true,
                    count: 1
                },
                PanelItem::Header {
                    label: "任务图 1".into(),
                    first: 1,
                    active: 1,
                    total: 1
                },
                PanelItem::Worker {
                    index: None,
                    line: 1
                },
                PanelItem::Section {
                    active: false,
                    count: 1
                },
                PanelItem::Header {
                    label: "子智能体".into(),
                    first: 0,
                    active: 0,
                    total: 1
                },
                PanelItem::Worker {
                    index: None,
                    line: 0
                },
            ]
        );
    }
}
