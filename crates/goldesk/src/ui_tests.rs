//! GPUI Kit 的内存窗口走正式渲染、键盘和鼠标路径，不需要桌面会话或远程模型。
mod activity;
mod archive;
mod attachments;
#[cfg(windows)]
mod compaction_native;
mod composer;
mod external_files;
mod find;
mod links;
mod memory;
mod mermaid;
mod project_editor;
mod rename;
mod scrollbar;
mod servers;
mod splitter;
mod todo;
#[cfg(all(windows, target_arch = "x86_64"))]
mod update;
mod usage;
mod worker_chat;
mod workers;
mod worktree;

use serde_json::{Value, json};
use std::{
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::TcpListener,
    sync::{
        Mutex, MutexGuard,
        atomic::{AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use goldbot_core::{CoreConfig, CoreEngine, CoreEvent, HistoryItem, TurnStatus};
use gpui_kit::{
    App, AppContext, Context, Entity, ScrollDelta, SharedString, TestAppContext, Window,
    WindowHandle, base::Root, point, px, size, test::TestWindowExt,
};

use crate::{Goldesk, Launch};

mod project_and_tools;
mod question;
mod queue;
mod recovery;
mod restore;

const MOVE_TO_END: &str = if cfg!(target_os = "macos") {
    "cmd-down"
} else {
    "ctrl-end"
};

struct Fixture {
    view: Entity<Goldesk>,
    handle: WindowHandle<Root>,
    root: std::path::PathBuf,
}

impl Fixture {
    fn start(cx: &mut TestAppContext) -> Self {
        Self::open(cx, None)
    }

    fn open(cx: &mut TestAppContext, model: Option<&TestModel>) -> Self {
        Self::open_configured(cx, model, goldbot_core::McpPolicy::Disabled, |_| {})
    }

    fn open_configured(
        cx: &mut TestAppContext,
        model: Option<&TestModel>,
        mcp: goldbot_core::McpPolicy,
        setup: impl FnOnce(&std::path::Path),
    ) -> Self {
        Self::first_launch(cx, model, mcp, setup, false)
    }

    fn first_launch(
        cx: &mut TestAppContext,
        model: Option<&TestModel>,
        mcp: goldbot_core::McpPolicy,
        setup: impl FnOnce(&std::path::Path),
        confirm: bool,
    ) -> Self {
        // 并行测试可能在同一个系统时钟刻度启动，独占创建目录避免相互清理。
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let root = loop {
            let path = std::env::temp_dir().join(format!(
                "goldesk-ui-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            match fs::create_dir(&path) {
                Ok(()) => break path,
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => panic!("创建桌面测试目录失败: {e}"),
            }
        };
        let project = root.join("测试工作区");
        fs::create_dir_all(&project).unwrap();
        fs::create_dir(root.join("data")).unwrap();
        setup(&root);
        Self::launch(
            cx,
            root,
            model,
            mcp,
            Launch {
                project: Some(project),
                session: None,
            },
            Some(confirm),
        )
    }

    fn launch(
        cx: &mut TestAppContext,
        root: std::path::PathBuf,
        model: Option<&TestModel>,
        mcp: goldbot_core::McpPolicy,
        launch: Launch,
        decision: Option<bool>,
    ) -> Self {
        let engine = CoreEngine::start(CoreConfig::with_data_dir(root.join("data")))
            .unwrap()
            .without_user_mcp();
        if let Some(model) = model {
            model.configure(&engine);
        }
        let mut view = None;
        // 会话存储与事件由独立 Tokio 引擎唤醒。
        cx.executor().allow_parking();
        cx.update(gpui_kit::init);
        let handle = cx.open_window(
            size(px(1260.), px(820.)),
            |window, cx: &mut Context<Root>| {
                let desk = cx.new(|cx| Goldesk::new(engine, launch, mcp, window, cx));
                view = Some(desk.clone());
                Root::new(desk, window, cx)
            },
        );
        let host = Self {
            view: view.unwrap(),
            handle,
            root,
        };
        host.until(cx, |d| {
            d.permissions.prompt.is_some() || !d.workspace.loading
        });
        if let Some(yes) = decision {
            assert!(cx.read(|cx| host.view.read(cx).chat().is_none()));
            host.window(cx, |w, cx| {
                w.click(if yes { "confirm-full" } else { "decline-full" }, cx)
            });
        } else {
            assert!(cx.read(|cx| host.view.read(cx).permissions.prompt.is_none()));
        }
        host.ready(cx);
        host
    }
    fn ready(&self, cx: &mut TestAppContext) {
        self.until(cx, |desk| !desk.workspace.loading);
        cx.read(|cx| {
            let desk = self.view.read(cx);
            assert!(desk.chat().is_some(), "{:?}", desk.ui.notice);
        });
    }

    #[track_caller]
    fn until(&self, cx: &mut TestAppContext, check: impl Fn(&Goldesk) -> bool) {
        let start = Instant::now();
        loop {
            cx.run_until_parked();
            if cx.read(|cx| check(self.view.read(cx))) {
                break;
            }
            assert!(start.elapsed() < Duration::from_secs(8), "等待桌面事件超时");
            std::thread::sleep(Duration::from_millis(2));
        }
        self.window(cx, |w, cx| w.render_frame(cx));
    }
    fn window<R>(
        &self,
        cx: &mut TestAppContext,
        action: impl FnOnce(&mut Window, &mut App) -> R,
    ) -> R {
        cx.update_window(self.handle.into(), |_, w, cx| action(w, cx))
            .unwrap()
    }
    fn shutdown(&self, cx: &mut TestAppContext) {
        let engine = cx.read(|cx| self.view.read(cx).engine.clone());
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        rt.block_on(engine.shutdown());
        // GPUI 测试调度器可以在退出回调第一次轮询前超时。重开或清理前显式等到写入完成。
        cx.run_until_parked();
        let saved = self.window(cx, |_, cx| {
            self.view.update(cx, |desk, cx| desk.finish_saving(cx))
        });
        rt.block_on(saved).unwrap();
    }

    fn close(self, cx: &mut TestAppContext) {
        self.shutdown(cx);
        cx.quit();
        let path = self.root;
        drop(self.view);
        cx.update(|_| ());
        cx.run_until_parked();
        assert!(path.join("data/goldesk.json").is_file());
        fs::remove_dir_all(&path).unwrap();
    }
}

#[gpui_kit::test]
fn external_commit_refreshes_history_and_next_turn_without_losing_draft(cx: &mut TestAppContext) {
    use crate::timeline::Line;
    let model = TestModel::new(vec![
        json!({"role":"assistant","content":"桌面首轮"}),
        json!({"role":"assistant","content":"终端续聊"}),
        json!({"role":"assistant","content":"桌面继续"}),
    ]);
    let host = Fixture::open(cx, Some(&model));
    host.window(cx, |w, cx| {
        w.input("开始测试", cx);
        w.click("send", cx);
    });
    host.until(cx, |d| {
        !d.chat().unwrap().busy() && d.workspace.sessions.len() == 1
    });
    let original = host.window(cx, |w, cx| {
        w.input("保留这条草稿", cx);
        host.view.read(cx).chat().unwrap().handle.clone()
    });
    let other = CoreEngine::start(CoreConfig::with_data_dir(host.root.join("data"))).unwrap();
    model.configure(&other);
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap();
    rt.block_on(async {
        let mut req = goldbot_core::OpenSessionRequest::terminal(original.cwd(), true, false);
        req.policy.mcp = goldbot_core::McpPolicy::Disabled;
        let mut terminal = other.open_session(original.id().into(), req).await.unwrap();
        terminal.handle.submit_text("我在测试").await.unwrap();
        loop {
            let event = tokio::time::timeout(Duration::from_secs(5), terminal.events.recv())
                .await
                .unwrap()
                .unwrap();
            if let CoreEvent::TurnFinished { status, .. } = event {
                assert_eq!(status, TurnStatus::Completed);
                break;
            }
        }
        terminal.handle.close().await.unwrap();
    });
    host.until(cx, |d| matches!(d.chat().unwrap().history.lines.last(), Some(Line::Assistant(s)) if s == "终端续聊"));
    host.window(cx, |w, cx| {
        let chat = host.view.read(cx).chat().unwrap();
        assert_eq!(chat.handle.id(), original.id());
        assert!(!chat.stale && !chat.activity.unread);
        assert_eq!(chat.input.read(cx).value().as_str(), "保留这条草稿");
        w.click("send", cx);
    });
    host.until(cx, |d| !d.chat().unwrap().busy() && matches!(d.chat().unwrap().history.lines.last(), Some(Line::Assistant(s)) if s == "桌面继续"));
    host.window(cx, |w, cx| {
        host.view.update(cx, |desk, cx| desk.new_thread(w, cx))
    });
    host.ready(cx);
    rt.block_on(async {
        other
            .rename_session(original.id().into(), "后台标题".into())
            .await
            .unwrap();
        other.shutdown().await;
    });
    host.until(cx, |d| {
        d.chats[original.id()].activity.unread
            && d.workspace
                .sessions
                .iter()
                .any(|s| s.title.as_deref() == Some("后台标题"))
    });
    cx.read(|cx| assert_ne!(host.view.read(cx).active.as_deref(), Some(original.id())));
    host.close(cx);
    let requests = model.requests();
    assert_eq!(requests.len(), 3);
    let messages = requests[2]["messages"].as_array().unwrap();
    assert_eq!(messages[messages.len() - 2]["content"], "终端续聊");
    assert_eq!(messages.last().unwrap()["content"], "保留这条草稿");
}

#[gpui_kit::test]
fn desktop_starters_drafts_and_compact_layout(cx: &mut TestAppContext) {
    let host = Fixture::start(cx);
    host.window(cx, |w, cx| {
        let send = w.find("send");
        assert!(send.visible());
        assert!(send.bounds().top() > px(690.) && send.bounds().bottom() <= px(820.));
        w.click(("starter", 0usize), cx);
        let chat = host.view.read(cx).chat().unwrap();
        assert!(chat.input.read(cx).value().contains("项目"));
        assert_eq!(
            chat.input.read(cx).cursor(),
            chat.input.read(cx).value().len()
        );
        w.click("new", cx);
    });
    host.ready(cx);
    host.window(cx, |w, cx| {
        let desk = host.view.read(cx);
        assert_eq!(desk.chats.len(), 2);
        assert!(desk.chat().unwrap().input.read(cx).value().is_empty());
        w.input("第二个会话的草稿", cx);
        w.click("theme", cx);
        w.click("automations", cx);
        assert!(host.view.read(cx).automations.visible);
        w.press("escape", cx);
    });
    cx.simulate_window_resize(host.handle.into(), size(px(620.), px(500.)));
    host.window(cx, |w, cx| {
        w.render_frame(cx);
        assert!(!host.view.read(cx).automations.visible);
        let send = w.find("send");
        assert!(
            send.bounds().right() <= px(620.) && send.bounds().bottom() <= px(500.),
            "{:?}",
            send.bounds()
        );
        assert!(w.find("model").bounds().size.width >= px(40.));
        w.click("review", cx);
        assert!(host.view.read(cx).chat().unwrap().show_review);
        w.press("ctrl-j", cx);
        assert!(!host.view.read(cx).chat().unwrap().show_review);
        w.click("settings", cx);
        assert!(host.view.read(cx).ui.settings.is_some());
        w.press("escape", cx);
        assert!(host.view.read(cx).ui.settings.is_none());
    });
    host.close(cx);
}

#[gpui_kit::test]
fn popup_menus_follow_their_buttons_without_moving_the_composer(cx: &mut TestAppContext) {
    use crate::composer::Menu;
    let host = Fixture::start(cx);
    for (width, height) in [(1260., 820.), (620., 500.)] {
        cx.simulate_window_resize(host.handle.into(), size(px(width), px(height)));
        host.window(cx, |w, cx| {
            w.render_frame(cx);
            let send = w.find("send").bounds();
            let mut buttons = vec![
                ("mode", Menu::Mode),
                ("actions", Menu::More),
                ("model", Menu::Model),
                ("workspace", Menu::Workspace),
                ("thread-settings", Menu::Thread),
                ("open-in", Menu::Open),
                ("pick-project", Menu::Project),
            ];
            if !host
                .view
                .read(cx)
                .chat()
                .unwrap()
                .handle
                .snapshot()
                .settings
                .backend
                .thought_levels()
                .is_empty()
            {
                buttons.push(("think", Menu::Thinking));
            }
            for (id, menu) in buttons {
                let trigger = w.find(id).bounds();
                w.click(id, cx);
                assert_eq!(host.view.read(cx).ui.menu, Some(menu));
                assert_eq!(send, w.find("send").bounds(), "{id}");
                let popup = w.find("popup").bounds();
                assert!(
                    popup.size.width >= px(150.)
                        && popup.size.width <= px(330.)
                        && popup.size.height > px(25.),
                    "{id} {popup:?}"
                );
                assert!(
                    popup.left() >= px(0.)
                        && popup.right() <= px(width)
                        && popup.top() >= px(0.)
                        && popup.bottom() <= px(height),
                    "{id} {popup:?}"
                );
                if menu == Menu::Model {
                    let footer = w.find("configure-model").bounds();
                    assert!(footer.bottom() <= popup.bottom() && footer.top() >= popup.top());
                    assert!(
                        w.try_find(("refresh-models", 0usize)).is_none(),
                        "模型下拉菜单不应包含刷新按钮"
                    );
                }
                if matches!(menu, Menu::Mode | Menu::Thinking) {
                    assert!(
                        popup.bottom() <= trigger.top() && trigger.top() - popup.bottom() < px(10.),
                        "{id} {popup:?} {trigger:?}"
                    );
                }
                w.click(id, cx);
                assert!(host.view.read(cx).ui.menu.is_none(), "重复点击未关闭 {id}");
            }
            w.click("mode", cx);
            w.click("model", cx);
            assert_eq!(host.view.read(cx).ui.menu, Some(Menu::Model));
            w.press("escape", cx);
            assert!(host.view.read(cx).ui.menu.is_none());
        });
    }
    host.close(cx);
}

#[gpui_kit::test]
fn model_id_allows_typing_and_preset_selection(cx: &mut TestAppContext) {
    let host = Fixture::start(cx);
    host.window(cx, |w, cx| {
        w.click("settings", cx);
        w.click(("setting", 1usize), cx);
        let (select_all, copy) = if cfg!(target_os = "macos") {
            ("cmd-a", "cmd-c")
        } else {
            ("ctrl-a", "ctrl-c")
        };
        let read_id = |w: &mut Window, cx: &mut App| {
            w.click("model-id", cx);
            w.press(select_all, cx);
            w.press(copy, cx);
            cx.read_from_clipboard().unwrap().text().unwrap()
        };
        let providers = host.view.read(cx).engine.provider_settings();
        for (i, provider) in providers.iter().enumerate() {
            w.click(("provider", i), cx);
            assert!(
                w.try_find(("refresh-models", i)).is_none(),
                "{}",
                provider.name
            );
            w.click("model-id", cx);
            w.press(select_all, cx);
            w.input("Gateway/Test-Next", cx);
            assert_eq!(read_id(w, cx), "Gateway/Test-Next", "{}", provider.name);
            w.click(("preset", 0usize), cx);
            assert_eq!(read_id(w, cx), provider.models[0], "{}", provider.name);
        }
    });
    host.close(cx);
}

#[gpui_kit::test]
fn popup_choices_update_the_active_session_without_sending(cx: &mut TestAppContext) {
    use goldbot_core::types::AssistMode;
    let host = Fixture::start(cx);
    host.window(cx, |w, cx| {
        w.input("菜单选择保留草稿", cx);
        w.click("mode", cx);
        w.click(("option", 0usize), cx);
        assert!(host.view.read(cx).ui.menu.is_none());
    });
    host.until(cx, |desk| !desk.chat().unwrap().changing);
    let level = host.window(cx, |w, cx| {
        let settings = host
            .view
            .read(cx)
            .chat()
            .unwrap()
            .handle
            .snapshot()
            .settings;
        assert_eq!(settings.mode, AssistMode::Plan);
        let levels = settings.backend.thought_levels();
        if let Some(index) = levels
            .iter()
            .position(|&effort| Some(effort) != settings.backend.thought_level())
        {
            w.click("think", cx);
            w.click(("option", index), cx);
            assert!(host.view.read(cx).ui.menu.is_none());
            Some(levels[index])
        } else {
            None
        }
    });
    host.until(cx, |desk| !desk.chat().unwrap().changing);
    host.window(cx, |w, cx| {
        let chat = host.view.read(cx).chat().unwrap();
        if let Some(level) = level {
            assert_eq!(
                chat.handle.snapshot().settings.backend.thought_level(),
                Some(level)
            );
        }
        assert!(chat.history.lines.is_empty() && !chat.busy());
        assert_eq!(chat.input.read(cx).value().as_str(), "菜单选择保留草稿");
        w.click("model", cx);
        w.click("theme", cx);
        assert!(host.view.read(cx).ui.menu.is_none());
        w.click("model", cx);
        w.click("configure-model", cx);
        assert!(host.view.read(cx).ui.settings.is_some());
        w.press("escape", cx);
        assert!(host.view.read(cx).ui.settings.is_none());
    });
    host.close(cx);
}

#[gpui_kit::test]
fn popup_keyboard_selection_and_ime_keep_the_draft(cx: &mut TestAppContext) {
    use goldbot_core::types::AssistMode;
    use gpui_kit::{ElementInputHandler, test::TestInput};

    let host = Fixture::start(cx);
    host.window(cx, |w, cx| {
        w.input("保留中文草稿", cx);
        w.click("mode", cx);
        w.press("enter", cx);
        let desk = host.view.read(cx);
        assert!(desk.ui.menu.is_none());
        let chat = desk.chat().unwrap();
        assert!(!chat.busy() && chat.history.lines.is_empty());
        assert_eq!(chat.input.read(cx).value().as_str(), "保留中文草稿");
        assert_eq!(chat.handle.snapshot().settings.mode, AssistMode::Off);
        w.click("mode", cx);
        w.press("up", cx);
        w.press("enter", cx);
        assert!(host.view.read(cx).ui.menu.is_none());
    });
    host.until(cx, |desk| !desk.chat().unwrap().changing);
    host.window(cx, |w, cx| {
        let chat = host.view.read(cx).chat().unwrap();
        assert_eq!(chat.handle.snapshot().settings.mode, AssistMode::Plan);
        let input = chat.input.clone();
        w.click("model", cx);
        w.press("up", cx);
        w.press("escape", cx);
        assert!(host.view.read(cx).ui.menu.is_none());

        // 模拟输入法预编辑和提交，确保选词不会切换权限或发送消息。
        w.click("mode", cx);
        let bounds = w.find("composer-input").bounds();
        let mut ime = TestInput::new(ElementInputHandler::new(bounds, input.clone()), w);
        ime.compose_text(None, "zhong", Some(5..5), cx);
        assert!(input.read(cx).is_composing());
        w.press("down", cx);
        assert!(input.read(cx).is_composing());
        TestInput::new(ElementInputHandler::new(bounds, input.clone()), w).commit_text("中", cx);
        assert!(!input.read(cx).is_composing());
        assert_eq!(input.read(cx).value().as_str(), "保留中文草稿中");
    });
    // 输入处理器直接提交文本，Change 订阅在窗口更新结束后才执行。
    cx.run_until_parked();
    cx.read(|cx| {
        assert!(host.view.read(cx).ui.menu.is_none());
        let chat = host.view.read(cx).chat().unwrap();
        assert_eq!(chat.handle.snapshot().settings.mode, AssistMode::Plan);
        assert!(chat.history.lines.is_empty() && !chat.busy());
    });
    host.close(cx);
}

fn open_skill_library(host: &Fixture, cx: &mut TestAppContext) {
    let ready = |d: &Goldesk| d.ui.settings.as_ref().is_some_and(|s| !s.busy());
    host.window(cx, |w, cx| w.click("plugins-link", cx));
    host.until(cx, ready);
    host.window(cx, |w, cx| w.click("tab-skills", cx));
    host.until(cx, ready);
}

#[gpui_kit::test]
fn skill_library_keeps_the_rail_filters_and_edits_only_project_skills(cx: &mut TestAppContext) {
    let host = Fixture::start(cx);
    let root = host.root.join("测试工作区");
    let stored = root.join(".agents/skills/goldesk-sample/SKILL.md");
    let settled = |d: &Goldesk| {
        d.ui.settings
            .as_ref()
            .is_some_and(|s| s.is_plugins() && !s.busy())
    };
    host.window(cx, |w, cx| w.input("保留这份草稿", cx));
    open_skill_library(&host, cx);
    host.window(cx, |w, cx| {
        assert!(w.find("new").visible());
        assert!(w.try_find("save-skill").is_none());
        w.click("plugin-add", cx);
        w.click("new-skill", cx);
        w.input("goldesk-sample", cx);
        w.click("skill-description", cx);
        w.input("用来检查搜索过滤", cx);
        w.click("skill-body", cx);
        w.input("先阅读变更", cx);
        w.click("save-skill", cx);
    });
    host.until(cx, settled);
    let source = fs::read_to_string(&stored).unwrap();
    assert!(
        source.contains("先阅读变更") && source.contains("检查搜索过滤"),
        "{source}"
    );
    host.window(cx, |w, cx| {
        w.click("skill-search", cx);
        w.input("检查搜索过滤", cx);
        assert!(w.find(("skill", 0usize)).visible());
        assert!(w.try_find(("skill", 1usize)).is_none());
        w.click(("skill", 0usize), cx);
        assert!(w.try_find("skill-description").is_none());
        w.click("skill-body", cx);
        w.press(MOVE_TO_END, cx);
        w.input("再给出建议", cx);
        w.click("save-skill", cx);
    });
    host.until(cx, settled);
    assert!(fs::read_to_string(&stored).unwrap().contains("再给出建议"));
    host.window(cx, |w, cx| w.click(("toggle-skill", 0usize), cx));
    host.until(cx, settled);
    assert!(stored.with_file_name("SKILL.md.disabled").exists());
    host.window(cx, |w, cx| w.click(("toggle-skill", 0usize), cx));
    host.until(cx, settled);
    assert!(stored.exists());
    cx.simulate_window_resize(host.handle.into(), size(px(620.), px(500.)));
    host.window(cx, |w, cx| {
        w.render_frame(cx);
        w.click("plugin-add", cx);
        assert!(w.find("new-skill").bounds().right() <= px(620.));
        w.click("new-skill", cx);
        assert!(w.find("save-skill").bounds().bottom() <= px(500.));
        w.press("escape", cx);
        assert!(host.view.read(cx).showing_plugins());
        w.press("escape", cx);
        assert!(host.view.read(cx).ui.settings.is_none());
        assert_eq!(
            host.view
                .read(cx)
                .chat()
                .unwrap()
                .input
                .read(cx)
                .value()
                .as_str(),
            "保留这份草稿"
        );
    });
    host.close(cx);
}

#[gpui_kit::test]
fn skill_details_fill_at_the_end_without_submitting(cx: &mut TestAppContext) {
    let host = Fixture::start(cx);
    let project = host.root.join("第二个工作区");
    for name in ["special-skill-alpha", "special-skill-beta"] {
        let dir = project.join(".codex/skills").join(name);
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("SKILL.md"),
            format!("---\nname: {name}\ndescription: QA 测试技能\n---\n\n请先说明检查结果。"),
        )
        .unwrap();
    }
    host.window(cx, |w, cx| {
        host.view
            .update(cx, |desk, cx| desk.open(project, None, w, cx))
    });
    host.ready(cx);
    open_skill_library(&host, cx);
    host.window(cx, |w, cx| {
        w.click("skill-search", cx);
        w.input("SPECIAL-SKILL-", cx);
        let a = w.find(("skill", 0usize)).bounds();
        let b = w.find(("skill", 1usize)).bounds();
        assert!(a.top() == b.top() && a.right() < b.left());
    });
    cx.simulate_window_resize(host.handle.into(), size(px(620.), px(500.)));
    host.window(cx, |w, cx| {
        w.render_frame(cx);
        let a = w.find(("skill", 0usize)).bounds();
        let b = w.find(("skill", 1usize)).bounds();
        assert!(a.bottom() < b.top() && a.left() == b.left());
        w.click(("skill", 0usize), cx);
        w.click("use-skill", cx);
        let chat = host.view.read(cx).chat().unwrap();
        assert!(chat.input.read(cx).value().starts_with("$special-skill-"));
        assert_eq!(
            chat.input.read(cx).cursor(),
            chat.input.read(cx).value().len()
        );
        assert!(chat.history.lines.is_empty() && !chat.busy());
        w.input("补充信息", cx);
        assert!(
            host.view
                .read(cx)
                .chat()
                .unwrap()
                .input
                .read(cx)
                .value()
                .ends_with(" 补充信息")
        );
    });
    host.close(cx);
}

#[gpui_kit::test]
fn completion_list_stays_on_screen_above_a_long_draft(cx: &mut TestAppContext) {
    use crate::composer::Menu;
    let host = Fixture::start(cx);
    let root = host.root.join("测试工作区");
    for i in 0..10 {
        fs::write(root.join(format!("sample{i}.rs")), "").unwrap();
    }
    cx.simulate_window_resize(host.handle.into(), size(px(620.), px(500.)));
    host.window(cx, |w, cx| {
        w.render_frame(cx);
        w.input("1\n2\n3\n4\n5\n6\n7\n8\n@sample", cx);
    });
    host.until(cx, |desk| {
        desk.ui.menu == Some(Menu::Files) && desk.ui.suggestions.has_choices()
    });
    host.window(cx, |w, cx| {
        let popup = w.find("suggestions").bounds();
        assert!(
            popup.top() >= px(0.)
                && popup.bottom() < w.find("send").bounds().top()
                && popup.left() >= px(0.)
                && popup.right() <= px(620.),
            "{popup:?}"
        );
        w.click(("suggestion", 0usize), cx);
        let chat = host.view.read(cx).chat().unwrap();
        assert!(chat.input.read(cx).value().ends_with("@sample0.rs "));
    });
    host.close(cx);
}

#[gpui_kit::test]
fn project_mentions_replace_only_the_token_and_never_send(cx: &mut TestAppContext) {
    use crate::composer::Menu;
    let host = Fixture::start(cx);
    let project = host.root.join("测试工作区");
    fs::create_dir(project.join("src")).unwrap();
    fs::write(project.join("src/界面 示例.rs"), "不要直接发送附件内容").unwrap();
    fs::write(project.join("src/界面二.rs"), "另一份文件").unwrap();
    host.window(cx, |w, cx| w.input("比较 @界面", cx));
    host.until(cx, |desk| {
        desk.ui.menu == Some(Menu::Files) && desk.ui.suggestions.has_choices()
    });
    host.window(cx, |w, cx| {
        assert!(w.find(("suggestion", 0usize)).visible());
        w.press("down", cx);
        w.press("enter", cx);
        let desk = host.view.read(cx);
        let chat = desk.chat().unwrap();
        assert!(desk.ui.menu.is_none());
        assert_eq!(chat.input.read(cx).value().as_str(), "比较 @src/界面二.rs ");
        assert!(!chat.busy() && chat.history.lines.is_empty() && chat.files.is_empty());
        w.input("和 @示例", cx);
    });
    host.until(cx, |desk| {
        desk.ui.menu == Some(Menu::Files) && desk.ui.suggestions.has_choices()
    });
    host.window(cx, |w, cx| {
        w.press("tab", cx);
        let chat = host.view.read(cx).chat().unwrap();
        assert_eq!(
            chat.input.read(cx).value().as_str(),
            "比较 @src/界面二.rs 和 @\"src/界面 示例.rs\" "
        );
        w.input("@界面", cx);
        let field = host.view.read(cx).chat().unwrap().input.read(cx);
        let value = field.value();
        assert_eq!(
            value.as_str(),
            "比较 @src/界面二.rs 和 @\"src/界面 示例.rs\" @界面"
        );
        assert_eq!(field.cursor(), value.len());
    });
    host.until(cx, |desk| {
        desk.ui.menu == Some(Menu::Files) && desk.ui.suggestions.has_choices()
    });
    host.window(cx, |w, cx| {
        w.press("escape", cx);
        assert!(host.view.read(cx).ui.menu.is_none());
        w.input(" name@example.com", cx);
    });
    cx.run_until_parked();
    cx.read(|cx| assert!(host.view.read(cx).ui.menu.is_none()));
    host.close(cx);
}

#[gpui_kit::test]
fn slash_command_only_fills_the_prompt_and_escape_keeps_it(cx: &mut TestAppContext) {
    use crate::composer::Menu;
    let host = Fixture::start(cx);
    host.window(cx, |w, cx| w.input("/commi", cx));
    host.until(cx, |desk| {
        desk.ui.menu == Some(Menu::Commands) && desk.ui.suggestions.has_choices()
    });
    host.window(cx, |w, cx| {
        assert!(w.find(("suggestion", 0usize)).visible());
        w.press("escape", cx);
        assert!(host.view.read(cx).ui.menu.is_none());
        w.input("t", cx);
    });
    host.until(cx, |desk| {
        desk.ui.menu == Some(Menu::Commands) && desk.ui.suggestions.has_choices()
    });
    host.window(cx, |w, cx| {
        w.click(("suggestion", 0usize), cx);
        let desk = host.view.read(cx);
        let chat = desk.chat().unwrap();
        assert_eq!(chat.input.read(cx).value().as_str(), "/commit ");
        assert!(!chat.busy() && chat.history.lines.is_empty());
        assert!(desk.ui.menu.is_none());
    });
    host.close(cx);
}

#[gpui_kit::test]
fn sent_user_message_copies_selection_or_original_text(cx: &mut TestAppContext) {
    let host = Fixture::start(cx);
    host.window(cx, |w, cx| {
        let id = host.view.read(cx).active.clone().unwrap();
        let original = "保留 **原文**\n你知道 `PRTGI` 吗？";
        let batch = vec![
            CoreEvent::TurnStarted {
                input: vec![HistoryItem::UserText {
                    text: original.into(),
                }],
            },
            CoreEvent::TurnFinished {
                final_reply: None,
                duration_ms: None,
                status: TurnStatus::Completed,
            },
        ];
        host.view
            .update(cx, |desk, cx| desk.receive(&id, batch, cx));
        w.render_frame(cx);

        let bounds = w.find(("user-text", 0usize)).bounds();
        let y = bounds.bottom() - px(10.);
        w.drag(
            point(bounds.left() + px(1.), y),
            point(bounds.right() - px(1.), y),
            cx,
        );
        let copy = if cfg!(target_os = "macos") {
            "cmd-c"
        } else {
            "ctrl-c"
        };
        w.press(copy, cx);
        assert_eq!(
            cx.read_from_clipboard().unwrap().text().unwrap(),
            "你知道 `PRTGI` 吗？"
        );
        w.click(("copy-user", 0usize), cx);
        assert_eq!(cx.read_from_clipboard().unwrap().text().unwrap(), original);
    });
    host.close(cx);
}

#[gpui_kit::test]
fn long_conversation_tracks_the_tail_until_the_reader_scrolls_up(cx: &mut TestAppContext) {
    let host = Fixture::start(cx);
    host.window(cx, |w, cx| {
        let id = host.view.read(cx).active.clone().unwrap();
        let mut batch = Vec::new();
        for i in 0..5000 {
            batch.push(CoreEvent::TurnStarted {
                input: vec![HistoryItem::UserText {
                    text: format!("第 {i} 轮"),
                }],
            });
            batch.push(CoreEvent::HistoryAppended(HistoryItem::AssistantText {
                text: "正文与 **Markdown**".into(),
            }));
            batch.push(CoreEvent::TurnFinished {
                final_reply: None,
                duration_ms: None,
                status: TurnStatus::Completed,
            });
        }
        host.view
            .update(cx, |desk, cx| desk.receive(&id, batch, cx));
        w.render_frame(cx);
        let scroll = host.view.read(cx).chat().unwrap().scroll.clone();
        assert_eq!(scroll.item_count(), 10001);
        assert!(scroll.logical_scroll_top().item_ix > 9900);
        w.scroll(
            SharedString::from(format!("messages-{id}")),
            ScrollDelta::Pixels(point(px(0.), px(480.))),
            cx,
        );
        assert!(!scroll.is_following_tail());
        let before = scroll.logical_scroll_top().item_ix;
        host.view.update(cx, |desk, cx| {
            desk.receive(
                &id,
                vec![CoreEvent::HistoryAppended(HistoryItem::AssistantText {
                    text: "追加正文".into(),
                })],
                cx,
            )
        });
        w.render_frame(cx);
        assert_eq!(scroll.logical_scroll_top().item_ix, before);
        w.click("to-end", cx);
        assert!(scroll.is_following_tail());
    });
    host.close(cx);
}

// 两个模拟宿主共享进程内模型注册表，串行设置回环地址，测试结束后停止服务。
pub(super) struct TestModel {
    _guard: MutexGuard<'static, ()>,
    url: String,
    server: thread::JoinHandle<Vec<Value>>,
}

impl TestModel {
    pub(super) fn new(responses: Vec<Value>) -> Self {
        Self::start(responses, None)
    }

    // 将指定请求交给测试，允许其余请求照常返回，避免用定时延迟模拟慢成员。
    fn start(
        responses: Vec<Value>,
        hold: Option<(usize, std::sync::mpsc::Sender<std::net::TcpStream>)>,
    ) -> Self {
        static LOCK: Mutex<()> = Mutex::new(());
        let guard = LOCK.lock().unwrap_or_else(|err| err.into_inner());
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = thread::spawn(move || {
            let mut requests = Vec::new();
            for reply in responses {
                let start = Instant::now();
                let stream = loop {
                    if let Ok((stream, _)) = listener.accept() {
                        break stream;
                    }
                    assert!(start.elapsed() < Duration::from_secs(12), "模型请求超时");
                    thread::sleep(Duration::from_millis(2));
                };
                stream.set_nonblocking(false).unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut stream = BufReader::new(stream);
                let mut length = 0;
                loop {
                    let mut line = String::new();
                    assert_ne!(stream.read_line(&mut line).unwrap(), 0);
                    if line.trim().is_empty() {
                        break;
                    }
                    if let Some(len) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        length = len.trim().parse().unwrap();
                    }
                }
                assert!((1..=4 * 1024 * 1024).contains(&length));
                let mut data = vec![0; length];
                stream.read_exact(&mut data).unwrap();
                requests.push(serde_json::from_slice(&data).unwrap());
                if reply.get("disconnect") == Some(&Value::Bool(true)) {
                    // 模拟服务端读完请求后、响应前断开。
                    continue;
                }
                if let Some((index, sender)) = &hold
                    && *index == requests.len()
                {
                    sender.send(stream.into_inner()).unwrap();
                } else {
                    Self::reply(stream.into_inner(), reply);
                }
            }
            requests
        });
        Self {
            _guard: guard,
            url,
            server,
        }
    }

    fn reply(mut stream: std::net::TcpStream, reply: Value) {
        let reason = if reply.get("tool_calls").is_some() {
            "tool_calls"
        } else {
            "stop"
        };
        let data = json!({"choices":[{"message":reply,"finish_reason":reason}]}).to_string();
        write!(stream,"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",data.len(),data).unwrap();
    }

    pub(super) fn configure(&self, engine: &CoreEngine) {
        engine
            .save_provider(
                "DeepSeek",
                "deepseek-flash",
                &self.url,
                Some("goldesk-local-test"),
            )
            .unwrap();
    }

    pub(super) fn requests(self) -> Vec<Value> {
        self.server.join().unwrap()
    }
}

fn tool(name: &str, args: Value) -> Value {
    json!({"role":"assistant","content":null,"tool_calls":[{
        "id":format!("call_{name}"),"type":"function","function":{"name":name,"arguments":args.to_string()}
    }]})
}

fn paste_bitmap(host: &Fixture, cx: &mut TestAppContext) -> String {
    use gpui_kit::{ClipboardItem, Image, ImageFormat};

    host.window(cx, |w, cx| {
        let mut bmp = vec![0; 54 + 2 * 4];
        bmp[..2].copy_from_slice(b"BM");
        bmp[2..6].copy_from_slice(&(62u32).to_le_bytes());
        bmp[10..14].copy_from_slice(&54u32.to_le_bytes());
        bmp[14..18].copy_from_slice(&40u32.to_le_bytes());
        bmp[18..22].copy_from_slice(&2u32.to_le_bytes());
        bmp[22..26].copy_from_slice(&1u32.to_le_bytes());
        bmp[26..30].copy_from_slice(&[1, 0, 32, 0]);
        let screenshot = Image::from_bytes(ImageFormat::Bmp, bmp);
        cx.write_to_clipboard(ClipboardItem::new_image(&screenshot));
        let paste = if cfg!(target_os = "macos") {
            "cmd-v"
        } else {
            "ctrl-v"
        };
        w.press(paste, cx);
    });
    host.until(cx, |desk| {
        let chat = desk.chat().unwrap();
        !chat.files.is_empty() || chat.history.notice.is_some()
    });
    cx.read(|cx| {
        let chat = host.view.read(cx).chat().unwrap();
        assert_eq!(chat.files.len(), 1, "{:?}", chat.history.notice);
        let file = &chat.files[0];
        let preview = file.preview.as_ref().unwrap();
        assert_eq!(preview.format, ImageFormat::Png);
        let goldbot_core::HistoryEvent::Image { image, .. } = &file.event else {
            panic!("粘贴截图应产生图片附件");
        };
        assert_eq!(preview.bytes, image.decode_bytes().unwrap());
        format!("data:image/png;base64,{}", image.base64_data())
    })
}

#[gpui_kit::test]
fn paste_bitmap_previews_and_sends_png(cx: &mut TestAppContext) {
    let model = TestModel::new(vec![json!({"role":"assistant","content":"收到截图"})]);
    let host = Fixture::open(cx, Some(&model));
    let expected = paste_bitmap(&host, cx);
    host.window(cx, |w, cx| {
        w.click(("draft-image", 0usize), cx);
        let large = w.find("preview-image").bounds();
        assert!(large.size.width > px(900.) && large.size.height > px(400.));
        w.press("enter", cx);
        w.press("ctrl-n", cx);
        assert!(w.find("preview-image").visible());
        w.press("escape", cx);
        assert!(w.try_find("preview-image").is_none());
        let chat = host.view.read(cx).chat().unwrap();
        assert_eq!(chat.files.len(), 1);
        assert!(!chat.busy());
        // Esc 返回输入框后，同一个回车键应当能正常发送图片。
        w.press("enter", cx);
    });
    host.until(cx, |desk| {
        let chat = desk.chat().unwrap();
        !chat.busy() && !chat.history.source_rows.is_empty()
    });
    host.window(cx, |w, cx| {
        let chat = host.view.read(cx).chat().unwrap();
        assert!(chat.files.is_empty());
        let row = chat.history.source_rows[0].0;
        w.input("下一条", cx);
        w.click(("sent-image", row), cx);
        assert!(w.find("preview-image").visible());
        w.click("close-image-preview", cx);
        assert!(w.try_find("preview-image").is_none());
        w.input("草稿", cx);
        let chat = host.view.read(cx).chat().unwrap();
        assert_eq!(chat.input.read(cx).value().as_str(), "下一条草稿");
        w.click(("sent-image", row), cx);
        w.click_at("image-overlay", point(px(8.), px(80.)), cx);
        assert!(w.try_find("preview-image").is_none());
    });
    host.close(cx);
    let requests = model.requests();
    let messages = requests[0]["messages"].as_array().unwrap();
    let parts = messages.last().unwrap()["content"].as_array().unwrap();
    assert!(
        parts
            .iter()
            .any(|part| part["image_url"]["url"] == expected)
    );
}

#[gpui_kit::test]
fn image_preview_keeps_the_history_dialog_open(cx: &mut TestAppContext) {
    use goldbot_core::{ImageInput, TurnHistory};

    use crate::{
        overlay::{self, Overlay},
        timeline::Timeline,
        worktree::WorktreeHistory,
    };

    let host = Fixture::start(cx);
    let history = Timeline::replay(vec![TurnHistory {
        duration_ms: None,
        status: TurnStatus::Completed,
        items: vec![HistoryItem::UserImage {
            image: ImageInput::from_rgba(1, 2, &[255; 8]).unwrap(),
        }],
    }]);
    let view = WorktreeHistory::new("saved".into(), history, host.root.clone());
    host.window(cx, |w, cx| {
        host.view.update(cx, |desk, cx| {
            overlay::show(desk, Overlay::WorktreeHistory(Box::new(view)), w, cx);
        });
        w.render_frame(cx);
        w.click(("sent-image", 0usize), cx);
        assert!(w.find("preview-image").visible());
    });
    cx.simulate_window_resize(host.handle.into(), size(px(620.), px(500.)));
    host.window(cx, |w, cx| {
        w.render_frame(cx);
        let image = w.find("preview-image").bounds();
        assert!(image.left() > px(0.) && image.right() < px(620.));
        assert!(image.top() > px(0.) && image.bottom() < px(500.));
        w.press("escape", cx);
        assert!(w.try_find("preview-image").is_none());
        assert!(w.find("worktree-history").visible());
        w.press("escape", cx);
        assert!(w.try_find("worktree-history").is_none());
    });
    host.close(cx);
}

#[gpui_kit::test]
fn interactive_edit_undo_question_and_reload_preserve_the_draft(cx: &mut TestAppContext) {
    use goldbot_core::types::AssistMode;
    let model = TestModel::new(vec![
        tool("write", json!({"path":"test.txt","content":"temporary"})),
        json!({"role":"assistant","content":"saved"}),
        tool(
            "question",
            json!({"text":"选择模式","options":["浅色","深色"],"allow_custom":true}),
        ),
        json!({"role":"assistant","content":"received"}),
    ]);
    let host = Fixture::open(cx, Some(&model));
    let handle = cx.read(|cx| host.view.read(cx).chat().unwrap().handle.clone());
    let file = handle.cwd().join("test.txt");
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    runtime.block_on(handle.set_mode(AssistMode::Off)).unwrap();
    host.window(cx, |w, cx| {
        w.input("请写入示例文件", cx);
        w.click("send", cx);
    });
    host.until(cx, |desk| {
        !desk.chat().unwrap().history.approvals.is_empty()
    });
    assert!(!file.exists());
    cx.read(|cx| {
        let chat = host.view.read(cx).chat().unwrap();
        assert_eq!(chat.history.waiting(), Some("等待你的批准"));
        assert!(chat.history.expanded.is_empty());
        let Some(crate::timeline::Line::Tools(steps)) = chat.history.lines.last() else {
            panic!("审批卡应关联当前的工具组");
        };
        assert!(chat.history.awaiting_approval(&steps[0]));
    });
    host.window(cx, |w, cx| w.click(("decision", 3usize), cx));
    host.until(cx, |desk| {
        !desk.chat().unwrap().busy() && desk.chat().unwrap().history.approvals.is_empty()
    });
    assert_eq!(fs::read_to_string(&file).unwrap(), "temporary");
    host.window(cx, |w, cx| {
        w.click("thread-settings", cx);
        w.click("preview-undo", cx);
    });
    host.until(cx, |desk| desk.ui.menu == Some(crate::composer::Menu::Undo));
    assert!(file.exists());
    host.window(cx, |w, cx| w.click("confirm-operation", cx));
    host.until(cx, |desk| !desk.chat().unwrap().busy());
    assert!(!file.exists());
    host.window(cx, |w, cx| {
        w.input("请提问", cx);
        w.click("send", cx);
    });
    host.until(cx, |desk| desk.chat().unwrap().history.question.is_some());
    cx.read(|cx| {
        let chat = host.view.read(cx).chat().unwrap();
        assert_eq!(chat.history.waiting(), Some("等待你的回答"));
    });
    host.window(cx, |w, cx| w.click(("answer", 1usize), cx));
    host.until(cx, |desk| !desk.chat().unwrap().busy());
    cx.read(|cx| {
        let chat = host.view.read(cx).chat().unwrap();
        assert_eq!(chat.history.waiting(), None);
        assert!(chat.progress_tick.is_none());
    });
    host.window(cx, |w, cx| {
        w.input("本地未发送的草稿", cx);
        w.click("thread-settings", cx);
        w.click("reload-history", cx);
        w.click("confirm-operation", cx);
    });
    host.ready(cx);
    cx.read(|cx|{
        let chat=host.view.read(cx).chat().unwrap();
        assert!(!chat.stale);
        assert_eq!(chat.handle.id(),handle.id());
        assert_eq!(chat.input.read(cx).value().as_str(),"本地未发送的草稿");
        assert!(matches!(chat.history.lines.last(),Some(crate::timeline::Line::Assistant(s)) if s=="received"));
    });
    assert!(!file.exists());
    host.window(cx, |w, cx| {
        w.click("thread-settings", cx);
        w.click("pin-thread", cx);
        assert!(
            host.view
                .read(cx)
                .workspace
                .prefs
                .pinned
                .contains(handle.id())
        );
        w.click("thread-settings", cx);
        w.click("archive-thread", cx);
        w.click("confirm-operation", cx);
        // 含草稿时，即使确认也应保留会话和未发送内容。
        assert!(host.view.read(cx).chat().is_some());
        host.view
            .read(cx)
            .chat()
            .unwrap()
            .input
            .clone()
            .update(cx, |s, cx| s.set_value("", w, cx));
        w.click("thread-settings", cx);
        w.click("archive-thread", cx);
        w.click("confirm-operation", cx);
    });
    host.until(cx, |desk| desk.active.is_none() && !desk.workspace.loading);
    assert!(cx.read(|cx| host.view.read(cx).workspace.prefs.pinned.is_empty()));
    host.close(cx);
    let requests = model.requests();
    let reply = requests.last().unwrap()["messages"]
        .as_array()
        .unwrap()
        .last()
        .unwrap();
    assert_eq!(reply["role"], "user");
    assert_eq!(reply["content"], "[回答]: 深色");
}
