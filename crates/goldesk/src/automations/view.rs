use chrono::{DateTime, Local, Utc};
use goldbot_core::automation::Rule;
use gpui_kit::{
    component::input::{Input, Textarea},
    prelude::FluentBuilder,
    *,
};

use crate::{Goldesk, style::*};

fn local_time(timestamp: i64) -> String {
    DateTime::from_timestamp(timestamp, 0)
        .map(|d| d.with_timezone(&Local).format("%m-%d %H:%M").to_string())
        .unwrap_or_default()
}

fn panel(p: Palette) -> Div {
    col()
        .w_full()
        .flex_shrink_0()
        .p_4()
        .gap_3()
        .border_1()
        .border_color(p.line)
        .rounded(px(16.))
}

impl Goldesk {
    pub fn show_automations(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        if self.showing_plugins() {
            self.hide_settings(w, cx);
        }
        if self.loading || self.settings.is_some() {
            return;
        }
        self.automations.visible = true;
        w.focus(&self.focus, cx);
        self.automations.unread = false;
        self.menu = None;
        self.searching = false;
        cx.notify();
    }

    fn add_rule(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        let Some(cwd) = self.chat().map(|c| c.handle.cwd().to_owned()) else {
            return;
        };
        let a = &mut self.automations;
        if a.busy || a.store.is_none() {
            return;
        }
        let mut book = a.book.clone();
        let name = a.name.read(cx).value().to_string();
        let prompt = a.prompt.read(cx).value().to_string();
        if let Err(e) = book.add(cwd, name, prompt, a.minutes, Utc::now().timestamp()) {
            a.notice = Some(e);
            cx.notify();
            return;
        }
        a.name.update(cx, |s, cx| s.set_value("", w, cx));
        a.prompt.update(cx, |s, cx| s.set_value("", w, cx));
        self.save_rules(book, None, cx);
    }

