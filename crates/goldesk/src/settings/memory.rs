//! 只通过核心的已提交来源检查和项目配置更新记忆。
use goldbot_core::{MemoryEntry, MemoryMessage, MemorySource};
use gpui_kit::{component::input::Input, prelude::FluentBuilder, *};

use super::{
    Confirmation, Goldesk, Page, Settings, card, entry,
    project::{Job, run_job},
};
use crate::style::*;

#[derive(Clone)]
pub(super) enum Draft {
    Source(MemorySource),
    Replace(MemoryEntry),
}

fn source_label(source: &MemorySource) -> String {
    let kind = match source.message {
        MemoryMessage::User(_) => "用户消息",
        MemoryMessage::Final => "最终回复",
    };
    format!("第 {} 轮 · {kind}", source.turn.saturating_add(1))
}

impl Goldesk {
    pub(crate) fn draft_memory(
        &mut self,
        id: &str,
        i: usize,
        selected: &str,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(chat) = self.chat().filter(|chat| chat.handle.id() == id) else {
            return;
        };
        let Some(&(turn, message)) = chat.history.memory_lines.get(&i) else {
            return;
        };
        let (crate::timeline::Line::User(text) | crate::timeline::Line::Assistant(text)) =
            &chat.history.lines[i]
        else {
            return;
        };
        let source = MemorySource::new(id, turn, message, text);
        let fragment = if !selected.trim().is_empty() && text.contains(selected) {
            selected
        } else {
            text
        };
        let compact = fragment.split_whitespace().collect::<Vec<_>>().join(" ");
        let sensitive = MemorySource::sensitive(&compact);
        let value = if sensitive {
            String::new()
        } else {
            compact.chars().take(120).collect()
        };
        self.show_settings(Page::Memory, w, cx);
        if let Some(s) = &mut self.ui.settings {
            s.memory_draft = Some(Draft::Source(source));
            if sensitive {
                s.notice =
                    Some("检测到疑似凭据，已跳过预填。请手动填写不含敏感信息的约定。".into());
            } else if compact.len() > value.len() {
                s.notice = Some("仅预填前 120 字，请精简为一条完整的长期约定。".into());
            }
            s.name.update(cx, |input, cx| {
                input.set_value(value, w, cx);
                input.focus(w, cx);
            });
        }
    }

    fn commit_memory(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        let Some(s) = &mut self.ui.settings else {
            return;
        };
        if s.busy {
            return;
        }
        let value = s.name.read(cx).value().to_string();
        let source = match &s.memory_draft {
            Some(Draft::Replace(old)) => {
                confirm_replace(s, old.clone(), None, cx);
                return;
            }
            Some(Draft::Source(source)) => Some(source.clone()),
            None => None,
        };
        run_job(self, Job::AddNote(value, source), w, cx);
    }
}

fn confirm_replace(
    s: &mut Settings,
    old: MemoryEntry,
    source: Option<MemorySource>,
    cx: &mut Context<Goldesk>,
) {
    let value = s.name.read(cx).value().to_string();
    if MemorySource::sensitive(&value) || value.trim().is_empty() || value.chars().count() > 120 {
        s.notice = Some("请填写 1 至 120 字的新规则，并移除凭据".into());
    } else {
        s.confirm = Some(Confirmation::ReplaceMemory(old, value, source));
    }
    cx.notify();
}

