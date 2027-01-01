//! 中文按停用词断句并取重叠双字词。英文及代码保留完整标识，同时索引分隔符和驼峰词段。
use std::collections::{BTreeMap, HashSet};

use super::{
    project::{MEMORY_TOP_N, MemoryEntry, canonicalize},
    source::MemorySource,
};

pub(super) const PIN_LIMIT: usize = 2;
pub(super) const PIN_CHARS: usize = 242;
const TOTAL_CHARS: usize = 500;

fn han(c: char) -> bool {
    matches!(c, '\u{3400}'..='\u{9fff}' | '\u{f900}'..='\u{faff}' | '\u{20000}'..='\u{2ebef}')
}

fn terms(text: &str) -> Vec<String> {
    let mut text = text.to_owned();
    for stop in [
        "这个", "那个", "一下", "请问", "如何", "怎么", "什么", "是否", "可以", "帮我", "关于",
        "项目", "需要", "使用", "默认", "我们", "进行", "当前", "相关", "问题", "代码", "实现",
        "检查", "规则", "以后", "应该", "请你", "处理", "执行", "分析", "看看", "修改",
    ] {
        text = text.replace(stop, " ");
    }
    let mut out = vec![];
    let mut chinese = None;
    let mut ident = String::new();
    for ch in text.chars().chain([' ']) {
        if !han(ch) && (ch.is_alphanumeric() || "_-.:/".contains(ch)) {
            chinese = None;
            ident.push(ch);
            continue;
        }
        if !ident.is_empty() {
            let clean = ident.trim_matches(['_', '-', '.', ':', '/']);
            let mut pieces = vec![clean.to_lowercase()];
            for part in clean.split(['_', '-', '.', ':', '/']) {
                let mut start = 0;
                let mut lower = false;
                for (index, c) in part.char_indices() {
                    if lower && c.is_uppercase() {
                        pieces.push(part[start..index].to_lowercase());
                        start = index;
                    }
                    lower = c.is_lowercase();
                }
                pieces.push(part[start..].to_lowercase());
            }
            pieces.dedup();
            out.extend(pieces.into_iter().filter(|s| {
                s.len() >= 2
                    && s.chars().any(char::is_alphabetic)
                    && !matches!(
                        s.as_str(),
                        "the"
                            | "is"
                            | "in"
                            | "it"
                            | "of"
                            | "on"
                            | "and"
                            | "to"
                            | "or"
                            | "for"
                            | "how"
                            | "with"
                            | "please"
                            | "this"
                            | "that"
                            | "project"
                            | "use"
                            | "default"
                            | "check"
                            | "what"
                            | "can"
                            | "you"
                            | "we"
                            | "my"
                            | "do"
                            | "does"
                            | "me"
                            | "an"
                            | "rs"
                            | "md"
                    )
            }));
            ident.clear();
        }
        if han(ch) && !"的了呢吗请和是要在有与把我个将".contains(ch) {
            if let Some(prev) = chinese {
                out.push(format!("{prev}{ch}"));
            }
            chinese = Some(ch);
        } else {
            chinese = None;
        }
    }
    out
}

