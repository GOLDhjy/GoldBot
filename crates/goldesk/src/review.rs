//! 审查区只响应本地用户的操作，变更范围是项目目录，不按会话过滤。
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use goldbot_core::tools::git::{self, Change, FileAction, Preview, Status};
use gpui_kit::{
    component::input::{Input, InputEvent, InputState},
    prelude::FluentBuilder,
    *,
};

use crate::{
    Goldesk,
    conversation::{copy_button, markdown},
    style::*,
    summary::Tab,
};

enum Detail {
    Diff(Arc<Preview>),
    File(String, String),
}

#[derive(Clone)]
enum Confirm {
    Discard(Arc<Preview>),
    Commit(Arc<Status>, String),
}

enum Job {
    Changes,
    Files,
    Select(Arc<Status>, Change),
    Read(String),
    Apply(Arc<Preview>, FileAction),
    Commit(Arc<Status>, String),
}

enum Loaded {
    Changes(Arc<Status>),
    Files(Vec<String>),
    Detail(Detail),
    Updated(&'static str),
}

fn perform(cwd: &Path, job: Job) -> Result<Loaded, String> {
    match job {
        Job::Changes => git::status(cwd)
            .map(|s| Loaded::Changes(Arc::new(s)))
            .map_err(|e| e.to_string()),
        Job::Select(status, file) => status
            .preview(&file)
            .map(|s| Loaded::Detail(Detail::Diff(Arc::new(s))))
            .map_err(|e| e.to_string()),
        Job::Apply(preview, op) => preview
            .apply(op)
            .map(|_| Loaded::Updated("已更新工作区"))
            .map_err(|e| e.to_string()),
        Job::Commit(status, message) => status
            .commit(&message)
            .map(|_| Loaded::Updated("已提交暂存区的变更"))
            .map_err(|e| e.to_string()),
        Job::Read(name) => git::preview_file(cwd, &name)
            .map(|s| Loaded::Detail(Detail::File(name, s)))
            .map_err(|e| e.to_string()),
        Job::Files => Ok(Loaded::Files(crate::suggestions::project_files(cwd))),
    }
}

pub struct Review {
    cwd: PathBuf,
    files: Option<Vec<String>>,
    status: Option<Arc<Status>>,
    detail: Option<Detail>,
    query: Entity<InputState>,
    message: Entity<InputState>,
    confirm: Option<Confirm>,
    busy: bool,
    notice: Option<String>,
    limit: usize,
    scroll: ScrollHandle,
}

impl Review {
    pub fn pending_work(&self, cx: &App) -> bool {
        self.busy || self.confirm.is_some() || !self.message.read(cx).value().is_empty()
    }

    pub(crate) fn reload(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        if self.confirm.is_none() {
            let job = if self.files.is_some() {
                Job::Files
            } else {
                Job::Changes
            };
            self.run(job, w, cx);
        }
    }

    fn new(cwd: PathBuf, job: Job, w: &mut Window, cx: &mut Context<Self>) -> Self {
        let query = cx.new(|cx| InputState::new(w, cx).placeholder("按路径筛选"));
        let message = cx.new(|cx| InputState::new(w, cx).placeholder("提交说明"));
        cx.subscribe(&query, |this, _, _: &InputEvent, cx| {
            this.limit = 200;
            cx.notify();
        })
        .detach();
        let mut panel = Self {
            cwd,
            files: None,
            status: None,
            detail: None,
            query,
            message,
            confirm: None,
            busy: false,
            notice: None,
            limit: 200,
            scroll: ScrollHandle::new(),
        };
        panel.run(job, w, cx);
        panel
    }

