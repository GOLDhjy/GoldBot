//! 用本地回环模型核对真实工具审批。两个同名技能均在临时项目之外。
#[cfg(windows)]
mod native;

use std::path::{Path, PathBuf};

use goldbot_core::{ApprovalKind, ExternalFileOp, types::AssistMode};

use super::*;

fn skills(root: &Path) -> [PathBuf; 2] {
    ["项目规范", "个人规范"].map(|name| {
        let directory = root.join(name).join("整理文档");
        fs::create_dir_all(&directory).unwrap();
        let file = directory.join("SKILL.md");
        fs::write(&file, format!("# {name}\n保持简洁\n")).unwrap();
        file
    })
}

fn update(path: &Path) -> Value {
    tool(
        "update",
        json!({"path":path,"edits":[{"oldText":"保持简洁","newText":"保留示例"}]}),
    )
}

#[gpui_kit::test]
fn new_chats_do_not_reuse_drafts_with_external_access(cx: &mut TestAppContext) {
    let host = Fixture::start(cx);
    for mode in [2usize, 0] {
        let previous = host.window(cx, |w, cx| {
            w.click("mode", cx);
            w.click(("option", mode), cx);
            if mode == 2 {
                w.click("confirm-full", cx);
            }
            host.view.read(cx).active.clone()
        });
        host.until(cx, |d| !d.chat().unwrap().changing);
        host.window(cx, |w, cx| w.click("new", cx));
        host.ready(cx);
        cx.read(|cx| {
            let desk = host.view.read(cx);
            assert_ne!(desk.active, previous);
            assert_eq!(
                desk.chat().unwrap().handle.snapshot().settings.mode,
                AssistMode::Off
            );
        });
    }
    host.close(cx);
}

#[gpui_kit::test]
fn confirmed_default_reads_outside_then_asks_after_downgrade(cx: &mut TestAppContext) {
    let outside = std::env::temp_dir().join(format!("goldesk-access-{}", uuid::Uuid::new_v4()));
    let [a, b] = skills(&outside);
    let done = json!({"role":"assistant","content":"已处理"});
    let model = TestModel::new(vec![
        tool("read", json!({"path":a})),
        done.clone(),
        tool("read", json!({"path":b})),
        done,
    ]);
    let host = Fixture::first_launch(
        cx,
        Some(&model),
        goldbot_core::McpPolicy::Disabled,
        |_| {},
        true,
    );
    host.window(cx, |w, cx| {
        w.input("读取第一份", cx);
        w.click("send", cx);
    });
    host.until(cx, |d| {
        !d.chat().unwrap().busy() && !d.workspace.sessions.is_empty()
    });
    host.window(cx, |w, cx| {
        w.click("mode", cx);
        w.click(("option", 1usize), cx);
    });
    host.until(cx, |d| !d.chat().unwrap().changing);
    host.window(cx, |w, cx| {
        w.input("读取第二份", cx);
        w.click("send", cx);
    });
    host.until(cx, |d| !d.chat().unwrap().history.approvals.is_empty());
    host.window(cx, |w, cx| {
        assert!(matches!(
            host.view.read(cx).chat().unwrap().history.approvals[0].kind,
            ApprovalKind::ExternalFile {
                operation: ExternalFileOp::Read,
                ..
            }
        ));
        // 外部文件审批的第一个选项是拒绝，最后一个是仅本次允许。
        w.click(("decision", 0usize), cx);
    });
    host.until(cx, |d| !d.chat().unwrap().busy());
    host.close(cx);
    fs::remove_dir_all(outside).unwrap();
    let requests = model.requests();
    assert!(requests[1]["messages"].to_string().contains("# 项目规范"));
    assert!(!requests[3]["messages"].to_string().contains("# 个人规范"));
}

