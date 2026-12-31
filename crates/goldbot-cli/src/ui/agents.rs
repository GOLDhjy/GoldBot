//! 子代理活动面板。只展示管理器提供的状态、计数和安全摘要。

use crossterm::event::{KeyCode, KeyModifiers};
use crossterm::style::Stylize;
use unicode_width::UnicodeWidthChar;

use crate::ui::screen::{rendered_text_width as width, strip_ansi};
use goldbot_core::AgentView;

const SUMMARY_ROWS: usize = 3;
const HISTORY_ROWS: usize = 5;

#[derive(Default)]
pub(super) struct AgentPanel {
    agents: Vec<AgentView>,
    selected: Option<usize>,
    // 没有指定结束位置时，始终跟随最新活动。
    history_end: Option<usize>,
    page_size: usize,
}

impl AgentPanel {
    pub(super) fn has_active(&self) -> bool {
        self.agents.iter().any(|agent| agent.active)
    }

    pub(super) fn update(&mut self, agents: Vec<AgentView>) {
        // 新任务插入或排序变化时，保持用户正在查看的子代理。
        if let Some(index) = self.selected {
            let id = self.agents[index].id;
            self.selected = agents.iter().position(|agent| agent.id == id);
        }
        self.agents = agents;
    }

    pub(super) fn handle_key(&mut self, key: KeyCode, modifiers: KeyModifiers) -> bool {
        if self.agents.is_empty() {
            return false;
        }
        if matches!(key, KeyCode::Char('g' | 'G')) && modifiers.contains(KeyModifiers::CONTROL) {
            self.selected = self.selected.is_none().then(|| {
                self.agents
                    .iter()
                    .position(|agent| agent.status == "运行中")
                    .or_else(|| self.agents.iter().position(|agent| agent.active))
                    .unwrap_or(0)
            });
            self.history_end = None;
            return true;
        }
        let Some(index) = self.selected.filter(|_| modifiers.is_empty()) else {
            return false;
        };
        let count = self.agents.len();
        match key {
            KeyCode::Up => self.selected = Some((index + count - 1) % count),
            KeyCode::Down => self.selected = Some((index + 1) % count),
            KeyCode::PageUp | KeyCode::PageDown => {
                let len = self.agents[index].history.len();
                let end = self.history_end.unwrap_or(len).min(len);
                let step = self.page_size.max(1);
                let new_end = if key == KeyCode::PageUp {
                    end.saturating_sub(step).max(step)
                } else {
                    end + step
                };
                self.history_end = (new_end < len).then_some(new_end);
                return true;
            }
            _ => return false,
        }
        self.history_end = None;
        true
    }

    pub(super) fn lines(&mut self, cols: usize, rows: usize) -> Vec<String> {
        if self.agents.is_empty() || rows == 0 || cols == 0 {
            return Vec::new();
        }
        let total = self.agents.len();
        if let Some(index) = self.selected {
            let agent = &self.agents[index];
            let mut title = format!("子代理  {}/{total}", index + 1);
            if let Some((used, size)) = agent.context_usage {
                title.push_str(&format!("  上下文 {used}/{size}"));
            }
            let mut lines = vec![header(&title, true, cols)];
            if rows > 1 {
                lines.push(agent_line(agent, cols));
            }
            self.page_size = rows.saturating_sub(2).min(HISTORY_ROWS);
            let len = agent.history.len();
            let end = self.history_end.unwrap_or(len).max(self.page_size).min(len);
            for i in end.saturating_sub(self.page_size)..end {
                let record = format!("    {:>2}  {}", i + 1, agent.history[i]);
                lines.push(clip(&record, cols).grey().to_string());
            }
            return lines;
        }

        let active = self.agents.iter().filter(|agent| agent.active).count();
        let title = if active == 0 {
            let commands: usize = self.agents.iter().map(|a| a.commands).sum();
            let summary = if total == 1 {
                self.agents[0].status.to_owned()
            } else {
                let completed = self.agents.iter().filter(|a| a.status == "已完成").count();
                format!("已结束  成功 {completed}/{total}")
            };
            format!("子代理  {summary}  共 {commands} 条命令")
        } else {
            format!("子代理  活跃 {active}/{total}")
        };
        let mut lines = vec![header(&title, false, cols)];
        // 优先显示正在工作的代理，避免被等待依赖的 DAG 节点占满。
        let running = self.agents.iter().filter(|a| a.status == "运行中");
        let waiting = self
            .agents
            .iter()
            .filter(|a| a.active && a.status != "运行中");
        for agent in running.chain(waiting).take(SUMMARY_ROWS.min(rows - 1)) {
            lines.push(agent_line(agent, cols));
        }
        lines
    }
}

fn header(title: &str, expanded: bool, cols: usize) -> String {
    let hints = if expanded {
        &[
            "Ctrl+G 收起   ↑↓ 切换   PgUp/PgDn 记录",
            "Ctrl+G 收起   ↑↓ 切换",
            "Ctrl+G 收起",
        ][..]
    } else {
        &["Ctrl+G 详情"][..]
    };
    let hint = hints
        .iter()
        .copied()
        .find(|hint| width(title) + width(hint) + 2 <= cols)
        .unwrap_or("Ctrl+G");
    let title = clip(title, cols.saturating_sub(width(hint) + 2));
    if title.is_empty() {
        return clip(hint, cols).grey().to_string();
    }
    format!("{}  {}", title.cyan().bold(), hint.grey())
}

