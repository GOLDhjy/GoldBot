//! 复用核心的内置命令名和匹配顺序。桌面端只把本地动作分派到已有的菜单和会话接口。
use goldbot_core::{
    SessionSnapshot,
    paths::display_path,
    tools::command::{BuiltinCommand as Builtin, CommandAction, all_commands, filter_commands},
};
use gpui_kit::*;

use super::{Menu, picker::mode_info};
use crate::{Goldesk, settings::Page};

pub fn presentation(action: Builtin) -> (&'static str, &'static str) {
    match action {
        Builtin::NewSession => ("square-pen", "新建对话"),
        Builtin::Session => ("search", "搜索会话"),
        Builtin::Model => ("box", "选择模型"),
        Builtin::Thinking => ("brain", "推理强度"),
        Builtin::Compact => ("minimize-2", "压缩上下文"),
        Builtin::Clear => ("eraser", "清空上下文"),
        Builtin::Undo => ("undo-2", "撤销编辑"),
        Builtin::Memory => ("book-open", "项目记忆"),
        Builtin::NoMemory => ("sliders-horizontal", "切换记忆注入"),
        Builtin::Skills => ("blocks", "管理技能"),
        Builtin::Mcp => ("plug", "MCP 服务"),
        Builtin::Status => ("gauge", "会话状态"),
        Builtin::Help => ("keyboard", "快捷键帮助"),
        Builtin::DeleteSession => ("trash", "删除会话"),
    }
}

pub fn command_rows(mut snapshot: SessionSnapshot, token: &str) -> Vec<(String, String)> {
    let (prefix, query) = token.split_at(1);
    let skills = prefix == "$";
    snapshot.commands.retain(|c| c.is_skill() == skills);
    let commands = if skills {
        snapshot.commands
    } else {
        let mut commands = all_commands(&snapshot.commands);
        commands.sort_by_key(|cmd| match cmd.action {
            CommandAction::Builtin(
                Builtin::NewSession | Builtin::Model | Builtin::Thinking | Builtin::Compact,
            ) => 0,
            CommandAction::Builtin(Builtin::DeleteSession) => 2,
            CommandAction::Builtin(_) => 1,
            _ => 3,
        });
        let backend = &snapshot.settings.backend;
        // 桌面端提供选项菜单和确认框。用界面上的中文名称也能找到对应操作。
        for cmd in &mut commands {
            let CommandAction::Builtin(action) = cmd.action else {
                continue;
            };
            let (_, title) = presentation(action);
            let detail = match action {
                Builtin::NewSession => "在当前项目中新建空白对话",
                Builtin::Session => "浏览并恢复历史会话",
                Builtin::Model => backend.model_name(),
                Builtin::Thinking => backend
                    .thought_level()
                    .map(super::picker::effort_label)
                    .unwrap_or("当前模型不支持调整"),
                Builtin::Compact => "将较早的消息整理为摘要",
                Builtin::Clear => "保留会话历史和本次授权",
                Builtin::Undo => "先预览本轮文件修改",
                Builtin::Memory => "查看和编辑当前项目的记忆",
                Builtin::NoMemory if snapshot.use_memory => "当前已开启，选择后关闭",
                Builtin::NoMemory => "当前已关闭，选择后开启",
                Builtin::Skills => "打开技能库，输入 $ 可直接选择技能",
                Builtin::Mcp => "查看连接状态并管理服务器",
                Builtin::Status => "查看项目、模型和执行模式",
                Builtin::Help => "查看快捷键与输入提示",
                Builtin::DeleteSession => "确认后移除当前会话并新建对话",
            };
            cmd.description = format!("{title} {detail}");
        }
        commands
    };
    filter_commands(&commands, query)
        .into_iter()
        .map(|cmd| (cmd.description.clone(), format!("{prefix}{} ", cmd.name)))
        .collect()
}

impl Goldesk {
    pub(super) fn toggle_memory(&mut self, cx: &mut Context<Self>) {
        let Some(chat) = self.chat() else { return };
        let enable = !chat.handle.snapshot().use_memory;
        self.request(cx, move |h| async move {
            h.set_use_memory(enable).await?;
            Ok(Some(
                if enable {
                    "已开启项目记忆注入"
                } else {
                    "已关闭项目记忆注入"
                }
                .into(),
            ))
        });
    }

    pub(super) fn compact_context(&mut self, cx: &mut Context<Self>) {
        self.request(cx, |h| async move {
            let summary = h.compact().await?;
            Ok(Some(
                summary
                    .map(|(_, n)| format!("已压缩 {n} 条记录"))
                    .unwrap_or_else(|| "当前无需压缩".into()),
            ))
        });
    }

    pub(crate) fn run_builtin(&mut self, action: Builtin, w: &mut Window, cx: &mut Context<Self>) {
        let Some(chat) = self.active.as_ref().and_then(|id| self.chats.get_mut(id)) else {
            return;
        };
        if self.loading || chat.stale || chat.busy() || chat.attaching {
            return;
        }
        self.menu = None;
        self.suggestions = Default::default();
        chat.input.update(cx, |input, cx| {
            input.set_value("", w, cx);
            input.focus(w, cx);
        });
        match action {
            Builtin::NewSession => self.new_thread(w, cx),
            Builtin::Session => {
                self.searching = false;
                self.search_threads(w, cx);
            }
            Builtin::Model => self.toggle_menu(Menu::Model, cx),
            Builtin::Thinking
                if chat
                    .handle
                    .snapshot()
                    .settings
                    .backend
                    .thought_levels()
                    .is_empty() =>
            {
                chat.history.notice = Some("当前模型不支持调整推理强度。".into());
            }
            Builtin::Thinking => self.toggle_menu(Menu::Thinking, cx),
            Builtin::Compact => self.compact_context(cx),
            Builtin::Clear => self.toggle_menu(Menu::Clear, cx),
            Builtin::Undo => self.preview_undo(cx),
            Builtin::Memory => self.show_settings(Page::Memory, w, cx),
            Builtin::NoMemory => self.toggle_memory(cx),
            Builtin::Skills => self.show_settings(Page::Skills, w, cx),
            Builtin::Mcp => self.show_settings(Page::Servers, w, cx),
            Builtin::Help => self.show_settings(Page::Keys, w, cx),
            Builtin::Status => {
                let snapshot = chat.handle.snapshot();
                chat.history.notice = Some(format!(
                    "{} · {} · {}\n{}",
                    snapshot.settings.backend.model_name(),
                    mode_info(snapshot.settings.mode).1,
                    if snapshot.use_memory {
                        "已注入项目记忆"
                    } else {
                        "未注入项目记忆"
                    },
                    display_path(&snapshot.cwd).display()
                ));
            }
            Builtin::DeleteSession => self.prompt_delete_session(w, cx),
        }
        cx.notify();
    }
}