    fn run(&mut self, job: Job, w: &mut Window, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        self.busy = true;
        self.confirm = None;
        self.notice = None;
        let cwd = self.cwd.clone();
        let message = if let Job::Commit(_, m) = &job {
            Some(m.clone())
        } else {
            None
        };
        if matches!(job, Job::Files | Job::Changes) {
            self.files = matches!(job, Job::Files).then(Vec::new);
            self.status = None;
            self.detail = None;
            self.limit = 200;
            self.query.update(cx, |s, cx| s.set_value("", w, cx));
        }
        let task = cx.background_spawn(async move { perform(&cwd, job) });
        cx.spawn_in(w, async move |this, cx| {
            let result = task.await;
            let _ = this.update_in(cx, |panel, w, cx| {
                panel.busy = false;
                match result {
                    Ok(Loaded::Changes(s)) => panel.status = Some(s),
                    Ok(Loaded::Files(files)) => panel.files = Some(files),
                    Ok(Loaded::Detail(d)) => {
                        panel.detail = Some(d);
                        panel.scroll = ScrollHandle::new();
                    }
                    Ok(Loaded::Updated(note)) => {
                        if let Some(message) = message
                            && panel.message.read(cx).value().trim() == message
                        {
                            panel.message.update(cx, |s, cx| s.set_value("", w, cx));
                        }
                        panel.run(Job::Changes, w, cx);
                        panel.notice = Some(note.to_owned());
                    }
                    Err(e) => panel.notice = Some(e),
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn changes(&self, status: &Arc<Status>, p: Palette, cx: &mut Context<Self>) -> Div {
        let query = self.query.read(cx).value().to_lowercase();
        let mut list = col()
            .id("changes")
            .w_full()
            .flex_1()
            .overflow_y_scroll()
            .pb_2()
            .px_2();
        let mut count = 0;
        for staged in [false, true] {
            let mut rows = vec![];
            let mut size = 0;
            for (i, c) in status
                .changes
                .iter()
                .enumerate()
                .filter(|(_, c)| c.staged == staged && c.path.to_lowercase().contains(&query))
            {
                size += 1;
                count += 1;
                if count > self.limit {
                    continue;
                }
                let st = status.clone();
                let file = c.clone();
                let color = match c.kind {
                    'A' | '?' => p.good,
                    'D' | 'U' => p.bad,
                    _ => p.warn,
                };
                rows.push(
                    control(("change", i), p)
                        .w_full()
                        .child(div().w(px(14.)).text_color(color).child(c.kind.to_string()))
                        .child(div().flex_1().truncate().child(c.path.clone()))
                        .when(
                            matches!(self.detail,Some(Detail::Diff(ref d)) if d.file==*c),
                            |el| el.bg(p.selected),
                        )
                        .on_click(cx.listener(move |this, _, w, cx| {
                            this.run(Job::Select(st.clone(), file.clone()), w, cx)
                        })),
                );
            }
            if size > 0 {
                list = list
                    .child(
                        div()
                            .text_color(p.muted)
                            .px_2()
                            .py_1()
                            .text_size(px(12.))
                            .child(format!(
                                "{}  {size}",
                                if staged { "已暂存" } else { "工作区" }
                            )),
                    )
                    .children(rows);
            }
        }
        if count == 0 {
            list = list.child(div().p_3().text_color(p.muted).child(if query.is_empty() {
                "工作区干净"
            } else {
                "没有匹配的文件"
            }));
        }
        let mut area = col()
            .flex_1()
            .child(
                row()
                    .px_4()
                    .gap_2()
                    .text_color(p.muted)
                    .child(icon("git-branch", 14.))
                    .child(div().truncate().child(status.branch.clone()))
                    .child(div().flex_1())
                    .child(format!("{} 项变更", status.changes.len())),
            )
            .child(list.when(count > self.limit, |el| el.child(self.more(p, cx))));
        if status.is_detached() {
            area = area.child(
                div()
                    .id("detached-commit-hint")
                    .flex_shrink_0()
                    .px_3()
                    .py_2()
                    .text_color(p.muted)
                    .child("当前工作树未关联分支。请先在「摘要 → … → 创建分支」中创建本地分支，再提交。")
                    .test_support(),
            );
        } else if status.can_commit() {
            let st = status.clone();
            area = area.child(
                row()
                    .p_2()
                    .gap_2()
                    .child(div().flex_1().min_w_0().child(Input::new(&self.message)))
                    .child(primary("commit", "提交", p).on_click(cx.listener(
                        move |this, _, _, cx| {
                            let msg = this.message.read(cx).value().trim().to_owned();
                            if msg.is_empty() {
                                this.notice = Some("请先填写提交说明".into())
                            } else {
                                this.confirm = Some(Confirm::Commit(st.clone(), msg));
                            }
                            cx.notify();
                        },
                    ))),
            );
        }
        area
    }

    fn more(&self, p: Palette, cx: &mut Context<Self>) -> Stateful<Div> {
        control("more-files", p)
            .child("加载更多")
            .on_click(cx.listener(|this, _, _, cx| {
                this.limit += 200;
                cx.notify();
            }))
    }

    fn files(&self, files: &[String], p: Palette, cx: &mut Context<Self>) -> Stateful<Div> {
        let query = self.query.read(cx).value().to_lowercase();
        let mut list = col().id("files").flex_1().overflow_y_scroll().px_2().pb_2();
        let mut count = 0;
        for (i, path) in files
            .iter()
            .enumerate()
            .filter(|(_, s)| s.to_lowercase().contains(&query))
        {
            count += 1;
            if count > self.limit {
                list = list.child(self.more(p, cx));
                break;
            }
            let name = path.clone();
            list = list.child(
                control(("file", i), p)
                    .child(icon("file", 14.).text_color(p.muted))
                    .child(div().truncate().child(path.clone()))
                    .when(
                        matches!(self.detail,Some(Detail::File(ref file,_)) if file==path),
                        |el| el.bg(p.selected),
                    )
                    .on_click(
                        cx.listener(move |this, _, w, cx| this.run(Job::Read(name.clone()), w, cx)),
                    ),
            );
        }
        if count == 0 && !self.busy {
            list = list.child(div().p_3().text_color(p.muted).child("没有匹配的文件"));
        }
        if files.len() == crate::suggestions::FILE_LIMIT {
            list = list.child(
                div()
                    .p_2()
                    .text_color(p.muted)
                    .child("仅列出前 20,000 个文件"),
            );
        }
        list
    }

    fn detail(&self, d: &Detail, p: Palette, cx: &mut Context<Self>) -> Div {
        let (path, text) = match d {
            Detail::File(f, s) => (f, s),
            Detail::Diff(d) => (&d.file.path, &d.diff),
        };
        let mut head = row()
            .w_full()
            .gap_1()
            .px_2()
            .py_1()
            .border_t_1()
            .border_color(p.line)
            .child(div().min_w_0().flex_1().truncate().child(path.clone()))
            .child(copy_button("copy-file", text.clone(), p));
        if let Detail::Diff(d) = d
            && d.file.kind != 'U'
        {
            let staged = d.file.staged;
            if !staged && matches!(d.file.kind, 'M' | 'D') {
                let preview = d.clone();
                head = head.child(
                    control("restore", p)
                        .text_color(p.bad)
                        .child("丢弃")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.confirm = Some(Confirm::Discard(preview.clone()));
                            cx.notify();
                        })),
                );
            }
            let preview = d.clone();
            head = head.child(
                control("stage", p)
                    .child(if staged { "取消暂存" } else { "暂存" })
                    .text_color(p.accent)
                    .on_click(cx.listener(move |this, _, w, cx| {
                        this.run(
                            Job::Apply(
                                preview.clone(),
                                if staged {
                                    FileAction::Unstage
                                } else {
                                    FileAction::Stage
                                },
                            ),
                            w,
                            cx,
                        )
                    })),
            );
        }
        head = head.child(
            button("close-preview", "x", "收起预览", p).on_click(cx.listener(|this, _, _, cx| {
                this.detail = None;
                this.confirm = None;
                cx.notify();
            })),
        );
        let mut body = col()
            .id("preview")
            .flex_1()
            .overflow_y_scroll()
            .track_scroll(&self.scroll)
            .pb_3();
        match d {
            Detail::Diff(_) => {
                let mut diff = col()
                    .flex_shrink_0()
                    .font_family(mono())
                    .text_size(px(12.))
                    .line_height(px(19.));
                if text.is_empty() {
                    diff = diff.child(div().p_3().child("没有可显示的文本差异"));
                }
                for (i, line) in text.lines().enumerate() {
                    if i >= 600 {
                        diff = diff.child(div().p_3().child("仅显示前 600 行，复制可获取完整差异"));
                        break;
                    }
                    let color = match line.as_bytes().first() {
                        Some(b'+') => p.good,
                        Some(b'-') => p.bad,
                        Some(b'@') => p.accent,
                        _ => p.muted,
                    };
                    diff = diff.child(
                        div()
                            .px_3()
                            .when(color != p.muted, |el| el.bg(color.opacity(0.10)))
                            .text_color(color)
                            .child(if line.is_empty() {
                                " ".into()
                            } else {
                                line.chars().take(1200).collect::<String>()
                            }),
                    );
                }
                body = body.child(diff);
            }
            Detail::File(_, _) => {
                let slice = &text[..text.floor_char_boundary(text.len().min(48 * 1024))];
                body = body.child(div().px_2().flex_shrink_0().child(markdown(
                    format!("preview-{path}").into(),
                    fenced(path, slice),
                    p,
                )));
                if slice.len() < text.len() {
                    body = body.child(
                        div()
                            .px_3()
                            .text_color(p.muted)
                            .child("仅显示前 48 KiB，复制可获取全文"),
                    );
                }
            }
        }
        col().h(relative(0.55)).child(head).child(body)
    }

    fn confirm_bar(&self, action: &Confirm, p: Palette, cx: &mut Context<Self>) -> Div {
        let label = match action {
            Confirm::Commit(st, msg) => format!(
                "提交 {} 上已暂存的全部 {} 项变更？\n{msg}",
                st.branch,
                st.changes.iter().filter(|c| c.staged).count()
            ),
            Confirm::Discard(d) => {
                format!("丢弃 {} 的全部未暂存更改？此操作无法撤销。", d.file.path)
            }
        };
        col()
            .mx_2()
            .mb_2()
            .p_3()
            .rounded_lg()
            .bg(p.warn.opacity(0.12))
            .gap_2()
            .child(
                div()
                    .id("confirm-text")
                    .max_h(px(95.))
                    .overflow_y_scroll()
                    .child(label),
            )
            .child(
                row()
                    .justify_end()
                    .gap_2()
                    .child(
                        control("cancel-action", p)
                            .child("取消")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.confirm = None;
                                cx.notify();
                            })),
                    )
                    .child(primary("confirm-action", "确认", p).on_click(cx.listener(
                        |this, _, w, cx| {
                            if let Some(action) = this.confirm.take() {
                                this.run(
                                    match action {
                                        Confirm::Discard(d) => Job::Apply(d, FileAction::Discard),
                                        Confirm::Commit(s, m) => Job::Commit(s, m),
                                    },
                                    w,
                                    cx,
                                );
                            }
                        },
                    ))),
            )
    }
}

impl Render for Review {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = Palette::get(cx);
        let mut area = col()
            .size_full()
            .text_size(px(13.))
            .line_height(px(20.))
            .child(
                row()
                    .gap_1()
                    .px_2()
                    .pb_2()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(Input::new(&self.query).cleanable(true)),
                    )
                    .child(
                        button("refresh-review", "refresh-cw", "刷新", p)
                            .on_click(cx.listener(|this, _, w, cx| this.reload(w, cx))),
                    ),
            );
        if self.busy {
            area = area.child(div().px_4().text_color(p.muted).child("正在读取项目…"));
        }
        if let Some(note) = &self.notice {
            area = area.child(div().px_4().py_2().text_color(p.muted).child(note.clone()));
        }
        if let Some(status) = &self.status {
            area = area.child(self.changes(status, p, cx));
        }
        if let Some(files) = &self.files {
            area = area.child(self.files(files, p, cx));
        }
        if let Some(d) = &self.detail {
            area = area.child(self.detail(d, p, cx));
        }
        if let Some(action) = &self.confirm {
            area = area.child(self.confirm_bar(action, p, cx));
        }
        area
    }
}

