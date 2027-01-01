use gpui_kit::{ListOffset, ListState, px};
use serde::{Deserialize, Serialize};

use crate::timeline::{Line, Row, Timeline};

// 只记内容指纹，不保存对话副本。固定算法，避免随机哈希种子和枚举内存布局影响重启。
fn fingerprint(line: &Line) -> u64 {
    let (kind, text) = match line {
        Line::User(text) => (1, text.as_str()),
        Line::Assistant(text) => (2, text.as_str()),
        Line::Compaction(text) => (3, text.as_str()),
        Line::Note(text) => (4, text.as_str()),
        Line::Resource(text) => (5, text.as_str()),
        Line::Tools(steps) => (6, steps.first().map_or("", |s| s.call.id.as_str())),
        Line::Worker { title, .. } => (7, title.as_str()),
        Line::Picture(_) => (8, ""),
        Line::Error(_) => (9, ""),
    };
    text.bytes()
        .fold(kind, |h, b| (h ^ u64::from(b)).wrapping_mul(0x100000001b3))
}

#[derive(Deserialize, Serialize)]
pub(super) struct Anchor {
    line: usize,
    hash: u64,
    offset: f32,
}

impl Anchor {
    // 贴底是默认值，既无草稿又在末尾的会话无需任何内容文件。
    pub fn capture(history: &Timeline, scroll: &ListState) -> Option<Self> {
        if scroll.is_following_tail() {
            return None;
        }
        let top = scroll.logical_scroll_top();
        let line = match *history.rows.get(top.item_ix)? {
            Row::Line(i) | Row::Step(i) | Row::Process { start: i, .. } => i,
        };
        Some(Self {
            line,
            hash: fingerprint(history.lines.get(line)?),
            offset: top.offset_in_item.into(),
        })
    }

    pub fn locate(self, history: &Timeline) -> Option<ListOffset> {
        let matches = |line: &Line| fingerprint(line) == self.hash;
        let line = if history.lines.get(self.line).is_some_and(matches) {
            self.line
        } else {
            // 只有原行失配时，才在后台按最接近的同内容行重新定位。
            history
                .lines
                .iter()
                .enumerate()
                .filter(|(_, v)| matches(v))
                .map(|(i, _)| i)
                .min_by_key(|i| i.abs_diff(self.line))?
        };
        let exact = history.row_for_line(line);
        Some(ListOffset {
            item_ix: exact.or_else(|| history.collapsed_process(line))?,
            offset_in_item: px(if exact.is_some() {
                self.offset.clamp(0., 100_000.)
            } else {
                0.
            }),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_survives_insertions_and_folding_but_missing_content_follows_tail() {
        let mut history = Timeline::default();
        history.lines = vec![Line::User("前文".into()), Line::Assistant("目标".into())];
        history.rows = vec![Row::Line(0), Row::Line(1)];
        let anchor = || Anchor {
            line: 0,
            hash: fingerprint(&Line::Assistant("目标".into())),
            offset: 14.,
        };
        let found = anchor().locate(&history).unwrap();
        assert_eq!(found.item_ix, 1);
        assert_eq!(found.offset_in_item, px(14.));
        history.rows[1] = Row::Process {
            start: 1,
            end: 2,
            open: false,
        };
        assert_eq!(anchor().locate(&history).unwrap().offset_in_item, px(0.));
        history.lines.pop();
        assert!(anchor().locate(&history).is_none());
    }
}