fn ranked<'a>(related: &[&'a str], query: &str) -> Vec<&'a str> {
    // 限制查询和索引开销，不因附件或巨型粘贴内容扩大计算量。
    let query: BTreeMap<_, _> = terms(&query.chars().take(4096).collect::<String>())
        .into_iter()
        .map(|term| (term, 0usize))
        .collect();
    if query.is_empty() || related.is_empty() {
        return vec![];
    }
    let docs: Vec<_> = related.iter().map(|text| terms(text)).collect();
    let n = docs.len() as f64;
    let average = (docs.iter().map(Vec::len).sum::<usize>() as f64 / n).max(1.);
    let mut df = query;
    for doc in &docs {
        for token in doc.iter().collect::<HashSet<_>>() {
            if let Some(count) = df.get_mut(token) {
                *count += 1;
            }
        }
    }
    let mut scores = Vec::new();
    for (index, doc) in docs.iter().enumerate() {
        let mut frequencies = BTreeMap::new();
        for token in doc {
            if df.contains_key(token) {
                *frequencies.entry(token).or_insert(0usize) += 1;
            }
        }
        // 单个泛词不应把整批内容带入。长查询需多项证据或精确的代码标识。
        if frequencies.len() == 1 {
            let token = frequencies.keys().next().unwrap();
            if matches!(
                token.as_str(),
                "模型"
                    | "文件"
                    | "配置"
                    | "测试"
                    | "管理"
                    | "设置"
                    | "功能"
                    | "更新"
                    | "支持"
                    | "test"
                    | "build"
                    | "file"
                    | "config"
            ) || (df.len() >= 4 && token.chars().count() < 8)
            {
                continue;
            }
        }
        let mut score = 0.;
        for (term, count) in frequencies {
            let idf = ((n + 1.) / (df[term] as f64 + 0.5)).ln();
            let tf = count as f64;
            score += idf * tf * 2.2 / (tf + 1.2 * (0.25 + 0.75 * doc.len() as f64 / average));
        }
        if score >= 0.18 {
            scores.push((score, index));
        }
    }
    scores.sort_by(|a, b| b.0.total_cmp(&a.0).then(b.1.cmp(&a.1)));
    scores
        .into_iter()
        .map(|(_, index)| related[index])
        .collect()
}

pub(super) fn select<'a>(entries: &'a [MemoryEntry], query: &str) -> Vec<&'a str> {
    select_with_pins(entries, query, true)
}

pub(super) fn search<'a>(entries: &'a [MemoryEntry], query: &str) -> Vec<&'a str> {
    select_with_pins(entries, query, false)
}

fn select_with_pins<'a>(
    entries: &'a [MemoryEntry],
    query: &str,
    include_pins: bool,
) -> Vec<&'a str> {
    let mut pins = vec![];
    let mut related = vec![];
    let mut used = 0;
    let mut seen = HashSet::new();
    for entry in entries.iter().filter(|e| e.active) {
        let size = entry.text.chars().count();
        if size > TOTAL_CHARS
            || MemorySource::sensitive(&entry.text)
            || !seen.insert(canonicalize(&entry.text))
        {
            continue;
        }
        if include_pins && entry.pinned {
            if pins.len() < PIN_LIMIT && used + size <= PIN_CHARS {
                used += size;
                pins.push(entry.text.as_str());
            }
        } else {
            related.push(entry.text.as_str());
        }
    }
    for text in ranked(&related, query) {
        let size = text.chars().count();
        if used + size <= TOTAL_CHARS {
            pins.push(text);
            used += size;
        }
        if pins.len() == MEMORY_TOP_N {
            break;
        }
    }
    pins
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memory_retrieval_requires_evidence_and_orders_by_bm25() {
        let notes = [
            "界面验收附中文截图",
            "datastore 的提交约定",
            "使用 models.dev 获取模型目录",
            "更新 fetchModelCatalog 时保留本地模型目录",
            "模型测试用回环",
        ];
        for query in [
            "",
            "请问这个项目怎么使用",
            "数据库备份",
            "模型价格",
            "测试项目",
            "what is this project",
        ] {
            assert!(ranked(&notes, query).is_empty(), "{query}");
        }
        assert_eq!(ranked(&notes, "请问界面如何验收"), [notes[0]]);
        assert_eq!(
            ranked(&notes, "fetch_model_catalog 的模型目录")[0],
            notes[3]
        );
        assert_eq!(ranked(&notes, "Models.dev 模型目录")[0], notes[2]);
        assert!(ranked(&notes[..1], "模型目录").is_empty());
        assert_eq!(ranked(&notes[..1], "验收"), [notes[0]]);
    }
}
