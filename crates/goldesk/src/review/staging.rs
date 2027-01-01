//! 同一快照内用行号区分工作区和已暂存的同名文件。
use std::{collections::BTreeSet, sync::Arc};

use goldbot_core::git::Status;
use gpui_kit::{component::tooltip::Tooltip, prelude::FluentBuilder, *};

use super::{Detail, Job, Review};
use crate::style::*;

#[derive(Default)]
pub(super) struct Selection {
    anchor: Option<usize>,
    rows: BTreeSet<usize>,
}

impl Selection {
    fn select(&mut self, group: &[usize], i: usize, toggle: bool, range: bool) {
        if !group.contains(&i) {
            *self = Self::default();
            return;
        }
        let anchor = self.anchor.filter(|id| group.contains(id));
        if !toggle || anchor.is_none() {
            self.rows.clear();
        }
        if range {
            let start = anchor.unwrap_or(i);
            self.rows.extend(
                group
                    .iter()
                    .copied()
                    .filter(|id| (start.min(i)..=start.max(i)).contains(id)),
            );
            self.anchor = Some(start);
        } else {
            if toggle && !self.rows.insert(i) {
                self.rows.remove(&i);
            }
            self.anchor = Some(i);
        }
    }

    fn targets(&self, group: &[usize]) -> Vec<usize> {
        group
            .iter()
            .copied()
            .filter(|i| self.rows.is_empty() || self.rows.contains(i))
            .collect()
    }
}

impl Review {
    pub(super) fn group_header(
        &self,
        status: &Arc<Status>,
        shown: &[usize],
        eligible: &[usize],
        partial: bool,
        p: Palette,
        cx: &mut Context<Self>,
    ) -> Div {
        let staged = status.changes[shown[0]].staged;
        let name = if staged { "已暂存" } else { "工作区" };
        let mut header = row()
            .px_2()
            .h(px(28.))
            .flex_shrink_0()
            .text_color(p.muted)
            .text_size(px(12.))
            .child(
                div()
                    .flex_1()
                    .truncate()
                    .child(format!("{name}  {}", shown.len())),
            );
        let targets = self.selection.targets(eligible);
        if targets.is_empty() || self.busy || self.confirm.is_some() {
            return header;
        }
        let (id, action) = if staged {
            ("unstage-group", "取消暂存")
        } else {
            ("stage-group", "暂存")
        };
        let label = if !self.selection.rows.is_empty() {
            format!("{action}所选 ({})", targets.len())
        } else if partial {
            format!("{action}可见项 ({})", targets.len())
        } else {
            format!("全部{action}")
        };
        let status = status.clone();
        header = header.child(
            control(id, p)
                .h(px(24.))
                .text_color(p.accent)
                .role(Role::Button)
                .aria_label(label.clone())
                .child(label)
                .tooltip(|w, cx| {
                    Tooltip::new("Ctrl 切换选择，Shift 连选同组文件，只处理可操作项").build(w, cx)
                })
                .on_click(cx.listener(move |this, _, w, cx| {
                    this.run(Job::Toggle(status.clone(), targets.clone()), w, cx);
                }))
                .test_support(),
        );
        header
    }

    pub(super) fn change_row(
        &self,
        status: &Arc<Status>,
        i: usize,
        group: Arc<[usize]>,
        p: Palette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let file = &status.changes[i];
        let color = match file.kind {
            'A' | '?' => p.good,
            'D' | 'U' => p.bad,
            _ => p.warn,
        };
        let selected = self.selection.rows.contains(&i);
        let preview = matches!(self.detail, Some(Detail::Diff(ref d)) if d.preview.file == *file);
        let mut item = control(("change", i), p)
            .group("change-row")
            .w_full()
            .tab_index(0)
            .focus(move |el| el.bg(p.selected).text_color(p.accent))
            .when(selected || preview, |el| el.bg(p.selected))
            .when(selected, |el| {
                el.child(icon("check", 14.).text_color(p.accent))
            })
            .child(
                div()
                    .w(px(14.))
                    .text_color(color)
                    .child(file.kind.to_string()),
            )
            .child(div().min_w_0().flex_1().truncate().child(file.path.clone()))
            .test_support();
        if self.busy || self.confirm.is_some() {
            return item;
        }
        if status.can_toggle(i) {
            let (symbol, label) = if file.staged {
                ("−", "取消暂存此文件")
            } else {
                ("+", "暂存此文件")
            };
            let st = status.clone();
            item = item.child(
                control(("toggle-file", i), p)
                    .size(px(24.))
                    .px_0()
                    .justify_center()
                    .text_size(px(17.))
                    .text_color(p.accent)
                    .invisible()
                    .group_hover("change-row", |el| el.visible())
                    .role(Role::Button)
                    .aria_label(label)
                    .child(symbol)
                    .tooltip(move |w, cx| Tooltip::new(label).build(w, cx))
                    .on_click(cx.listener(move |this, _, w, cx| {
                        cx.stop_propagation();
                        this.run(Job::Toggle(st.clone(), vec![i]), w, cx);
                    }))
                    .test_support(),
            );
        } else {
            item = item.child(div().text_size(px(11.)).text_color(p.muted).child(
                if file.kind == 'U' {
                    "冲突"
                } else {
                    "单独处理"
                },
            ));
        }
        let st = status.clone();
        item.on_click(cx.listener(move |this, ev: &ClickEvent, w, cx| {
            let m = ev.modifiers();
            let toggle = m.control || m.platform;
            if (toggle || m.shift) && !st.can_toggle(i) {
                return;
            }
            // 从已打开的单文件预览开始 Ctrl 多选时，保留原先高亮的同组行。
            if toggle
                && let Some(anchor) = this.selection.anchor
                && group.contains(&anchor)
                && matches!(&this.detail, Some(Detail::Diff(d)) if d.preview.file == st.changes[anchor])
            {
                this.selection.rows.insert(anchor);
            }
            this.selection.select(&group, i, toggle, m.shift);
            if toggle || m.shift {
                this.detail = None;
                cx.notify();
            } else {
                this.run(Job::Select(st.clone(), st.changes[i].clone()), w, cx);
            }
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::Selection;

    #[test]
    fn range_skips_hidden_rows_and_other_group_even_with_interleaved_indices() {
        let mut s = Selection::default();
        let shown = [1, 3, 7, 8];
        s.select(&shown, 7, false, false);
        assert_eq!(s.targets(&shown), shown);
        s.select(&shown, 1, false, true);
        assert_eq!(s.targets(&shown), [1, 3, 7]);
        s.select(&shown, 3, true, false);
        assert_eq!(s.targets(&shown), [1, 7]);
        assert_eq!(s.targets(&[3, 7]), [7]);
        assert!(s.targets(&[0, 2]).is_empty());
        s.select(&[0, 2], 2, true, false);
        assert_eq!(s.targets(&[0, 2]), [2]);
        s.select(&[0, 2], 2, true, false);
        assert_eq!(s.targets(&[0, 2]), [0, 2]);
    }
}
