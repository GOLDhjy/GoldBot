//! 主导航的技能库。只允许编辑项目目录中的技能，其他来源按会话快照展示。
use goldbot_core::ManagedSkill;
use gpui_kit::{
    component::input::{Input, InputEvent, InputState, Textarea},
    prelude::FluentBuilder,
    *,
};

use super::{Goldesk, Settings, hint, project::Job};
use crate::style::*;

pub(super) struct Library {
    pub(super) search: Entity<InputState>,
    view: View,
    show_all: bool,
}

enum View {
    Browse,
    Detail(Skill),
    Edit(Option<usize>),
}

#[derive(Clone)]
struct Skill {
    name: String,
    description: String,
    source: Source,
}

#[derive(Clone, Copy)]
enum Source {
    Project { index: usize, enabled: bool },
    Session { command: bool },
    Template(&'static str),
}

// 内置模板只填充编辑器。用户保存前不下载、不写文件、不改变会话可用的技能。
const TEMPLATES: &[(&str, &str, &str)] = &[
    (
        "review-changes",
        "按风险审查当前变更，指出文件、行号和复现步骤",
        "阅读工作区差异，优先寻找行为回归、数据丢失和遗漏的边界条件。按严重程度列出文件位置、触发条件和最小修复建议。只做审查，不修改文件。",
    ),
    (
        "test-plan",
        "根据代码变更梳理回归范围和验收用例",
        "先阅读变更及相关测试。列出受影响的用户流程、失败路径和边界值，为每项提供最短复现步骤和预期结果。区分已验证结果和待验证的建议。",
    ),
    (
        "project-guide",
        "为新成员整理项目结构与本地运行指南",
        "检查项目文档、依赖清单与入口。说明主要模块的调用关系，给出有出处的构建和测试方式，并标出需要本机配置的环节。不要复述凭据内容。",
    ),
    (
        "release-notes",
        "将近期提交整理成面向用户的版本说明",
        "阅读指定版本范围内的提交，按新增、修复和兼容性变化整理。描述用户能感知的变化，标明迁移步骤，省略内部重构。没有明确范围时先询问。",
    ),
];

impl Library {
    pub(super) fn new(w: &mut Window, cx: &mut Context<Goldesk>) -> Self {
        let search = cx.new(|cx| InputState::new(w, cx).placeholder("搜索技能"));
        cx.subscribe(&search, |_, _, _: &InputEvent, cx| cx.notify())
            .detach();
        Self {
            search,
            view: View::Browse,
            show_all: false,
        }
    }

    pub(super) fn reset(&mut self) {
        self.view = View::Browse;
    }

    pub(super) fn browsing(&self) -> bool {
        matches!(self.view, View::Browse)
    }
}

impl Skill {
    fn matches(&self, query: &str) -> bool {
        query.is_empty()
            || self.name.to_lowercase().contains(query)
            || self.description.to_lowercase().contains(query)
    }

    fn group(&self) -> &'static str {
        match self.source {
            Source::Project { enabled: true, .. } => "项目技能",
            Source::Session { .. } => "已安装",
            Source::Project { enabled: false, .. } => "已停用",
            Source::Template(_) => "推荐模板",
        }
    }

    fn badge(&self, p: Palette) -> Div {
        let name = self.name.to_ascii_lowercase();
        let (glyph, tint) = if name.contains("pdf") {
            ("file-text", p.bad)
        } else if name.contains("sheet") || name.contains("xlsx") {
            ("table-2", p.good)
        } else if name.contains("ppt") || name.contains("slide") || name.contains("presentation") {
            ("presentation", Hsla::from(rgb(0xea7527)))
        } else if name.contains("doc") || name.contains("word") {
            ("file-type", p.accent)
        } else if name.contains("figma") || name.contains("design") {
            ("pen-tool", Hsla::from(rgb(0x9962e5)))
        } else if name.contains("playwright") || name.contains("browser") {
            ("globe", p.good)
        } else if name.contains("image") || name.contains("screenshot") {
            ("image", Hsla::from(rgb(0x0aa7b5)))
        } else if name.contains("video") || name.contains("audio") {
            ("clapperboard", p.bad)
        } else if name.contains("deploy") || name.contains("cloud") {
            ("cloud", p.accent)
        } else if name.contains("review") || name.contains("security") {
            ("shield-check", p.good)
        } else if name.contains("git") || name.starts_with("gh-") {
            ("git-pull-request", p.text)
        } else if name.contains("archive") {
            ("archive", p.warn)
        } else if name.contains("explore") {
            ("compass", p.good)
        } else if name.contains("propose") || name.contains("notes") {
            ("notebook-pen", Hsla::from(rgb(0x9962e5)))
        } else if name.contains("test") {
            ("flask-conical", p.good)
        } else if name.contains("spec") || name.contains("guide") {
            ("book-open", p.accent)
        } else {
            ("blocks", p.muted)
        };
        row()
            .size(px(30.))
            .flex_shrink_0()
            .justify_center()
            .rounded(px(8.))
            .bg(tint.opacity(0.10))
            .text_color(tint)
            .child(icon(glyph, 17.))
    }

