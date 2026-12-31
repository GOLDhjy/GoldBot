//! 项目记忆只记录可校验的消息位置。轮次和用户消息序号从零开始，独立于展示标题和工具行。
use std::sync::LazyLock;

use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::{HistoryEvent, Turn, TurnStatus, paths::sha256_hex};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryMessage {
    User(usize),
    Final,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemorySource {
    pub session_id: String,
    pub turn: usize,
    pub message: MemoryMessage,
    digest: String,
}

impl MemorySource {
    /// 构造候选位置；写入与跳转前还需通过项目配置复核已提交历史。
    pub fn new(session_id: &str, turn: usize, message: MemoryMessage, text: &str) -> Self {
        Self {
            session_id: session_id.into(),
            turn,
            message,
            digest: sha256_hex(text.as_bytes()),
        }
    }

    pub fn matches(&self, text: &str) -> bool {
        !text.trim().is_empty() && self.digest == sha256_hex(text.as_bytes())
    }

    pub(crate) fn matches_turn(&self, turn: &Turn) -> bool {
        match self.message {
            MemoryMessage::User(index) => turn
                .events
                .iter()
                .filter_map(|event| match event {
                    HistoryEvent::User { text } => Some(text),
                    _ => None,
                })
                .nth(index)
                .is_some_and(|text| self.matches(text)),
            MemoryMessage::Final if turn.status == TurnStatus::Completed => {
                // 流式正文可能分块。独立压缩事件可在答复之后追加。
                let mut events = turn
                    .events
                    .iter()
                    .rev()
                    .skip_while(|event| matches!(event, HistoryEvent::Compaction { .. }));
                let mut chunks = vec![];
                for event in &mut events {
                    match event {
                        HistoryEvent::Assistant { text } => chunks.push(text.as_str()),
                        HistoryEvent::Todo { .. }
                        | HistoryEvent::ToolUpdate { .. }
                        | HistoryEvent::WorkerDetail { .. } => continue,
                        _ => break,
                    }
                }
                chunks.reverse();
                self.matches(&chunks.concat())
            }
            _ => false,
        }
    }

    /// 常见密钥不可预填或写入；正文仍由用户主动审阅。
    pub fn sensitive(text: &str) -> bool {
        static SECRET: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r#"(?ix)
                (?-u:\b)(?:sk-|gh[pousr]_|github_pat_|AKIA|xox[bpars]-)[a-z0-9_-]{6,}
                |bearer\s+\S+|-----BEGIN\s+[\w\s]*PRIVATE\s+KEY
                |://[^\s/@]+:[^\s/@]+@
                |(?:api[_\s-]?key|token|authorization|password|passwd|secret|密码|密钥|口令|访问令牌)
                  ["']?\s*(?:[:=：]|是|为|\bis\b)\s*\S
            "#).unwrap()
        });
        SECRET.is_match(text) || (text.contains('`') && SECRET.is_match(&text.replace('`', "")))
    }
}