pub(super) fn memory_form(
    desk: &Goldesk,
    s: &Settings,
    p: Palette,
    cx: &mut Context<Goldesk>,
) -> Div {
    let active = desk.chat().unwrap().handle.snapshot().use_memory;
    let (label, explanation) = match &s.memory_draft {
        Some(Draft::Source(source)) => (
            "保存记忆",
            format!(
                "来自{}　·　请核对并精简为长期约定，最多 120 字",
                source_label(source)
            ),
        ),
        Some(Draft::Replace(old)) => (
            "核对替换",
            format!("原规则　{}　·　确认后原规则将失效", old.text),
        ),
        None => (
            "添加",
            "手动添加长期偏好或项目约定，默认按关联使用。".into(),
        ),
    };
    let editor = card(p).child(
        entry(
            "在当前项目中使用记忆",
            "所有会话和入口共享。开启后自动引用相关记忆，主模型可检索、新增、更新和标记失效。",
            p,
        )
        .child(
            control("use-memory", p)
                .bg(p.rail)
                .child(if active { "已开启" } else { "已关闭" })
                .on_click(cx.listener(move |this, _, w, cx| {
                    run_job(this, Job::SetMemory(!active), w, cx);
                }))
                .test_support(),
        ),
    );
    if !active {
        return editor.child(super::hint(
            "已停止读取和写入。原有记忆保留，重新开启后可管理。",
            p,
        ));
    }
    let editor = editor
        .child(super::hint(
            "写入遵循当前模式和审批规则。计划模式只允许检索。",
            p,
        ))
        .child(super::hint(explanation, p))
        .child(
            row()
                .gap_2()
                .child(div().min_w_0().flex_1().child(Input::new(&s.name)))
                .when(s.memory_draft.is_some(), |bar| {
                    bar.child(
                        control("cancel-memory", p)
                            .child("取消")
                            .on_click(cx.listener(|desk, _, w, cx| {
                                if let Some(s) = &mut desk.ui.settings
                                    && !s.busy
                                {
                                    s.memory_draft = None;
                                    s.notice = None;
                                    s.clear(w, cx);
                                    cx.notify();
                                }
                            }))
                            .test_support(),
                    )
                })
                .child(
                    primary("add-memory", label, p)
                        .on_click(cx.listener(|desk, _, w, cx| desk.commit_memory(w, cx)))
                        .test_support(),
                ),
        );
    let mut list = card(p).child(
        row()
            .justify_between()
            .child(format!("项目记忆  ·  {}", s.notes.len()))
            .child(super::hint("最多常驻两条，失效项不参与检索", p)),
    );
    if s.notes.is_empty() && !s.busy {
        list = list.child(super::hint("暂无记忆。可在对话的复制按钮旁选择保存。", p));
    }
    for (i, note) in s.notes.iter().enumerate() {
        let mut meta = row()
            .gap_2()
            .text_size(px(12.))
            .child(
                div()
                    .text_color(if note.active { p.good } else { p.muted })
                    .child(if note.active {
                        "● 生效"
                    } else {
                        "○ 失效"
                    }),
            )
            .child(
                div()
                    .text_color(p.muted)
                    .child(if note.pinned { "常驻" } else { "关联" }),
            );
        if let Some(source) = &note.source {
            let title = desk
                .workspace
                .sessions
                .iter()
                .find(|item| {
                    item.id == source.session_id && item.cwd == desk.chat().unwrap().handle.cwd()
                })
                .and_then(|s| s.title.as_deref())
                .unwrap_or("原对话");
            let caption = format!(
                "{} · {}",
                title.chars().take(18).collect::<String>(),
                source_label(source)
            );
            let source = source.clone();
            meta = meta.child(
                control(("memory-source", i), p)
                    .text_color(p.accent)
                    .child(icon("arrow-up-right", 14.))
                    .child(div().max_w(px(310.)).truncate().child(caption))
                    .on_click(cx.listener(move |desk, _, w, cx| {
                        if let Some(s) = &mut desk.ui.settings
                            && s.blocks_navigation(cx)
                        {
                            s.notice = Some("请先保存或取消正在编辑的记忆".into());
                            cx.notify();
                            return;
                        }
                        run_job(desk, Job::Locate(source.clone()), w, cx);
                    }))
                    .test_support(),
            );
        } else {
            meta = meta.child(div().text_color(p.muted).child("无对话来源"));
        }
        let entry = note.clone();
        let mut actions = row().gap_1().text_size(px(13.)).text_color(p.muted).child(
            control(("memory-active", i), p)
                .child(if note.active {
                    "标记失效"
                } else {
                    "恢复生效"
                })
                .on_click(cx.listener(move |desk, _, w, cx| {
                    run_job(desk, Job::Activate(entry.clone()), w, cx)
                }))
                .test_support(),
        );
        if note.active {
            let pin = note.clone();
            let previous = note.clone();
            actions = actions
                .child(
                    control(("memory-pin", i), p)
                        .child(if note.pinned {
                            "设为关联"
                        } else {
                            "设为常驻"
                        })
                        .on_click(cx.listener(move |desk, _, w, cx| {
                            run_job(desk, Job::Pin(pin.clone()), w, cx)
                        }))
                        .test_support(),
                )
                .child(
                    control(("memory-replace", i), p)
                        .child(if matches!(s.memory_draft, Some(Draft::Source(_))) {
                            "用草稿替换"
                        } else {
                            "替换"
                        })
                        .on_click(cx.listener(move |desk, _, w, cx| {
                            if let Some(s) = &mut desk.ui.settings {
                                if s.busy {
                                    return;
                                }
                                if let Some(Draft::Source(source)) = &s.memory_draft {
                                    confirm_replace(s, previous.clone(), Some(source.clone()), cx);
                                } else if s.blocks_navigation(cx) {
                                    s.notice = Some("请先保存或取消正在编辑的记忆".into());
                                } else {
                                    s.memory_draft = Some(Draft::Replace(previous.clone()));
                                    s.name.update(cx, |input, cx| {
                                        input.set_value(previous.text.clone(), w, cx);
                                        input.focus(w, cx);
                                    });
                                }
                                cx.notify();
                            }
                        }))
                        .test_support(),
                );
        }
        actions = actions.child(
            button(("delete-note", i), "trash", "移除这条记忆", p)
                .on_click(cx.listener(move |desk, _, _, cx| {
                    if let Some(s) = &mut desk.ui.settings
                        && !s.busy
                    {
                        s.confirm = Some(Confirmation::Memory(i));
                    }
                    cx.notify();
                }))
                .test_support(),
        );
        list = list.child(
            col()
                .gap_1()
                .pt_2()
                .border_t_1()
                .border_color(p.line)
                .child(
                    div()
                        .line_height(px(23.))
                        .when(!note.active, |el| el.text_color(p.muted))
                        .child(note.text.clone()),
                )
                .child(
                    row()
                        .justify_between()
                        .flex_wrap()
                        .child(meta)
                        .child(actions),
                ),
        );
    }
    col().gap_4().child(editor).child(list)
}