    fn tile(&self, i: usize, p: Palette, cx: &mut Context<Goldesk>) -> Div {
        let skill = self.clone();
        let mut tile = row()
            .flex_1()
            .rounded(px(15.))
            .border_1()
            .border_color(p.line.opacity(0.75))
            .pr(px(6.))
            .when(
                matches!(self.source, Source::Project { enabled: false, .. }),
                |el| el.bg(p.rail),
            )
            .child(
                control(("skill", i), p)
                    .h(px(68.))
                    .px_3()
                    .flex_1()
                    .min_w_0()
                    .rounded(px(14.))
                    .gap_3()
                    .child(self.badge(p))
                    .child(
                        col()
                            .flex_1()
                            .gap(px(1.))
                            .line_height(px(20.))
                            .child(
                                div()
                                    .text_size(px(14.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .truncate()
                                    .child(self.name.clone()),
                            )
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .text_color(p.muted)
                                    .truncate()
                                    .child(self.description.clone()),
                            ),
                    )
                    .child(
                        icon(
                            match self.source {
                                Source::Project { .. } => "square-pen",
                                Source::Session { .. } => "chevron-right",
                                Source::Template(_) => "plus",
                            },
                            15.,
                        )
                        .text_color(p.muted),
                    )
                    .on_click(cx.listener(move |this, _, w, cx| match skill.source {
                        Source::Project { index, .. } => this.edit_skill(Some(index), w, cx),
                        Source::Template(body) => {
                            this.edit_skill(None, w, cx);
                            if let Some(s) = &mut this.settings
                                && !s.busy
                            {
                                s.name.update(cx, |input, cx| {
                                    input.set_value(skill.name.clone(), w, cx)
                                });
                                s.value.update(cx, |input, cx| {
                                    input.set_value(skill.description.clone(), w, cx)
                                });
                                s.body.update(cx, |input, cx| {
                                    input.set_value(body, w, cx);
                                    input.focus(w, cx);
                                });
                            }
                        }
                        Source::Session { .. } => {
                            if let Some(s) = &mut this.settings
                                && !s.busy
                                && let Some(library) = &mut s.library
                            {
                                library.view = View::Detail(skill.clone());
                                w.focus(&this.focus, cx);
                                cx.notify();
                            }
                        }
                    }))
                    .test_support(),
            );
        if let Source::Project { index, enabled } = self.source {
            let (glyph, title) = if enabled {
                ("toggle-right", "停用项目技能")
            } else {
                ("toggle-left", "启用项目技能")
            };
            tile = tile.child(
                button(("toggle-skill", index), glyph, title, p)
                    .text_color(if enabled { p.accent } else { p.muted })
                    .on_click(cx.listener(move |this, _, w, cx| {
                        if let Some(skill) = this
                            .settings
                            .as_ref()
                            .and_then(|s| s.skills.get(index))
                            .cloned()
                        {
                            this.project_job(Job::Toggle(skill), w, cx);
                        }
                    }))
                    .test_support(),
            );
        }
        tile
    }
}

impl Goldesk {
    pub fn editing_skill(&self) -> bool {
        self.settings
            .as_ref()
            .and_then(|s| s.library.as_ref())
            .is_some_and(|l| matches!(l.view, View::Edit(_)))
    }

    pub fn showing_plugins(&self) -> bool {
        self.settings.as_ref().is_some_and(Settings::is_plugins)
    }