    fn rule_panel(&self, rule: &Rule, p: Palette, cx: &mut Context<Self>) -> Div {
        let a = &self.automations;
        let id = rule.id;
        let index = id as usize;
        let running = a.running == Some(id);
        let state = if running {
            "运行中".into()
        } else if rule.enabled {
            format!("下次 {}", local_time(rule.next))
        } else {
            "已暂停".into()
        };
        let mut buttons = row().w_full().gap_1().flex_wrap().text_size(px(13.));
        if let Some(last) = &rule.last {
            buttons = buttons.child(div().text_color(p.muted).child(format!(
                "{}  {}",
                local_time(last.time),
                last.status
            )));
            if let Some(key) = &last.session {
                let path = rule.cwd.clone();
                let key = key.clone();
                buttons = buttons.child(
                    control(("report", index), p)
                        .text_color(p.accent)
                        .child("查看结果")
                        .on_click(cx.listener(move |this, _, w, cx| {
                            this.open(path.clone(), Some(key.clone()), w, cx)
                        })),
                );
            }
        }
        buttons = buttons.child(div().flex_1());
        if running {
            buttons = buttons.child(
                control(("stop", index), p)
                    .text_color(p.bad)
                    .child(if a.stop { "正在停止…" } else { "停止" })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        let a = &mut this.automations;
                        a.stop = true;
                        if let Some(handle) = &a.handle {
                            handle.cancel_turn();
                        }
                        cx.notify();
                    })),
            );
        } else {
            buttons = buttons.child(
                control(("run", index), p)
                    .child(icon("play", 14.))
                    .child("立即运行")
                    .when(a.running.is_some(), |el| el.opacity(0.3))
                    .on_click(cx.listener(move |this, _, _, cx| this.run_rule(id, cx))),
            );
        }
        buttons = buttons.child(
            control(("pause", index), p)
                .child(if rule.enabled { "暂停" } else { "恢复" })
                .on_click(cx.listener(move |this, _, _, cx| {
                    let mut book = this.automations.book.clone();
                    if let Some(r) = book.rules.iter_mut().find(|r| r.id == id) {
                        r.enabled = !r.enabled;
                        r.next = Utc::now().timestamp() + r.minutes * 60;
                        this.save_rules(book, None, cx);
                    }
                })),
        );
        if !running {
            buttons = buttons.child(
                button(
                    ("remove-rule", index),
                    "trash",
                    "删除规则并保留已提交的会话",
                    p,
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.automations.remove = Some(id);
                    cx.notify();
                })),
            );
        }
        let mut card = panel(p)
            .child(
                row()
                    .gap_2()
                    .child(icon("calendar-clock", 16.))
                    .child(
                        div()
                            .flex_1()
                            .truncate()
                            .font_weight(FontWeight::MEDIUM)
                            .child(rule.name.clone()),
                    )
                    .child(
                        div()
                            .text_size(px(12.))
                            .text_color(if running { p.good } else { p.muted })
                            .child(state),
                    ),
            )
            .child(div().text_color(p.muted).text_size(px(12.)).child(format!(
                "{}  ·  {}  ·  每 {} 分钟",
                self.prefs.project_name(&rule.cwd),
                goldbot_core::paths::display_path(&rule.cwd).display(),
                rule.minutes
            )))
            .child(
                div()
                    .id(("rule-text", index))
                    .max_h(px(108.))
                    .overflow_y_scroll()
                    .child(rule.prompt.clone()),
            )
            .child(buttons);
        if a.remove == Some(id) {
            card =
                card.child(
                    row()
                        .gap_2()
                        .child(div().flex_1().child("删除规则？已完成的会话会保留。"))
                        .child(control(("cancel-remove", index), p).child("取消").on_click(
                            cx.listener(|this, _, _, cx| {
                                this.automations.remove = None;
                                cx.notify();
                            }),
                        ))
                        .child(primary(("confirm-remove", index), "删除", p).on_click(
                            cx.listener(move |this, _, _, cx| {
                                if this.automations.running == Some(id) {
                                    return;
                                }
                                let mut book = this.automations.book.clone();
                                book.rules.retain(|r| r.id != id);
                                this.save_rules(book, None, cx);
                            }),
                        )),
                );
        }
        card
    }

    pub fn automation_page(&self, p: Palette, cx: &mut Context<Self>) -> Div {
        let a = &self.automations;
        let mut list=col().w_full().max_w(px(748.)).flex_shrink_0().gap_4().pt_6().pb_8()
            .child(row().child(div().text_size(px(24.)).line_height(px(34.)).font_weight(FontWeight::MEDIUM).child("自动化")).child(div().flex_1())
                .child(button("close-automations","x","返回对话",p).on_click(cx.listener(|this,_,w,cx|{
                    this.automations.visible=false;this.focus_content(w,cx);cx.notify();
                }))))
            .child(div().text_color(p.muted).child("Goldesk 打开期间按间隔运行，每次使用默认模型新建只读计划会话，关闭期间不补跑。不执行 Shell、文件写入或 MCP。"));
        if let Some(note) = &a.notice {
            list = list.child(
                row()
                    .gap_2()
                    .child(div().flex_1().text_color(p.warn).child(note.clone()))
                    .when(a.store.is_none(), |el| {
                        el.child(
                            control("retry-loading", p)
                                .child("重试")
                                .on_click(cx.listener(|this, _, _, cx| this.read_rules(cx))),
                        )
                    }),
            );
        }
        if a.store.is_some() {
            for rule in &a.book.rules {
                list = list.child(self.rule_panel(rule, p, cx));
            }
            if let Some(chat) = self.chat() {
                let mut interval = row().gap_1().flex_wrap().text_size(px(13.));
                for (mins, label) in [
                    (15, "每 15 分钟"),
                    (60, "每小时"),
                    (360, "每 6 小时"),
                    (1440, "每天"),
                    (10080, "每周"),
                ] {
                    interval = interval.child(
                        control(("frequency", mins as usize), p)
                            .child(label)
                            .when(a.minutes == mins, |el| el.bg(p.selected))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.automations.minutes = mins;
                                cx.notify();
                            })),
                    );
                }
                list = list.child(
                    panel(p)
                        .child(
                            row()
                                .gap_2()
                                .child(icon("plus", 16.))
                                .child("新建自动化")
                                .child(div().flex_1())
                                .child(icon("folder", 14.))
                                .child(
                                    div()
                                        .min_w_0()
                                        .truncate()
                                        .child(self.prefs.project_name(chat.handle.cwd())),
                                ),
                        )
                        .child(Input::new(&a.name))
                        .child(Textarea::new(&a.prompt))
                        .child(interval)
                        .child(
                            row()
                                .gap_2()
                                .child(
                                    div()
                                        .text_color(p.muted)
                                        .text_size(px(12.))
                                        .flex_1()
                                        .child("指令保存在本机，运行会消耗模型额度。"),
                                )
                                .child(
                                    primary("new-rule", "创建并启用", p)
                                        .when(a.busy, |el| el.opacity(0.4))
                                        .on_click(
                                            cx.listener(|this, _, w, cx| this.add_rule(w, cx)),
                                        ),
                                ),
                        ),
                );
            } else {
                list = list.child(
                    row().child(
                        primary("choose-rule-project", "创建项目", p)
                            .on_click(cx.listener(|this, _, w, cx| this.pick_project(w, cx))),
                    ),
                );
            }
        }
        col().flex_1().child(
            col()
                .id("rule-list")
                .items_center()
                .flex_1()
                .px_6()
                .overflow_y_scroll()
                .child(list),
        )
    }
}