fn agent_line(agent: &AgentView, cols: usize) -> String {
    let label = format!("  #{}  {}", agent.id, agent.title);
    let state = match (agent.status, agent.current.as_str()) {
        ("运行中", action) if !action.is_empty() && cols < 60 => action.to_owned(),
        ("运行中", action) if !action.is_empty() => format!("运行中 · {action}"),
        (status, _) => status.to_owned(),
    };
    let counters = if agent.active && agent.tools == 0 && agent.status != "运行中" {
        String::new()
    } else {
        let full = format!("  工具 {} 次  命令 {} 条", agent.tools, agent.commands);
        let short = format!("  {} 条命令", agent.commands);
        [full, short]
            .into_iter()
            .find(|s| width(s) + width(&state) + 14 <= cols)
            .unwrap_or_default()
    };
    let budget = cols
        .saturating_sub(width(&state) + width(&counters) + 2)
        .min(36);
    if budget < 6 {
        return clip(&format!("#{} {state}", agent.id), cols);
    }
    let label = clip(&label, budget);
    let gap = " ".repeat(budget - width(&label) + 2);
    let state = match agent.status {
        "运行中" => state.cyan(),
        "已完成" => state.green(),
        "失败" | "已超时" => state.red(),
        _ => state.dark_yellow(),
    };
    format!("{}{gap}{state}{}", label.white(), counters.grey())
}

// 标题可能由模型提供，去掉终端控制字符，按显示宽度保留开头。
fn clip(text: &str, cols: usize) -> String {
    let mut clean = strip_ansi(text).replace(char::is_control, " ");
    if width(&clean) <= cols {
        return clean;
    }
    let mut used = 0;
    for (pos, ch) in clean.char_indices() {
        used += ch.width().unwrap_or(0);
        if used >= cols {
            clean.truncate(pos);
            if cols > 0 {
                clean.push('…');
            }
            break;
        }
    }
    clean
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::App;
    use crate::ui::{input::handle_key, screen::Screen};

    fn running(id: u64) -> AgentView {
        AgentView {
            id,
            title: format!("审查模块 {id}"),
            status: "运行中",
            active: true,
            context_usage: None,
            tools: 12,
            commands: 8,
            current: "读取文件".into(),
            history: (1..=11).map(|i| format!("操作 {i}")).collect(),
            ..Default::default()
        }
    }

    fn text(panel: &mut AgentPanel) -> String {
        strip_ansi(&panel.lines(80, 12).join("\n"))
    }

    #[test]
    fn summary_prioritizes_running_nodes_and_keeps_finished_history() {
        let mut panel = AgentPanel::default();
        let waiting = AgentView {
            status: "等待依赖",
            active: true,
            ..Default::default()
        };
        panel.update(vec![waiting; 5].into_iter().chain([running(7)]).collect());
        let live = text(&mut panel);
        assert!(live.contains("审查模块 7"));
        assert!(live.contains("运行中 · 读取文件"));
        assert!(live.contains("工具 12 次  命令 8 条"));
        assert_eq!(live.lines().count(), 1 + SUMMARY_ROWS);
        panel.update(vec![AgentView {
            active: false,
            status: "已完成",
            ..running(7)
        }]);
        let done = text(&mut panel);
        assert!(done.contains("已完成  共 8 条命令"));
        assert_eq!(done.lines().count(), 1);
        assert!(panel.handle_key(KeyCode::Char('g'), KeyModifiers::CONTROL));
        assert!(text(&mut panel).contains("操作 11"));
        panel.update(Vec::new());
        assert!(text(&mut panel).is_empty());
        assert!(!panel.handle_key(KeyCode::Down, KeyModifiers::NONE));
    }

    #[tokio::test]
    async fn keyboard_keeps_selection_across_updates_and_respects_editing() {
        let mut app = App::new().await;
        let mut screen = Screen::new_headless().unwrap();
        screen.set_agents(vec![running(1), running(2)]);
        handle_key(
            &mut app,
            &mut screen,
            KeyCode::Char('g'),
            KeyModifiers::CONTROL,
        )
        .await;
        handle_key(&mut app, &mut screen, KeyCode::Down, KeyModifiers::NONE).await;
        screen.set_agents(vec![running(2), running(1)]);
        let latest = text(&mut screen.agents);
        assert!(latest.contains("审查模块 2") && latest.contains("操作 11"));
        handle_key(&mut app, &mut screen, KeyCode::PageUp, KeyModifiers::NONE).await;
        let earlier = text(&mut screen.agents);
        assert!(earlier.contains("操作 6") && !earlier.contains("操作 11"));
        handle_key(&mut app, &mut screen, KeyCode::PageDown, KeyModifiers::NONE).await;
        assert!(text(&mut screen.agents).contains("操作 11"));
        screen.input = "a\nb".into();
        screen.input_cursor = 3;
        handle_key(&mut app, &mut screen, KeyCode::Up, KeyModifiers::NONE).await;
        assert_eq!(screen.input_cursor, 1);
        assert!(text(&mut screen.agents).contains("审查模块 2"));
        screen.clear_agents();
        assert!(text(&mut screen.agents).is_empty());
    }

    #[test]
    fn narrow_panels_stay_within_bounds_and_strip_terminal_controls() {
        let mut panel = AgentPanel::default();
        let mut agent = running(1);
        agent.title = "标题\n换行\r\t\x1b[2J".repeat(10);
        agent.history.push("摘要\x1b]0;标题\x07\n换行".into());
        panel.update(vec![agent]);
        for _ in 0..2 {
            for cols in 0..90 {
                let lines = panel.lines(cols, 4);
                assert!(lines.len() <= 4);
                for line in lines {
                    let plain = strip_ansi(&line);
                    assert!(width(&plain) <= cols, "{cols}: {plain}");
                    assert!(!plain.contains(char::is_control));
                }
            }
            panel.handle_key(KeyCode::Char('g'), KeyModifiers::CONTROL);
        }
    }
}