    pub fn cancel_skill_view(&mut self, w: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some(s) = &mut self.settings else {
            return false;
        };
        if s.busy || s.library.as_ref().is_none_or(Library::browsing) {
            return false;
        }
        s.clear(w, cx);
        s.notice = None;
        w.focus(&self.focus, cx);
        cx.notify();
        true
    }

    pub(super) fn edit_skill(
        &mut self,
        index: Option<usize>,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(s) = &mut self.settings else { return };
        if s.busy {
            return;
        }
        s.clear(w, cx);
        let Some(library) = &mut s.library else {
            return;
        };
        s.notice = None;
        if let Some(i) = index {
            let Some(skill) = s.skills.get(i) else { return };
            s.name
                .update(cx, |input, cx| input.set_value(skill.name.clone(), w, cx));
            s.body.update(cx, |input, cx| {
                input.set_value(skill.source.clone(), w, cx);
                input.focus(w, cx);
            });
        } else {
            s.name.update(cx, |input, cx| input.focus(w, cx));
        }
        library.view = View::Edit(index);
        cx.notify();
    }

    fn save_skill(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        let Some(s) = &mut self.settings else { return };
        let Some(View::Edit(index)) = s.library.as_ref().map(|lib| &lib.view) else {
            return;
        };
        let old = index.map(|i| s.skills[i].clone());
        let name = s.name.read(cx).value().trim().to_owned();
        let mut source = s.body.read(cx).value().to_string();
        if old.is_none() {
            let description = s
                .value
                .read(cx)
                .value()
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ");
            if description.is_empty() {
                s.notice = Some("请补充技能用途。".into());
                cx.notify();
                return;
            }
            source = format!("---\nname: {name}\ndescription: {description}\n---\n\n{source}\n");
        }
        self.project_job(Job::Write(name, old, source), w, cx);
    }

    fn library_items(&self, project: &[ManagedSkill], query: &str) -> Vec<Skill> {
        let Some(chat) = self.chat() else {
            return vec![];
        };
        let snapshot = chat.handle.snapshot();
        let mut skills = vec![];
        for (i, item) in project.iter().enumerate() {
            skills.push(Skill {
                name: item.name.clone(),
                description: if item.description.is_empty() {
                    "项目技能".into()
                } else {
                    item.description.clone()
                },
                source: Source::Project {
                    index: i,
                    enabled: item.enabled,
                },
            });
        }
        for name in snapshot.skills {
            if project.iter().any(|s| s.name == name) {
                continue;
            }
            let cmd = snapshot
                .commands
                .iter()
                .find(|c| c.is_skill() && c.name == name);
            let description = cmd
                .map(|c| c.description.clone())
                .filter(|v| !v.is_empty())
                .unwrap_or_else(|| "当前会话可用".to_string());
            skills.push(Skill {
                name,
                description,
                source: Source::Session {
                    command: cmd.is_some(),
                },
            });
        }
        for &(name, description, body) in TEMPLATES {
            if !skills.iter().any(|s| s.name.eq_ignore_ascii_case(name)) {
                skills.push(Skill {
                    name: name.into(),
                    description: description.into(),
                    source: Source::Template(body),
                });
            }
        }
        skills.retain(|skill| skill.matches(query));
        skills
    }

    pub(super) fn skill_count(&self, s: &Settings) -> usize {
        let Some(chat) = self.chat() else { return 0 };
        // 同名项优先展示项目版本。推荐模板未安装，搜索条件也不影响标签数量。
        s.skills.len()
            + chat
                .handle
                .snapshot()
                .skills
                .iter()
                .filter(|name| !s.skills.iter().any(|skill| &skill.name == *name))
                .count()
    }

