//! 编辑器菜单只展示可提交的模板和技能。通过模拟模型分别检查实际正文和历史回放。

use std::fs;

use serde_json::{Value, json};

use super::Client;

fn menu(c: &Client, id: &str) -> Vec<Value> {
    let msg = c.recv_raw();
    assert_eq!(msg["method"], "session/update", "{msg}");
    assert_eq!(msg["params"]["sessionId"], id);
    let update = &msg["params"]["update"];
    assert_eq!(update["sessionUpdate"], "available_commands_update");
    update["availableCommands"].as_array().unwrap().clone()
}

fn finish(c: &Client, request: u64) -> String {
    let messages = c.answer("完成");
    let input = messages.as_array().unwrap().last().unwrap();
    assert_eq!(input["role"], "user");
    c.finished(request, "完成");
    input["content"].as_str().unwrap().into()
}

#[test]
fn commands_refresh_on_open_preserve_raw_history_and_expand_arguments_once() {
    let mut c = Client::new();
    let cwd = c.root.join("work");
    let commands = c.root.join("home/commands");
    let fallback = c.root.join("home/.claude/commands");
    for dir in [&commands, &fallback, &cwd.join("builtin-commands")] {
        fs::create_dir_all(dir).unwrap();
    }
    fs::write(commands.join("clear.md"), "不能替换本地命令").unwrap();
    fs::write(fallback.join("AUDIT.md"), "同名次选").unwrap();
    fs::write(cwd.join("builtin-commands/commit.md"), "项目冒充").unwrap();
    let file = commands.join("audit.md");
    fs::write(
        &file,
        "---\ndescription: '只读检查'\nargument-hint: \"[范围]\"\n---\n模板正文 $ARGUMENTS",
    )
    .unwrap();
    let id = c.session("work");
    let list = menu(&c, &id);
    assert_eq!(list.len(), 2, "{list:?}");
    assert_eq!(
        list[0],
        json!({"name":"audit", "description":"只读检查","input":{"hint":"[范围]"}})
    );
    assert_eq!(list[1]["name"], "commit");
    assert!(
        list[1]["input"]["hint"]
            .as_str()
            .unwrap()
            .contains("--no-verify")
    );
    let raw = "/audit  'a b' /commit $ARGUMENTS";
    c.prompt(3, &id, raw);
    assert_eq!(finish(&c, 3), "模板正文 'a b' /commit $ARGUMENTS");
    fs::remove_file(&file).unwrap();
    let (_, history) = c.reload(&id, &cwd);
    assert_eq!(history[0]["content"]["text"], raw);
    assert!(!json!(history).to_string().contains("模板正文"));
    assert_eq!(menu(&c, &id)[0]["name"], "AUDIT");
    c.prompt(4, &id, "/audit");
    assert_eq!(finish(&c, 4), "同名次选");
    fs::remove_file(fallback.join("AUDIT.md")).unwrap();
    c.request(
        5,
        "session/resume",
        json!({"cwd":cwd,"sessionId":id,"mcpServers":[]}),
    );
    c.result(5);
    assert_eq!(menu(&c, &id), vec![list[1].clone()]);
    c.prompt(6, &id, "/commit --style=full");
    let sent = finish(&c, 6);
    assert!(sent.starts_with("# Claude Command: Commit"));
    assert!(sent.ends_with("\n\n--style=full"));
}

#[test]
fn skill_commands_stay_in_their_session_workspace() {
    let mut c = Client::new();
    let dir = c.root.join("work/.codex/skills/demo");
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join("SKILL.md"),
        "---\nname: demo\ndescription: 演示\u{7}技能\n---\n项目技能正文",
    )
    .unwrap();
    let id = c.session("work");
    let list = menu(&c, &id);
    assert_eq!(list.len(), 2);
    assert_eq!(list[1]["name"], "demo");
    assert_eq!(list[1]["description"], "演示技能");
    assert!(!json!(list).to_string().contains("项目技能正文"));
    let other = c.session("other");
    assert_eq!(menu(&c, &other).len(), 1);
    c.prompt(3, &other, "/demo 任务");
    assert_eq!(finish(&c, 3), "/demo 任务");
    c.prompt(4, &id, "/demo 任务");
    assert!(finish(&c, 4).ends_with("项目技能正文\n\n任务"));
}

#[test]
fn attachments_split_prompts_and_question_answers_do_not_invoke_commands() {
    let mut c = Client::new();
    let id = c.session("work");
    for (idx, prompt) in [
        json!([{"type":"text","text":"/commit"},{"type":"text","text":"说明"}]),
        json!([{"type":"resource","resource":{"uri":"untitled:note","text":"/commit"}}]),
        json!([{"type":"text","text":"/commit "},{"type":"resource_link","name":"说明","uri":"file:///note"}]),
    ].into_iter().enumerate() {
        let request = idx as u64 + 3;
        c.request(request, "session/prompt", json!({"sessionId":id,"prompt":prompt}));
        let text = finish(&c, request);
        assert!(text.contains("/commit") && !text.contains("Claude Command"), "{text}");
    }
    c.prompt(6, &id, "/clear");
    let messages = c.tool("question", json!({"text":"命令？","options":["/commit"]}));
    assert_eq!(
        messages.as_array().unwrap().last().unwrap()["content"],
        "/clear"
    );
    c.finished(6, "命令？\n- /commit");
    c.prompt(7, &id, "/commit");
    assert_eq!(finish(&c, 7), "[回答]: /commit");
}
