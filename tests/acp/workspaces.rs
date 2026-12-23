//! 附加根是本次连接的文件工具授权，主目录仍是相对路径和会话归属的基准。

use std::{
    fs,
    path::{Path, PathBuf},
};

use serde_json::{Value, json};

use super::{Client, function_call};

fn directory(c: &Client, name: &str) -> PathBuf {
    let path = c.root.join(name);
    fs::create_dir(&path).unwrap();
    path
}

fn open(c: &mut Client, cwd: &Path, extra: &Path, mode: Option<&str>) -> String {
    let mut params = json!({"cwd":cwd,"additionalDirectories":[extra],"mcpServers":[]});
    if let Some(mode) = mode {
        params["configOptions"] = json!([{"configId":"mode","value":mode}]);
    }
    c.request(2, "session/new", params);
    c.result(2)["sessionId"].as_str().unwrap().to_owned()
}

fn listed(c: &mut Client, cwd: &Path) -> Vec<PathBuf> {
    c.request(99, "session/list", json!({"cwd":cwd}));
    let response = c.result(99);
    let sessions = response["sessions"].as_array().unwrap();
    assert_eq!(sessions.len(), 1);
    let roots = &sessions[0]["additionalDirectories"];
    roots
        .as_array()
        .into_iter()
        .flatten()
        .map(|p| Path::new(p.as_str().unwrap()).canonicalize().unwrap())
        .collect()
}

fn completed(c: &Client, call: &Value) -> Value {
    c.status(call, "in_progress");
    c.status(call, "completed")
}

#[test]
fn invalid_system_prompts_cannot_create_or_replace_a_session() {
    let mut c = Client::new();
    let cwd = directory(&c, "primary");
    let invalid = [
        json!({"mode":"override","content":[{"type":"text","text":"forbidden-policy"}]}),
        json!({"mode":"append","content":[]}),
        json!({"mode":"append","content":[
            {"type":"text","text":"forbidden-policy"},
            {"type":"resource_link","name":"notes","uri":"file:///notes.txt"}
        ]}),
    ];
    for prompt in &invalid {
        c.request(
            2,
            "session/new",
            json!({"cwd":cwd,"mcpServers":[],"systemPrompt":prompt}),
        );
        let reply = c.recv();
        assert_eq!(reply["error"]["code"], -32602);
        assert!(!reply.to_string().contains("forbidden-policy"));
    }
    c.request(3, "session/list", json!({"cwd":cwd}));
    assert_eq!(c.result(3)["sessions"], json!([]));

    let extra = directory(&c, "current-lib");
    let id = open(&mut c, &cwd, &extra, None);
    let before = c.history(&id);
    for method in ["session/load", "session/resume"] {
        for prompt in &invalid {
            c.request(
                4,
                method,
                json!({"cwd":cwd,"sessionId":id,"mcpServers":[],"systemPrompt":prompt}),
            );
            assert_eq!(c.recv()["error"]["code"], -32602);
        }
    }
    assert_eq!(c.history(&id), before);
    assert_eq!(listed(&mut c, &cwd), [extra.canonicalize().unwrap()]);
    c.prompt(5, &id, "检查");
    let messages = c.answer("继续");
    c.finished(5, "继续");
    assert!(
        messages[0]["content"]
            .as_str()
            .unwrap()
            .contains("current-lib")
    );
    assert!(!messages.to_string().contains("forbidden-policy"));
}

