//! 项目记忆条目、消息位置与纯数据规范化工具（不依赖 session 或持久化实现）。
use std::sync::LazyLock;

use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::paths::sha256_hex;

/// 每次模型请求最多注入的项目记忆条数。
pub(super) const MEMORY_TOP_N: usize = 5;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryEntry {
    pub text: String,
    pub active: bool,
    #[serde(default)]
    pub pinned: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<MemorySource>,
}

pub(super) fn canonicalize(text: &str) -> String {
    text.replace('`', "")
        .trim()
        .trim_end_matches(['。', '.', '!', '?', ';', '；', '！', '？'])
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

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