#[gpui_kit::test]
fn external_card_displays_real_paths_and_separates_directory_read_from_edits(
    cx: &mut TestAppContext,
) {
    let outside = std::env::temp_dir().join(format!("goldesk-files-{}", uuid::Uuid::new_v4()));
    let [a, b] = skills(&outside);
    let model = TestModel::new(vec![
        tool("read", json!({"path":a})),
        tool("glob", json!({"path":a.parent(),"pattern":"*.md"})),
        update(&a),
        tool("read", json!({"path":b})),
        update(&b),
        json!({"role":"assistant","content":"已处理"}),
    ]);
    let host = Fixture::open(cx, Some(&model));
    host.window(cx, |w, cx| {
        w.input("分别核对并修改两份技能说明", cx);
        w.click("send", cx);
    });
    for (path, operation, choice) in [
        (&a, ExternalFileOp::Read, 1usize),
        (&a, ExternalFileOp::Update, 0),
        (&b, ExternalFileOp::Read, 0),
        (&b, ExternalFileOp::Update, 2),
    ] {
        host.until(cx, |desk| {
            let chat = desk.chat().unwrap();
            assert!(!chat.history.last_failed(), "等待 {operation} 时任务失败");
            !chat.history.approvals.is_empty()
        });
        host.window(cx, |w, cx| {
            let chat = host.view.read(cx).chat().unwrap();
            let req = chat.history.approvals.first().unwrap();
            assert_eq!(
                req.kind,
                ApprovalKind::ExternalFile {
                    operation,
                    target: path.canonicalize().unwrap(),
                    directory: path.parent().unwrap().canonicalize().unwrap(),
                    write: operation.is_write(),
                }
            );
            let detail = w.find("external-paths");
            let label = detail.label().unwrap();
            assert!(
                label.contains(
                    &goldbot_core::paths::display_path(&path.canonicalize().unwrap())
                        .display()
                        .to_string()
                )
            );
            assert!(label.contains("授权目录") && !label.contains("保持简洁"));
            assert!(w.try_find(("decision", 3usize)).is_none());
            w.click(("decision", choice), cx);
        });
    }
    host.until(cx, |d| !d.chat().unwrap().busy());
    assert_eq!(fs::read_to_string(&a).unwrap(), "# 项目规范\n保持简洁\n");
    assert_eq!(fs::read_to_string(&b).unwrap(), "# 个人规范\n保留示例\n");
    host.close(cx);
    fs::remove_dir_all(outside).unwrap();
    let requests = model.requests();
    assert_eq!(requests.len(), 6);
    assert!(requests[1]["messages"].to_string().contains("# 项目规范"));
    assert!(!requests[4]["messages"].to_string().contains("# 个人规范"));
}

#[gpui_kit::test]
fn shell_approval_is_single_use_in_chat_and_activity(cx: &mut TestAppContext) {
    let cmd = "echo checked >> project-check.txt";
    let shell = tool("shell", json!({"command":cmd}));
    let done = json!({"role":"assistant","content":"已处理"});
    let model = TestModel::new(vec![shell.clone(), done.clone(), shell, done]);
    let host = Fixture::open(cx, Some(&model));
    let cwd = cx.read(|cx| host.view.read(cx).chat().unwrap().handle.cwd().to_owned());
    let marker = cwd.join("project-check.txt");
    let mut approved = Vec::new();
    for (round, (prompt, decision)) in [("运行一次检查", 1usize), ("再次运行同一检查", 0)]
        .into_iter()
        .enumerate()
    {
        host.window(cx, |w, cx| {
            w.input(prompt, cx);
            w.click("send", cx);
        });
        host.until(cx, |d| !d.chat().unwrap().history.approvals.is_empty());
        host.window(cx, |w, cx| {
            let chat = host.view.read(cx).chat().unwrap();
            assert_eq!(chat.handle.snapshot().settings.mode, AssistMode::Off);
            assert_eq!(
                chat.history.approvals[0].kind,
                ApprovalKind::ShellCommand {
                    command: cmd.into(),
                    cwd: Some(cwd.clone()),
                    once_only: true,
                }
            );
            if round == 1 {
                w.click("activity", cx);
            }
            let detail = w.find("command-detail");
            let label = detail.label().unwrap();
            assert!(label.contains(cmd));
            assert!(
                label.contains(
                    &goldbot_core::paths::display_path(&cwd)
                        .display()
                        .to_string()
                )
            );
            assert!(label.contains("当前账户") && label.contains("项目外文件"));
            assert!(w.find(("decision", 0usize)).visible());
            assert!(w.find(("decision", 1usize)).visible());
            assert!(w.try_find(("decision", 2usize)).is_none());
            assert!(w.try_find(("decision", 3usize)).is_none());
            assert_eq!(fs::read(&marker).unwrap_or_default(), approved);
            w.click(("decision", decision), cx);
        });
        host.until(cx, |d| !d.chat().unwrap().busy());
        let bytes = fs::read(&marker).unwrap();
        if round == 0 {
            assert!(!bytes.is_empty());
            approved = bytes;
        } else {
            assert_eq!(bytes, approved, "拒绝后命令不得再次执行");
        }
    }
    host.close(cx);
    assert_eq!(model.requests().len(), 4);
}