#[test]
fn appended_system_prompt_survives_mode_changes_but_stays_out_of_history() {
    let mut c = Client::new();
    let cwd = directory(&c, "primary");
    let extra = directory(&c, "active-lib");
    c.request(
        2,
        "session/new",
        json!({
            "cwd":cwd, "additionalDirectories":[extra],"mcpServers":[],
            "systemPrompt":{"mode":"append","content":[
                {"type":"text","text":"window-rule-a"},{"type":"text","text":"window-rule-b"}
            ]}
        }),
    );
    let id = c.result(2)["sessionId"].as_str().unwrap().to_owned();
    let capture = |c: &mut Client| {
        c.prompt(3, &id, "检查");
        let messages = c.answer("完成");
        c.finished(3, "完成");
        assert_eq!(messages[0]["role"], "system");
        let system = messages[0]["content"].as_str().unwrap();
        assert!(system.contains("GoldBot"));
        assert!(
            !messages.as_array().unwrap()[1..]
                .iter()
                .any(|m| m.to_string().contains("window-rule-"))
        );
        system.to_owned()
    };
    for mode in [None, Some("plan"), Some("agent")] {
        if let Some(mode) = mode {
            c.request(4, "session/set_mode", json!({"sessionId":id,"modeId":mode}));
            c.update("current_mode_update");
            c.result(4);
        }
        let system = capture(&mut c);
        assert_eq!(system.matches("window-rule-a\nwindow-rule-b").count(), 1);
        assert!(system.contains("active-lib"));
        assert_eq!(listed(&mut c, &cwd), [extra.canonicalize().unwrap()]);
    }
    let saved = c.history(&id).to_string();
    assert!(!saved.contains("window-rule-") && !saved.contains("active-lib"));
    c.request(
        5,
        "session/resume",
        json!({
            "cwd":cwd,"sessionId":id,"mcpServers":[],"additionalDirectories":[],
            "systemPrompt":{"mode":"append","content":[{"type":"text","text":"window-rule-c"}]}
        }),
    );
    c.result(5);
    let system = capture(&mut c);
    assert_eq!(system.matches("window-rule-").count(), 1);
    assert!(system.contains("window-rule-c") && !system.contains("active-lib"));
    assert!(listed(&mut c, &cwd).is_empty());
    let (_, replay) = c.reload(&id, &cwd);
    assert!(
        !replay
            .iter()
            .any(|u| u.to_string().contains("window-rule-"))
    );
    assert!(!capture(&mut c).contains("window-rule-"));
    assert!(!c.history(&id).to_string().contains("window-rule-"));
}

#[test]
fn additional_directories_are_validated_and_replaced_on_each_open() {
    let mut c = Client::new();
    let cwd = directory(&c, "primary");
    let extra = directory(&c, "shared-lib");
    let other = directory(&c, "other-lib");
    let file = extra.join("a.txt");
    fs::write(&file, "shared-content").unwrap();
    for bad in [
        PathBuf::from("relative"),
        c.root.join("missing"),
        file.clone(),
    ] {
        for method in ["session/options", "session/new"] {
            c.request(
                2,
                method,
                json!({"cwd":cwd,"additionalDirectories":[extra,bad],"mcpServers":[]}),
            );
            assert_eq!(c.recv()["error"]["code"], -32602);
        }
    }
    let params = json!({
        "cwd":cwd,"additionalDirectories":[cwd,extra,extra.join("."),other],"mcpServers":[]
    });
    c.request(3, "session/options", params.clone());
    c.result(3);
    c.request(4, "session/new", params);
    let id = c.result(4)["sessionId"].as_str().unwrap().to_owned();
    assert_eq!(
        listed(&mut c, &cwd),
        [extra.canonicalize().unwrap(), other.canonicalize().unwrap()]
    );
    // 同一存储的另一个客户端不能继承本窗口的访问范围。
    let mut second = Client::with_memory(Some(c.root.join("home")));
    assert!(listed(&mut second, &cwd).is_empty());
    c.request(
        5,
        "session/resume",
        json!({"cwd":cwd,"sessionId":id,"additionalDirectories":[other],"mcpServers":[]}),
    );
    c.result(5);
    assert_eq!(listed(&mut c, &cwd), [other.canonicalize().unwrap()]);
    c.prompt(6, &id, "检查当前访问范围");
    let messages = c.tool("read", json!({"path":file}));
    let system = messages[0]["content"].as_str().unwrap();
    assert!(!system.contains("shared-lib") && system.contains("other-lib"));
    c.status(&c.update("tool_call"), "failed");
    c.answer("已拒绝");
    c.finished(6, "已拒绝");
    c.reload(&id, &cwd);
    assert!(listed(&mut c, &cwd).is_empty());
    c.prompt(7, &id, "继续");
    let messages = c.tool("glob", json!({"path":other,"pattern":"*.txt"}));
    assert!(
        !messages[0]["content"]
            .as_str()
            .unwrap()
            .contains("other-lib")
    );
    c.status(&c.update("tool_call"), "failed");
    c.answer("已清空");
    c.finished(7, "已清空");
}

