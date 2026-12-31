//! 用本地回环模型核对真实工具审批。两个同名技能均在临时项目之外。
#[cfg(windows)]
mod native;

use std::path::{Path, PathBuf};

use goldbot_core::{ApprovalKind, types::AssistMode};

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
        (&a, "read", 1usize),
        (&a, "update", 0),
        (&b, "read", 0),
        (&b, "update", 2),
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
                    write: operation == "update",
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