    fn skill_grid(
        &self,
        s: &Settings,
        library: &Library,
        columns: usize,
        project: &str,
        p: Palette,
        cx: &mut Context<Self>,
    ) -> Div {
        let mut content = col().gap_3();
        let filter = library.search.read(cx).value().trim().to_lowercase();
        let items = self.library_items(&s.skills, &filter);

        content = content.child(
            row()
                .gap_2()
                .text_color(p.muted)
                .text_size(px(13.))
                .child(div().flex_1().min_w_0().child(format!(
                    "为 {project} 扩展能力。在消息开头输入 $ 选择技能。"
                )))
                .child(
                    button("refresh-skills", "refresh-cw", "重新读取项目技能", p)
                        .on_click(cx.listener(|this, _, w, cx| this.project_job(Job::Load, w, cx)))
                        .test_support(),
                ),
        );
        if s.busy {
            content = content.child(hint("正在读取技能…", p));
        } else if items.is_empty() {
            content = content.child(
                col()
                    .id("no-skills")
                    .items_center()
                    .gap_2()
                    .mt_8()
                    .text_color(p.muted)
                    .child(icon(
                        if filter.is_empty() {
                            "blocks"
                        } else {
                            "search"
                        },
                        26.,
                    ))
                    .child(if filter.is_empty() {
                        "尚未安装技能，可从右上角的“添加”新建技能。"
                    } else {
                        "没有匹配的技能"
                    })
                    .test_support(),
            );
        }
        for section in ["项目技能", "已安装", "已停用", "推荐模板"] {
            let group: Vec<_> = items
                .iter()
                .enumerate()
                .filter(|(_, item)| item.group() == section)
                .collect();
            if group.is_empty() {
                continue;
            }
            let expandable = section == "已安装" && group.len() > 6 && filter.is_empty();
            let limit = if expandable && !library.show_all {
                6
            } else {
                group.len()
            };
            content = content.child(
                row()
                    .mt_4()
                    .gap_2()
                    .child(div().font_weight(FontWeight::SEMIBOLD).child(section))
                    .child(hint(group.len().to_string(), p))
                    .child(div().flex_1())
                    .when(expandable, |el| {
                        el.child(
                            control("all-skills", p)
                                .gap_1()
                                .text_size(px(12.))
                                .text_color(p.muted)
                                .child(if library.show_all {
                                    "收起"
                                } else {
                                    "显示全部"
                                })
                                .child(icon(
                                    if library.show_all {
                                        "chevron-up"
                                    } else {
                                        "chevron-down"
                                    },
                                    13.,
                                ))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    if let Some(library) =
                                        this.settings.as_mut().and_then(|s| s.library.as_mut())
                                    {
                                        library.show_all = !library.show_all;
                                        cx.notify();
                                    }
                                }))
                                .test_support(),
                        )
                    }),
            );
            for chunk in group[..limit].chunks(columns) {
                let mut line = row().gap(px(14.)).w_full();
                for &(i, item) in chunk {
                    line = line.child(item.tile(i, p, cx));
                }
                if chunk.len() < columns {
                    line = line.child(div().flex_1());
                }
                content = content.child(line);
            }
        }
        content
    }

    fn skill_details(&self, skill: &Skill, p: Palette, cx: &mut Context<Self>) -> Div {
        let content = col().gap_3();
        let mut info = content
            .child(
                row()
                    .gap_3()
                    .child(skill.badge(p))
                    .child(hint("当前会话可用", p)),
            )
            .child(div().line_height(px(24.)).child(skill.description.clone()));
        if matches!(skill.source, Source::Session { command: true }) {
            let cmd = format!("${} ", skill.name);
            let draft = self
                .chat()
                .is_some_and(|chat| !chat.input.read(cx).value().is_empty());
            info = info.child(
                row()
                    .gap_2()
                    .mt_4()
                    .child(
                        div()
                            .font_family(mono())
                            .text_size(px(13.))
                            .text_color(p.muted)
                            .truncate()
                            .flex_1()
                            .child(cmd.clone()),
                    )
                    .child(
                        primary(
                            "use-skill",
                            if draft {
                                "复制命令"
                            } else {
                                "在对话中使用"
                            },
                            p,
                        )
                        .on_click(cx.listener(move |this, _, w, cx| {
                            let Some(chat) = this.chat() else { return };
                            if draft || !chat.input.read(cx).value().is_empty() {
                                cx.write_to_clipboard(ClipboardItem::new_string(
                                    cmd.trim_end().to_string(),
                                ));
                                if let Some(s) = &mut this.settings {
                                    s.notice = Some("命令已复制，现有草稿已保留。".into());
                                }
                                cx.notify();
                            } else {
                                chat.input
                                    .update(cx, |input, cx| input.replace(cmd.clone(), w, cx));
                                this.hide_settings(w, cx);
                            }
                        }))
                        .test_support(),
                    ),
            );
        }
        info
    }
    fn skill_editor(s: &Settings, existing: bool, project: &str, p: Palette) -> Div {
        col()
            .gap_3()
            .child(hint(
                format!("保存到 {project} 主目录下的 .agents/skills，新建或重新打开会话后生效。"),
                p,
            ))
            .child(div().mt_2().child("名称"))
            .child(
                div()
                    .id("skill-name")
                    .child(Input::new(&s.name).disabled(existing))
                    .test_support(),
            )
            .when(!existing, |form| {
                form.child("描述").child(
                    div()
                        .id("skill-description")
                        .child(Input::new(&s.value))
                        .test_support(),
                )
            })
            .child(if existing { "SKILL.md" } else { "技能指令" })
            .child(
                div()
                    .id("skill-body")
                    .child(Textarea::new(&s.body))
                    .test_support(),
            )
    }

    pub fn skills_page(&self, s: &Settings, w: &Window, p: Palette, cx: &mut Context<Self>) -> Div {
        let library = s.library.as_ref().expect("技能页有独立的搜索和编辑状态");
        let available = w.viewport_size().width
            - px(if self.prefs.hide_sidebar {
                0.
            } else {
                SIDEBAR_WIDTH
            });
        let compact = w.viewport_size().height < px(660.);
        let mut content = col()
            .w_full()
            .max_w(px(768.))
            .flex_shrink_0()
            .pt(px(if compact { 12. } else { 35. }))
            .pb_8()
            .gap_3();
        let title = match &library.view {
            View::Browse => None,
            View::Detail(skill) => Some(skill.name.as_str()),
            View::Edit(None) => Some("新建技能"),
            View::Edit(Some(_)) => Some("编辑技能"),
        };
        if let Some(title) = title {
            content = content
                .child(
                    row().child(
                        control("cancel-skill", p)
                            .gap_1()
                            .h(px(26.))
                            .text_color(p.muted)
                            .text_size(px(13.))
                            .child(icon("arrow-left", 15.))
                            .child("返回")
                            .on_click(cx.listener(|this, _, w, cx| {
                                this.cancel_skill_view(w, cx);
                            }))
                            .test_support(),
                    ),
                )
                .child(
                    div()
                        .text_size(px(20.))
                        .line_height(px(28.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(title.to_owned()),
                );
        }
        if let Some(note) = &s.notice {
            content = content.child(
                div()
                    .rounded_lg()
                    .p_2()
                    .bg(p.accent.opacity(0.08))
                    .text_size(px(13.))
                    .child(note.clone()),
            );
        }
        let Some(chat) = self.chat() else {
            return col()
                .flex_1()
                .items_center()
                .justify_center()
                .gap_4()
                .child(icon("blocks", 34.).text_color(p.muted))
                .child("选择项目后即可查看和管理技能")
                .child(
                    primary("skill-open-project", "创建项目", p)
                        .on_click(cx.listener(|this, _, w, cx| this.pick_project(w, cx))),
                );
        };
        let project = self.prefs.project_name(chat.handle.cwd());
        content = content.child(match &library.view {
            View::Browse => self.skill_grid(
                s,
                library,
                if available >= px(730.) { 2 } else { 1 },
                &project,
                p,
                cx,
            ),
            View::Detail(skill) => self.skill_details(skill, p, cx),
            View::Edit(index) => Self::skill_editor(s, index.is_some(), &project, p),
        });
        let mut area = col().w_full().flex_1().child(
            col()
                .id(("skill-page", usize::from(!library.browsing())))
                .flex_1()
                .items_center()
                .overflow_y_scroll()
                .px_6()
                .child(content),
        );
        if matches!(library.view, View::Edit(_)) {
            area = area.child(
                row()
                    .flex_shrink_0()
                    .justify_center()
                    .px_6()
                    .py_3()
                    .border_t_1()
                    .border_color(p.line)
                    .child(
                        row()
                            .w_full()
                            .max_w(px(768.))
                            .gap_2()
                            .justify_end()
                            .child(control("exit-skill-editor", p).child("取消").on_click(
                                cx.listener(|this, _, w, cx| {
                                    this.cancel_skill_view(w, cx);
                                }),
                            ))
                            .child(
                                primary(
                                    "save-skill",
                                    if s.busy {
                                        "正在保存…"
                                    } else {
                                        "保存技能"
                                    },
                                    p,
                                )
                                .on_click(cx.listener(|this, _, w, cx| this.save_skill(w, cx)))
                                .test_support(),
                            ),
                    ),
            );
        }
        area
    }
}
