//! 仅预览格式明确的最终答复。完整回复仍交给 ReAct 解析器验证并补齐尾部。

use crate::types::LlmAction;

#[derive(Default)]
enum State {
    #[default]
    Start,
    Thought,
    Body,
    Buffered,
}

#[derive(Default)]
pub(super) struct AnswerStream {
    state: State,
    pending: String,
    sent: String,
}

impl AnswerStream {
    pub fn sent(&self) -> &str {
        &self.sent
    }

    pub fn matches_final(&self, actions: &[LlmAction]) -> bool {
        // 解析器把同一条回复中的记忆建议移到最终答复之前，仍需走正常审批。
        let Some((LlmAction::Final { summary }, before)) = actions.split_last() else {
            return false;
        };
        summary.starts_with(&self.sent)
            && before.iter().all(|a| matches!(a, LlmAction::Memory { .. }))
    }

    pub fn push(&mut self, delta: &str) -> Option<String> {
        if matches!(self.state, State::Buffered) {
            return None;
        }
        self.pending.push_str(delta);
        loop {
            match self.state {
                State::Start => {
                    let text = self.pending.trim_start();
                    if let Some(body) = text.strip_prefix("<final>") {
                        self.pending = body.to_owned();
                        self.state = State::Body;
                    } else if let Some(body) = text.strip_prefix("<thought>") {
                        self.pending = body.to_owned();
                        self.state = State::Thought;
                    } else {
                        if !"<final>".starts_with(text) && !"<thought>".starts_with(text) {
                            self.state = State::Buffered;
                            self.pending.clear();
                        }
                        return None;
                    }
                }
                State::Thought => {
                    const END: &str = "</thought>";
                    if let Some((_, rest)) = self.pending.split_once(END) {
                        self.pending = rest.to_owned();
                        self.state = State::Start;
                    } else {
                        // 只保留识别跨分片闭合标签需要的尾部。
                        let start = self.pending.len().saturating_sub(END.len());
                        self.pending
                            .drain(..self.pending.floor_char_boundary(start));
                        return None;
                    }
                }
                State::Body => {
                    // '<' 可能是跨分片的控制标签或代码。在完整解析前不猜测。
                    if let Some(i) = self.pending.find('<') {
                        self.pending.truncate(i);
                        self.state = State::Buffered;
                    }
                    let body = if self.sent.is_empty() {
                        self.pending.trim_start()
                    } else {
                        &self.pending
                    };
                    let chunk = body.trim_end().to_owned();
                    self.pending = body[chunk.len()..].to_owned();
                    if chunk.is_empty() {
                        return None;
                    }
                    self.sent.push_str(&chunk);
                    return Some(chunk);
                }
                State::Buffered => return None,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::AnswerStream;

    #[test]
    fn split_tags_and_thoughts_never_reach_the_editor() {
        let mut stream = AnswerStream::default();
        let raw = " \n<thought>隐藏 <final>not public</final> 分片</thought>\n<final>\n你好 world\n</final>";
        let shown = raw
            .chars()
            .filter_map(|c| stream.push(&c.to_string()))
            .collect::<String>();
        assert_eq!(shown, "你好 world");
        assert_eq!(stream.sent(), shown);
    }

    #[test]
    fn tool_payloads_and_embedded_tags_wait_for_full_parsing() {
        let mut stream = AnswerStream::default();
        assert!(
            stream
                .push("<tool>write</tool><content><final>example</final>")
                .is_none()
        );
        let mut body = AnswerStream::default();
        assert_eq!(body.push("<final>  a < b").as_deref(), Some("a"));
        assert!(body.push("</final>").is_none());
        assert_eq!(body.sent(), "a");
    }
}
