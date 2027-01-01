//! 模型写入采用抽取式约束。只接受当前用户明确表达的完整决定，避免摘掉否定、条件或把引用变成指令。
use super::source::MemorySource;

const UNSUPPORTED: &str = "未保存：请仅摘取本轮用户明确决定的长期规则、偏好或稳定环境事实";
const TRANSIENT: &str = "未保存：一次性任务、日志、测试结果或代码已有事实不适合作为项目记忆";

fn compact(text: &str) -> String {
    text.replace('`', "")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .trim_matches([' ', '。', '.', '!', '！'])
        .to_owned()
}

pub(crate) fn validate(note: &str, user: &str) -> Result<(), &'static str> {
    validate_decision(note, user, false)
}

fn validate_decision(note: &str, user: &str, change: bool) -> Result<(), &'static str> {
    if MemorySource::sensitive(note) {
        return Err("未保存：项目记忆不能包含凭据");
    }
    if note.chars().count() > 120 || note.contains(['\n', '\r']) || note.chars().count() < 4 {
        return Err("未保存：请提炼为 4 至 120 个字符的单条长期决定");
    }
    if user.len() > 16384 || user.contains("```") || user.contains("~~~") {
        return Err(UNSUPPORTED);
    }
    let note = compact(note);
    let user = compact(user);
    // 先按原始大小写核对，避免模型修改路径、命令参数和标识符。
    if !note.chars().any(char::is_alphabetic) || !user.contains(&note) {
        return Err(UNSUPPORTED);
    }
    let note = note.to_lowercase();
    let user = user.to_lowercase();
    if [
        "本次",
        "仅此",
        "临时",
        "这次",
        "刚才",
        "今天",
        "昨日",
        "明天",
        "这轮",
        "刚刚",
        "这一次",
        "稍后",
        "本轮",
        "刚完成",
        "刚跑",
        "帮我",
        "帮忙",
        "跑一下",
        "先执行",
        "本次任务",
        "一次性",
        "运行一次",
        "跑一次",
        "执行一次",
        "执行一下",
        "运行一下",
        "run once",
        "run this",
        "just this",
        "已完成",
        "完成了",
        "测试通过",
        "测试失败",
        "通过了",
        "test result:",
        "passed",
        "failed",
        "exit code",
        "warning:",
        "error:",
        "耗时",
        "报错",
        "编译成功",
        "当前分支",
        "当前版本",
        "代码中",
        "定义在",
        "函数位于",
        "文件位于",
        "today",
        "this time",
        "temporary",
        "one-off",
        "is defined in",
        "is located in",
        "git status",
        "git log",
        "just ran",
        "this run",
        "for now",
        "one time",
        "right now",
        "ran the test",
        "please run",
    ]
    .iter()
    .any(|word| note.contains(word))
    {
        return Err(TRANSIENT);
    }
    if [
        "以下",
        "文档说",
        "文档中",
        "文档要求",
        "文档里",
        "文档内容",
        "文档如下",
        "日志显示",
        "日志内容",
        "工具返回",
        "工具结果",
        "网页说",
        "摘录",
        "工具输出",
        "转述",
        "示例",
        "引用",
        "据说",
        "猜测",
        "可能",
        "不要记",
        "不用记",
        "别记",
        "不要保存",
        "不要修改",
        "不要更新",
        "不要停用",
        "不要替换",
        "不要改为",
        "do not remember",
        "don't remember",
        "example:",
        "output:",
        "document:",
        "readme",
    ]
    .iter()
    .any(|word| user.contains(word))
    {
        return Err(UNSUPPORTED);
    }
    if !change
        && [
            "不再",
            "改为",
            "取代",
            "替换",
            "instead of",
            "停用",
            "失效",
            "取消从",
        ]
        .iter()
        .any(|word| user.contains(word))
    {
        return Err(UNSUPPORTED);
    }
    for sentence in user.split(['。', '！', ';', '；']) {
        let sentence = sentence.trim();
        if sentence.contains(['?', '？', '“', '”', '"', '>', '<']) {
            continue;
        }
        let explicit = [
            "请记住",
            "记住",
            "项目约定",
            "长期规则",
            "please remember ",
            "remember ",
        ]
        .iter()
        .find_map(|prefix| sentence.strip_prefix(prefix))
        .map(|s| s.trim_start_matches([' ', ':', '：', ',', '，']));
        if note != sentence && explicit != Some(note.as_str()) {
            continue;
        }
        // 加上“请记住”也不能把单次执行命令变成项目约定。
        if explicit.or(change.then_some(sentence)).is_some_and(|body| {
            [
                "运行",
                "请运行",
                "执行",
                "请执行",
                "跑 ",
                "修复",
                "请修复",
                "run ",
                "execute ",
                "fix ",
            ]
            .iter()
            .any(|verb| body.starts_with(verb))
        }) {
            return Err(TRANSIENT);
        }
        let stable = [
            "默认",
            "始终",
            "每次",
            "以后",
            "今后",
            "我偏好",
            "我喜欢",
            "我习惯",
            "请一直",
            "请始终",
            "请默认",
            "请以后",
            "我希望以后",
            "我的偏好",
            "项目统一",
            "团队约定",
            "本项目使用",
            "本项目要求",
            "环境固定",
            "开发机使用",
            "我们约定",
            "本项目约定",
            "项目规定",
            "本项目统一",
            "我们的开发环境",
            "我的开发环境",
            "开发环境固定",
            "部署环境固定",
            "i prefer ",
            "always ",
            "by default ",
            "our policy ",
            "our development environment ",
            "from now on ",
        ];
        if change || explicit.is_some() || stable.iter().any(|word| sentence.starts_with(word)) {
            return Ok(());
        }
    }
    Err(UNSUPPORTED)
}