fn fenced(path: &str, text: &str) -> String {
    let lang = Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .filter(|s| s.chars().all(|c| c.is_ascii_alphanumeric()))
        .unwrap_or("");
    let size = text
        .split(|c| c != '~')
        .map(str::len)
        .max()
        .unwrap_or(0)
        .max(2)
        + 1;
    let fence = "~".repeat(size);
    format!("{fence}{lang}\n{text}\n{fence}\n")
}

impl Goldesk {
    pub fn toggle_review(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        self.review_drag = None;
        let compact = self.work_width(w) < px(890.);
        self.close_git_menu(cx);
        let Some(chat) = self.active.as_ref().and_then(|id| self.chats.get_mut(id)) else {
            return;
        };
        chat.show_review = !chat.show_review || (chat.summary.automatic && compact);
        chat.summary.automatic = false;
        if chat.show_review {
            let tab = chat.summary.tab;
            self.show_tab(tab, w, cx);
        } else {
            chat.input.update(cx, |s, cx| s.focus(w, cx));
        }
        cx.notify();
    }

    pub(crate) fn show_tab(&mut self, tab: Tab, w: &mut Window, cx: &mut Context<Self>) {
        self.close_git_menu(cx);
        let Some(id) = self.active.clone() else {
            return;
        };
        if matches!(tab, Tab::Review | Tab::Files) && self.git_writing(self.chats[&id].handle.cwd())
        {
            self.notice = Some("请等待当前 Git 操作完成。".to_owned());
            cx.notify();
            return;
        }
        let Some(chat) = self.chats.get_mut(&id) else {
            return;
        };
        let mut tab = tab;
        if matches!(tab, Tab::Review | Tab::Files)
            && let Some(review) = &chat.review
        {
            let panel = review.read(cx);
            if panel.busy || panel.confirm.is_some() {
                tab = if panel.files.is_some() {
                    Tab::Files
                } else {
                    Tab::Review
                };
            }
        }
        self.menu = None;
        chat.summary.tab = tab;
        chat.summary.automatic = false;
        chat.show_review = true;
        w.focus(&self.focus, cx);
        if matches!(tab, Tab::Review | Tab::Files) {
            let job = if tab == Tab::Review {
                Job::Changes
            } else {
                Job::Files
            };
            if let Some(review) = &chat.review {
                review.update(cx, |r, cx| {
                    if r.confirm.is_none() {
                        r.run(job, w, cx)
                    }
                });
            } else {
                let cwd = chat.handle.cwd().to_owned();
                chat.review = Some(cx.new(|cx| Review::new(cwd, job, w, cx)));
            }
        } else if tab == Tab::Summary {
            self.load_summary(&id, cx);
        }
        cx.notify();
    }