#[test]
fn file_tools_share_the_roots_and_approval_uses_the_canonical_target() {
    let mut c = Client::new();
    let cwd = directory(&c, "primary");
    let extra = directory(&c, "附加项目");
    let outside = directory(&c, "附加项目-private");
    let file = extra.join("nested/a.txt");
    fs::write(cwd.join("a.txt"), "primary-content").unwrap();
    fs::write(extra.join("a.txt"), "extra-content").unwrap();
    fs::write(outside.join("a.txt"), "hidden-content").unwrap();
    let id = open(&mut c, &cwd, &extra, Some("agent"));
    c.prompt(3, &id, "在两个目录中检查并编辑文件");
    for (tool, args, expected) in [
        ("read", json!({"path":"a.txt"}), "primary-content"),
        ("read", json!({"path":extra.join("a.txt")}), "extra-content"),
        (
            "search",
            json!({"path":extra,"pattern":"extra"}),
            "extra-content",
        ),
        ("glob", json!({"path":extra,"pattern":"*.txt"}), "a.txt"),
    ] {
        c.tool(tool, args);
        let update = completed(&c, &c.update("tool_call"));
        let text = update["content"][0]["content"]["text"].as_str().unwrap();
        assert!(text.contains(expected), "{text}");
    }
    for (tool, args) in [
        ("read", json!({"path":outside.join("a.txt")})),
        ("search", json!({"path":outside,"pattern":"hidden"})),
        ("glob", json!({"path":extra.join(".."),"pattern":"*.txt"})),
        (
            "write",
            json!({"path":outside.join("new.txt"),"content":"no"}),
        ),
    ] {
        c.tool(tool, args);
        c.status(&c.update("tool_call"), "failed");
    }
    assert!(!outside.join("new.txt").exists());

    c.tool("write", json!({"path":file,"content":"one\n"}));
    let first = c.update("tool_call");
    c.permission(&first, "allow_always");
    completed(&c, &first);
    assert_eq!(
        Path::new(first["content"][0]["path"].as_str().unwrap())
            .canonicalize()
            .unwrap(),
        file.canonicalize().unwrap()
    );
    c.tool(
        "write",
        json!({"path":extra.join("nested/./a.txt"),"content":"two\n"}),
    );
    completed(&c, &c.update("tool_call"));
    c.tool("write", json!({"path":"nested/a.txt","content":"primary"}));
    let primary = c.update("tool_call");
    c.permission(&primary, "reject");
    c.status(&primary, "failed");
    c.tool(
        "update",
        json!({"path":file,"line_start":1,"line_end":1,"new_string":"three"}),
    );
    let edit = c.update("tool_call");
    assert_eq!(edit["content"][0]["oldText"], "two\n");
    c.permission(&edit, "allow");
    completed(&c, &edit);
    let messages = c.answer("完成");
    assert!(!messages.to_string().contains("hidden-content"));
    c.finished(3, "完成");
    assert_eq!(fs::read_to_string(file).unwrap(), "three\n");
    assert!(!cwd.join("nested/a.txt").exists());
}

#[cfg(any(unix, windows))]
#[test]
fn links_cannot_escape_an_extra_root_or_redirect_a_pending_edit() {
    #[cfg(unix)]
    use std::os::unix::fs::symlink as link;
    #[cfg(windows)]
    use std::os::windows::fs::symlink_dir as link;

    let mut c = Client::new();
    let cwd = directory(&c, "primary");
    let extra = directory(&c, "extra");
    let outside = directory(&c, "private");
    if let Err(error) = link(&outside, extra.join("escape")) {
        // Windows 未开启开发者模式的普通用户可能没有创建符号链接的权限。
        if cfg!(windows) && error.raw_os_error() == Some(1314) {
            return;
        }
        panic!("无法建立测试链接 {error}");
    }
    fs::write(outside.join("secret.txt"), "private-content").unwrap();
    let id = open(&mut c, &cwd, &extra, Some("agent"));
    c.prompt(3, &id, "检查符号链接");
    c.tool("read", json!({"path":extra.join("escape/secret.txt")}));
    c.status(&c.update("tool_call"), "failed");
    c.tool(
        "write",
        json!({"path":extra.join("escape/new.txt"),"content":"no"}),
    );
    c.status(&c.update("tool_call"), "failed");

    c.tool(
        "write",
        json!({"path":extra.join("pending/new.txt"),"content":"no"}),
    );
    let edit = c.update("tool_call");
    // 即使新目标也在授权范围内，审批仍只能授予已展示的那个路径。
    link(&cwd, extra.join("pending")).unwrap();
    c.permission(&edit, "allow_always");
    c.status(&edit, "failed");
    let messages = c.answer("已拦截");
    c.finished(3, "已拦截");
    assert!(!messages.to_string().contains("private-content"));
    assert!(!outside.join("new.txt").exists() && !cwd.join("new.txt").exists());
}