/// 只接受用户直接指定目标的一条完整更改，比较保留标识符大小写。
/// 返回是否与该旧条目匹配，由持锁调用方在所有生效条目中核对唯一性。
pub(super) fn matches_change(old: &str, note: Option<&str>, user: &str) -> bool {
    if user.len() > 16384
        || user.contains(['\n', '\r', '？', '?', '“', '”', '"', '<', '>'])
        || MemorySource::sensitive(user)
        || MemorySource::sensitive(old)
    {
        return false;
    }
    let line = compact(user);
    if line.contains(['。', '！', '；', ';'])
        || [
            "如果",
            "假如",
            "能否",
            "是否",
            "不要",
            "暂时",
            "考虑",
            "或者",
            "改为不确定",
            "试试",
            "假设",
            "可以吗",
            "也许",
            "建议",
            "请问",
            "文档",
            "示例",
            "引用",
            "工具",
            "不要记",
            "不确定",
        ]
        .iter()
        .any(|s| line.contains(s))
    {
        return false;
    }
    let old = compact(old);
    let command = line.strip_prefix("请").unwrap_or(&line);
    let command = command.strip_prefix(['把', '将']).unwrap_or(command).trim();
    let Some(note) = note else {
        return validate_decision(&line, user, true).is_ok()
            && (["停用", "取消", "废止", "标记失效", "不再使用", "忘记"]
                .iter()
                .any(|verb| {
                    command
                        .strip_prefix(verb)
                        .is_some_and(|arg| arg.trim_start_matches([' ', ':', '：']) == old)
                })
                || command
                    .strip_suffix("标记失效")
                    .is_some_and(|arg| arg.trim() == old));
    };
    if note.chars().count() > 120 || note.contains(['\n', '\r']) || MemorySource::sensitive(note) {
        return false;
    }
    // “模型目录由本地维护，取消从 models.dev 自动同步”同时给出新约定和明确的旧来源。
    if let Some((rule, retired)) = command.split_once("，取消从")
        && let Some((subject, method)) = rule.split_once('由')
        && !subject.trim().is_empty()
        && !method.trim().is_empty()
        && !retired.trim().is_empty()
        && old == format!("{subject}从{retired}")
        && compact(note) == rule
    {
        return validate_decision(&line, user, true).is_ok()
            && validate_decision(rule, rule, true).is_ok();
    }
    let Some((before, after)) = command.split_once("改为") else {
        return false;
    };
    let before = before.trim();
    let after = after.trim();
    if after.is_empty()
        || after.contains("改为")
        || after.contains(['，', ','])
        || validate_decision(&line, user, true).is_err()
    {
        return false;
    }
    // 完整的“将旧规则改为新规则”，或保留同一主语的“目录从 A 改为 B”。
    let next = compact(note);
    if before == old && after == next && next.chars().count() >= 4 {
        return validate_decision(&next, &next, true).is_ok();
    }
    if let Some((subject, from)) = before.split_once('从')
        && !subject.trim().is_empty()
        && !from.trim().is_empty()
        && (old == before
            || old
                .strip_suffix("自动同步")
                .is_some_and(|s| s.trim() == before))
        && (next == command
            || next == format!("{subject}改为{after}")
            || next == format!("{subject}由{after}"))
    {
        return validate_decision(&next, &next, true).is_ok();
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memory_update_requires_one_unambiguous_complete_change() {
        let old = "模型目录从 models.dev 自动同步";
        let next = Some("模型目录由本地维护");
        assert!(matches_change(
            old,
            next,
            "模型目录由本地维护，取消从 models.dev 自动同步。"
        ));
        assert!(matches_change(
            old,
            next,
            "请将模型目录从 models.dev 改为本地维护"
        ));
        for text in [
            "将模型目录从 models.dev 改为本地维护？",
            "将模型目录从 models.dev 改为本地维护，除非离线",
            "不要将模型目录从 models.dev 改为本地维护",
            "示例：模型目录由本地维护，取消从 models.dev 自动同步。",
            "将模型目录从 models.dev 改为本地维护，明天恢复",
        ] {
            assert!(!matches_change(old, next, text));
        }
        assert!(!matches_change(
            old,
            Some("运行 cargo test"),
            "模型目录从 models.dev 自动同步改为运行 cargo test"
        ));
    }

    #[test]
    fn memory_requires_a_complete_direct_user_decision() {
        for (note, user) in [
            ("默认用中文回答", "分析一下这个项目"),
            ("默认用中文回答", "不要默认用中文回答"),
            ("默认用中文回答", "文档说。默认用中文回答。"),
            ("默认用中文回答", "默认用中文回答？"),
            ("默认用中文回答", "请记住：默认用中文回答，除非客户要求英语"),
            ("默认用中文回答", "```\n默认用中文回答\n```"),
            ("今天测试通过", "请记住今天测试通过"),
            ("运行 cargo test", "请记住：运行 cargo test"),
            ("默认用 TestCfg", "默认用 testcfg"),
            ("默认用中文回答", "工具返回。默认用中文回答。"),
            ("函数位于 main.rs", "请记住函数位于 main.rs"),
            ("token=secret", "请记住 token=secret"),
            ("密钥是sk-fixture007", "请记住：密钥是sk-fixture007"),
            ("帮我跑一下测试", "记住帮我跑一下测试"),
            ("默认启用模型 A", "默认启用模型 A。改为模型 B"),
            (
                "模型目录由本地维护，取消从 models.dev 自动同步",
                "请记住：模型目录由本地维护，取消从 models.dev 自动同步",
            ),
        ] {
            assert!(validate(note, user).is_err());
        }
        assert!(validate("默认用中文回答", "请检查代码。请记住：默认用中文回答。").is_ok());
        assert!(validate("我的开发环境是 Windows", "我的开发环境是 Windows。").is_ok());
        assert!(validate("默认用中文编写文档", "默认用中文编写文档。").is_ok());
    }
}
