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
        "不再",
        "改为",
        "取代",
        "替换",
        "instead of",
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
        if explicit.is_some_and(|body| {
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
        if explicit.is_some() || stable.iter().any(|word| sentence.starts_with(word)) {
            return Ok(());
        }
    }
    Err(UNSUPPORTED)
}

#[cfg(test)]
mod tests {
    use super::*;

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
        ] {
            assert!(validate(note, user).is_err());
        }
        assert!(validate("默认用中文回答", "请检查代码。请记住：默认用中文回答。").is_ok());
        assert!(validate("我的开发环境是 Windows", "我的开发环境是 Windows。").is_ok());
        assert!(validate("默认用中文编写文档", "默认用中文编写文档。").is_ok());
    }
}