#[test]
fn plan_and_subagents_use_additional_editor_buffers_with_the_same_boundaries() {
    let mut c = Client::new_with_capabilities(json!({"fs":{"readTextFile":true}}));
    let cwd = directory(&c, "primary");
    let extra = directory(&c, "worker-lib");
    let file = extra.join("notes.txt");
    fs::write(&file, "disk-version").unwrap();
    fs::write(extra.join("AGENTS.md"), "foreign-policy").unwrap();
    c.request(
        2,
        "session/new",
        json!({
            "cwd":cwd,"additionalDirectories":[extra],"mcpServers":[],
            "systemPrompt":{"mode":"append","content":[{"type":"text","text":"session-policy"}]}
        }),
    );
    let id = c.result(2)["sessionId"].as_str().unwrap().to_owned();
    c.request(
        3,
        "session/set_mode",
        json!({"sessionId":id,"modeId":"plan"}),
    );
    c.update("current_mode_update");
    c.result(3);
    c.prompt(4, &id, "只读检查");
    let check = |messages: &Value| {
        let system = messages[0]["content"].as_str().unwrap();
        assert!(system.contains("worker-lib") && system.contains("session-policy"));
        assert!(!system.contains("foreign-policy"));
    };
    let reply = |c: &mut Client, text: &str| {
        let req = c.recv();
        assert_eq!(req["method"], "fs/read_text_file");
        assert_eq!(req["params"]["sessionId"], id);
        let path = Path::new(req["params"]["path"].as_str().unwrap());
        assert_eq!(path.canonicalize().unwrap(), file.canonicalize().unwrap());
        c.send(json!({"jsonrpc":"2.0","id":req["id"],"result":{"content":text}}));
    };
    check(&c.tool("read", json!({"path":file})));
    let read = c.update("tool_call");
    c.status(&read, "in_progress");
    reply(&mut c, "main-draft");
    assert!(
        c.status(&read, "completed")
            .to_string()
            .contains("main-draft")
    );
    c.tool(
        "write",
        json!({"path":extra.join("new.txt"),"content":"no"}),
    );
    c.status(&c.update("tool_call"), "failed");
    c.tool(
        "spawn_agent",
        json!({"description":"只读检查","prompt":"检查附加目录"}),
    );
    let spawn = c.update("tool_call");
    let (wait, worker, initial) = c.wait_for_worker(&spawn);
    check(&initial["messages"]);
    let calls = [
        function_call("read", json!({"path":file})),
        function_call("search", json!({"path":extra,"pattern":"disk"})),
        function_call("glob", json!({"path":extra,"pattern":"*.txt"})),
        function_call("read", json!({"path":c.root.join("private.txt")})),
    ];
    Client::reply_message(
        worker,
        json!({"role":"assistant","content":null,"tool_calls":calls}),
    );
    reply(&mut c, "worker-draft");
    let messages = c.tool(
        "write",
        json!({"path":extra.join("new.txt"),"content":"no"}),
    );
    let results: Vec<_> = messages
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["role"] == "tool")
        .collect();
    assert_eq!(results.len(), 4);
    for (result, expected) in
        results
            .iter()
            .zip(["worker-draft", "disk-version", "notes.txt", "工作区外"])
    {
        assert!(
            result["content"].as_str().unwrap().contains(expected),
            "{result}"
        );
    }
    let messages = c.answer("检查完成");
    assert!(messages.to_string().contains("子代理只可读取"));
    c.update("agent_message_chunk");
    c.status(&wait, "completed");
    c.answer("已完成");
    c.finished(4, "已完成");
    assert!(!extra.join("new.txt").exists());
}