    pub(crate) fn start_commit(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        self.show_tab(Tab::Review, w, cx);
        if let Some(chat) = self.chat()
            && chat.summary.tab == Tab::Review
            && !matches!(&chat.trees, Some(Ok(trees)) if trees.is_detached())
            && let Some(review) = &chat.review
        {
            review.update(cx, |panel, cx| {
                if panel.confirm.is_none() {
                    panel.notice =
                        Some("请在仓库根目录暂存要提交的文件，填写提交说明后确认。".into());
                    cx.notify();
                }
            });
        }
    }

    pub fn work_area(&self, w: &Window, p: Palette, cx: &mut Context<Self>) -> Div {
        let mut area = row().flex_1().min_h_0().items_stretch();
        let available = self.work_width(w);
        let compact = available < px(890.);
        let review = self
            .chat()
            .filter(|c| c.show_review && !(compact && c.summary.automatic));
        if !compact || review.is_none() {
            area = area.child(self.body(w, p, cx));
        }
        if let Some(chat) = review {
            if !compact {
                area = area.child(self.review_splitter(cx));
            }
            area = area.child(
                col()
                    .id("review-pane")
                    .overflow_hidden()
                    .when(compact, |el| el.flex_1())
                    .when(!compact, |el| {
                        el.flex_shrink_0().w(self.review_width(available))
                    })
                    .child(self.side_panel(chat, p, cx))
                    .test_support(),
            );
        }
        area
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn fence_cannot_end_in_code() {
        let value = super::fenced("file.rs", "~~~\n[foo](http://example.com)\n~~~");
        assert!(value.starts_with("~~~~rs\n"));
        assert!(value.ends_with("\n~~~~\n"));
    }
}
