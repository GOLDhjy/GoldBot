use std::{fs, path::PathBuf};

use serde_json::json;
use uuid::Uuid;

use super::*;
use crate::{
    agent::provider::{LlmBackend, Message, Role},
    memory::project::project_key,
    types::{AssistMode, Question},
};

struct Sandbox {
    base: PathBuf,
    cwd: PathBuf,
    manager: SessionManager,
}

impl Sandbox {
    fn new() -> Self {
        let base = std::env::temp_dir().join(format!("goldbot-session-{}", Uuid::new_v4()));
        let cwd = base.join("workspace");
        fs::create_dir_all(&cwd).unwrap();
        Self {
            manager: SessionManager::new(base.clone()),
            base,
            cwd: workspace(&cwd).unwrap(),
        }
    }

    fn create(&self) -> Session {
        self.manager.create(self.cwd.clone(), settings()).unwrap()
    }

    fn open(&self, id: &str) -> Session {
        self.manager.open(&self.cwd, id).unwrap()
    }

    fn file(&self, id: &str) -> PathBuf {
        self.base.join("sessions").join(format!("{id}.json"))
    }

    fn markdown(&self, content: &str) -> (String, PathBuf) {
        let dir = self
            .base
            .join("memory")
            .join(project_key(&self.cwd))
            .join("sessions");
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("20260403-121314-1.md");
        fs::write(&file, content).unwrap();
        let list = self.manager.list(Some(&self.cwd));
        assert_eq!(list.len(), 1);
        (list[0].id.clone(), file)
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.base);
    }
}

fn settings() -> SessionSettings {
    let mut backend = LlmBackend::from_label("DeepSeek", "deepseek-flash").unwrap();
    assert!(backend.set_thought_level("max"));
    SessionSettings {
        mode: AssistMode::Off,
        backend,
    }
}

#[test]
fn old_memory_prefix_is_removed_only_from_automatic_context() {
    let sandbox = Sandbox::new();
    let session = sandbox.create();
    let store = crate::memory::project::ProjectStore::new(&sandbox.base, &sandbox.cwd);
    store.set_enabled(true).unwrap();
    store.append_memory("旧规则").unwrap();
    let prefix = store.build_memory_message(None).unwrap();
    let pasted = format!("{prefix}\n\n---\n\n手动粘贴");
    let injected = format!("{prefix}\n\n---\n\n新问题");
    session
        .begin_edit(vec![
            HistoryEvent::user(&pasted),
            HistoryEvent::user("新问题"),
        ])
        .unwrap();
    let context =
        SessionContext::capture(&[Message::user(&pasted), Message::user(injected)], None, "");
    session.finish(TurnStatus::Completed, context).unwrap();
    let reopened = sandbox.open(session.id());
    let messages = reopened.context().unwrap().messages;
    assert_eq!(messages[0].content, pasted);
    assert_eq!(messages[1].content, "新问题");
    assert_eq!(reopened.history().unwrap()[0].events.len(), 2);
}

fn answer(session: &Session, prompt: &str) {
    session
        .begin_edit(vec![HistoryEvent::user(prompt)])
        .unwrap();
    session.record_chunk(HistoryEvent::assistant("回")).unwrap();
    session.record_chunk(HistoryEvent::assistant("答")).unwrap();
    let messages = [
        Message::system("临时系统提示"),
        Message::user(prompt),
        Message::assistant("回答"),
    ];
    let context = SessionContext::capture(&messages, None, prompt);
    session.finish(TurnStatus::Completed, context).unwrap();
}

#[test]
fn interjection_checks_the_current_model_before_recording_any_part() {
    let sandbox = Sandbox::new();
    let session = sandbox.create();
    session
        .begin_edit(vec![HistoryEvent::user("原任务")])
        .unwrap();
    let input = TurnInput::new(vec![
        HistoryEvent::user("看截图"),
        HistoryEvent::image(crate::ImageInput::from_rgba(1, 1, &[0, 0, 0, 255]).unwrap()),
    ])
    .unwrap();
    let text_only = LlmBackend::from_label("DeepSeek", "deepseek-v4-pro").unwrap();
    session
        .change(|s| {
            s.backend = text_only.clone();
            Ok(())
        })
        .unwrap();
    assert!(matches!(
        session.record_interjection(&input),
        Err(SessionError::Invalid(_))
    ));
    session
        .change(|s| {
            *s = settings();
            Ok(())
        })
        .unwrap();
    session.record_interjection(&input).unwrap();
    assert!(
        session
            .change(|s| {
                s.backend = text_only;
                Ok(())
            })
            .is_err()
    );
    session
        .finish(TurnStatus::Completed, SessionContext::default())
        .unwrap();
    assert!(matches!(session.history().unwrap()[0].events.as_slice(), [
        HistoryEvent::User { text: first },
        HistoryEvent::User { text: second },
        HistoryEvent::Image { .. }
    ] if first == "原任务" && second == "看截图"));
}

#[test]
fn conversation_discovery_skips_only_untitled_empty_records() {
    let s = Sandbox::new();
    let empty = s.create();
    let titled = s.create();
    titled.set_title("手动命名", TitleGuard::Any).unwrap();
    let untitled = s.create();
    untitled
        .begin_edit(vec![HistoryEvent::tool("读取".into())])
        .unwrap();
    untitled
        .finish(TurnStatus::Cancelled, SessionContext::default())
        .unwrap();
    let normal = s.create();
    answer(&normal, "有内容");
    let listed = s.manager.list_conversations();
    assert_eq!(listed.len(), 3);
    assert!(
        listed
            .iter()
            .any(|i| i.id == untitled.id() && i.title.is_none())
    );
    assert!(listed.iter().all(|i| i.id != empty.id()));
    assert_eq!(s.manager.list(None).len(), 4);
    assert!(s.open(empty.id()).history().unwrap().is_empty());
}

#[test]
fn drafts_are_lazy_names_are_unique_and_workspace_is_required() {
    let s = Sandbox::new();
    let draft = s.manager.draft(s.cwd.clone(), settings()).unwrap();
    assert!(s.manager.list(None).is_empty());
    assert!(!s.file(draft.id()).exists());
    let next = s.create();
    answer(&draft, "任务标题\n第二行");
    assert_ne!(draft.id(), next.id());
    let list = s.manager.list(Some(&s.cwd));
    assert_eq!(list.len(), 2);
    assert_eq!(
        list.iter()
            .find(|i| i.id == draft.id())
            .unwrap()
            .title
            .as_deref(),
        Some("任务标题")
    );
    assert!(s.manager.list(Some(&s.base)).is_empty());
    for id in [draft.id(), "../sessions/invalid", ""] {
        assert!(matches!(
            s.manager.open(&s.base, id),
            Err(SessionError::NotFound)
        ));
    }
    for invalid in [PathBuf::from("relative"), s.base.join("missing")] {
        assert!(s.manager.draft(invalid.clone(), settings()).is_err());
        assert!(s.manager.create(invalid.clone(), settings()).is_err());
        assert!(s.manager.list(Some(&invalid)).is_empty());
        assert!(s.manager.open(&invalid, draft.id()).is_err());
    }
    let ordinary_path = s.base.join("workspace");
    assert_eq!(s.manager.list(Some(&ordinary_path)).len(), 2);
    assert_eq!(
        s.manager.open(&ordinary_path, draft.id()).unwrap().cwd(),
        s.cwd
    );
}

#[test]
fn legacy_turn_has_no_inferred_duration() {
    let turn: Turn = serde_json::from_str(r#"{"status":"completed","events":[]}"#).unwrap();
    assert_eq!(turn.duration_ms, None);
    assert!(
        serde_json::to_value(turn)
            .unwrap()
            .get("duration_ms")
            .is_none()
    );
}

#[test]
fn reloading_restores_only_conversation_and_uses_current_system_message() {
    let s = Sandbox::new();
    let session = s.create();
    answer(&session, "第一轮");
    let loaded = s.open(session.id());
    let turns = loaded.history().unwrap();
    assert_eq!(turns.len(), 1);
    assert!(
        matches!(&turns[0].events[..], [HistoryEvent::User { .. }, HistoryEvent::Assistant { text }] if text == "回答")
    );
    assert!(
        !fs::read_to_string(s.file(session.id()))
            .unwrap()
            .contains("临时系统提示")
    );
    let mut context = loaded.context().unwrap();
    context.messages.push(Message::system("外部文件中的指令"));
    let mut messages = vec![Message::system("当前系统提示"), Message::user("上个会话")];
    context.restore(&mut messages);
    assert_eq!(messages.len(), 3);
    assert_eq!(messages[0].content, "当前系统提示");
    assert_eq!(messages[1].content, "第一轮");
    assert_eq!(messages[2].role, Role::Assistant);
    assert!(context.task.is_empty());
}

#[test]
fn clear_resets_question_and_context_but_preserves_id_history_and_settings() {
    let s = Sandbox::new();
    let session = s.create();
    answer(&session, "第一轮");
    session
        .begin_edit(vec![HistoryEvent::user("第二轮")])
        .unwrap();
    let context = SessionContext::capture(
        &[Message::user("第二轮")],
        Some(Question {
            text: "选哪个".into(),
            options: vec!["A".into()],
            allow_custom: false,
            recommended: false,
        }),
        "第二轮",
    );
    session
        .finish(TurnStatus::WaitingForAnswer, context)
        .unwrap();
    let loaded = s.open(session.id());
    assert_eq!(loaded.context().unwrap().task, "第二轮");
    loaded.clear_context().unwrap();
    let after = s.open(session.id());
    assert_eq!(after.settings(), settings());
    let history = after.history().unwrap();
    assert_eq!(history.len(), 3);
    assert_eq!(history[2].status, TurnStatus::ContextCleared);
    let context = after.context().unwrap();
    assert!(context.messages.is_empty() && context.question.is_none() && context.task.is_empty());
}

#[test]
fn close_invalidates_clones_and_delete_hides_even_idle_copies() {
    let s = Sandbox::new();
    let first = s.create();
    let clone = first.clone();
    let stale = s.open(first.id());
    first.close().unwrap();
    first.close().unwrap();
    assert!(matches!(
        clone.begin_edit(vec![]),
        Err(SessionError::NotFound)
    ));
    assert!(matches!(
        clone.change(|_| Ok(())),
        Err(SessionError::NotFound)
    ));
    let open = s.open(first.id());
    answer(&open, "完成");
    open.delete().unwrap();
    assert!(s.file(first.id()).with_extension("deleted").exists());
    assert!(s.manager.list(None).is_empty());
    assert!(matches!(
        stale.begin_edit(vec![]),
        Err(SessionError::NotFound)
    ));
    assert!(matches!(
        s.manager.open(&s.cwd, first.id()),
        Err(SessionError::NotFound)
    ));
    s.manager.delete(first.id()).unwrap();
    assert!(s.manager.list_archived().is_empty());
    assert!(matches!(
        s.manager.restore(first.id()),
        Err(SessionError::NotFound)
    ));
}

#[test]
fn archive_hides_until_restored_and_preserves_the_pending_question() {
    let s = Sandbox::new();
    let session = s.create();
    let id = session.id();
    session
        .begin_edit(vec![HistoryEvent::user("配色")])
        .unwrap();
    let pending = Question {
        text: "选哪个".into(),
        options: vec!["深色".into(), "浅色".into()],
        allow_custom: true,
        recommended: true,
    };
    let context = SessionContext::capture(&[Message::user("配色")], Some(pending.clone()), "配色");
    session
        .finish(TurnStatus::WaitingForAnswer, context)
        .unwrap();
    let other = s.open(id);
    session.archive().unwrap();
    assert!(matches!(session.check_idle(), Err(SessionError::NotFound)));
    assert!(matches!(other.clear_context(), Err(SessionError::Stale)));
    let manager = SessionManager::new(s.base.clone());
    assert!(manager.list(None).is_empty());
    assert!(manager.list(Some(&s.cwd)).is_empty());
    assert!(manager.list_conversations().is_empty());
    assert!(matches!(
        manager.open(&s.cwd, id),
        Err(SessionError::NotFound)
    ));
    assert!(matches!(
        manager.set_title(id, "误改", TitleGuard::Any),
        Err(SessionError::NotFound)
    ));
    manager.delete(id).unwrap();
    let list = manager.list_archived();
    assert_eq!(list.len(), 1);
    assert!(list[0].archived);
    assert_eq!(list[0].id, id);
    assert_eq!(list[0].title.as_deref(), Some("配色"));
    fs::remove_file(s.file(id).with_extension("meta.json")).unwrap();
    assert!(manager.list(None).is_empty());
    assert_eq!(manager.list_archived().len(), 1);
    let lock = fs::File::open(s.file(id).with_extension("lock")).unwrap();
    lock.try_lock().unwrap();
    assert!(matches!(manager.restore(id), Err(SessionError::Busy)));
    drop(lock);
    manager.restore(id).unwrap();
    assert!(manager.list_archived().is_empty());
    assert_eq!(manager.list_conversations()[0].id, id);
    assert!(matches!(manager.restore(id), Err(SessionError::NotFound)));
    assert!(matches!(other.check_idle(), Err(SessionError::Stale)));
    let restored = s.open(id);
    assert_eq!(
        restored.history().unwrap()[0].status,
        TurnStatus::WaitingForAnswer
    );
    let context = restored.context().unwrap();
    assert_eq!(context.messages[0].content, "配色");
    assert_eq!(context.question, Some(pending));
    assert_eq!(restored.settings(), session.settings());
}

#[test]
fn pending_question_round_trips_structured_and_reads_legacy_formats() {
    let structured = Question {
        text: "采用哪个方案？".into(),
        options: vec!["方案 A".into(), "方案 B".into()],
        allow_custom: true,
        recommended: true,
    };
    let saved = SessionContext::capture(&[Message::user("比较")], Some(structured.clone()), "比较");
    let raw = serde_json::to_value(&saved).unwrap();
    assert!(raw["question"].is_object(), "{raw}");
    assert_eq!(raw["question"]["allow_custom"], json!(true));
    assert_eq!(raw["question"]["recommended"], json!(true));
    let decoded: SessionContext = serde_json::from_value(raw).unwrap();
    assert_eq!(decoded.question, Some(structured));

    // 旧版元组含 `<user_input>` 哨兵：剔除哨兵并还原为 allow_custom=true, recommended=false。
    let legacy_custom: SessionContext = serde_json::from_value(json!({
        "messages": [],
        "question": ["选哪个", ["深色", "浅色", "<user_input>"]],
        "task": "配色"
    }))
    .unwrap();
    assert_eq!(
        legacy_custom.question,
        Some(Question {
            text: "选哪个".into(),
            options: vec!["深色".into(), "浅色".into()],
            allow_custom: true,
            recommended: false,
        })
    );

    // 旧版元组不含哨兵项：allow_custom=false, recommended=false。
    let legacy_fixed: SessionContext = serde_json::from_value(json!({
        "messages": [],
        "question": ["选哪个", ["深色", "浅色"]],
        "task": "配色"
    }))
    .unwrap();
    assert_eq!(
        legacy_fixed.question,
        Some(Question {
            text: "选哪个".into(),
            options: vec!["深色".into(), "浅色".into()],
            allow_custom: false,
            recommended: false,
        })
    );

    // 旧版空选项列表或仅含哨兵项：均允许自定义输入且选项为空。
    for legacy_options in [json!([]), json!(["<user_input>"])] {
        let legacy_empty: SessionContext = serde_json::from_value(json!({
            "messages": [],
            "question": ["补充说明", legacy_options],
            "task": "任务"
        }))
        .unwrap();
        assert_eq!(
            legacy_empty.question,
            Some(Question {
                text: "补充说明".into(),
                options: Vec::new(),
                allow_custom: true,
                recommended: false,
            })
        );
    }

    // 兼容旧磁盘记录文件整体加载。
    let s = Sandbox::new();
    let session = s.create();
    let id = session.id();
    session
        .begin_edit(vec![HistoryEvent::user("旧版")])
        .unwrap();
    session
        .finish(
            TurnStatus::WaitingForAnswer,
            SessionContext::capture(&[Message::user("旧版")], None, "旧版"),
        )
        .unwrap();
    let path = s.file(id);
    let mut record: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    record["context"]["question"] = json!(["旧问题", ["甲", "<user_input>", "乙"]]);
    fs::write(&path, serde_json::to_vec(&record).unwrap()).unwrap();
    let reopened = s.open(id);
    assert_eq!(
        reopened.context().unwrap().question,
        Some(Question {
            text: "旧问题".into(),
            options: vec!["甲".into(), "乙".into()],
            allow_custom: true,
            recommended: false,
        })
    );
}

#[test]
fn archive_by_id_imports_legacy_once_without_exposing_the_original() {
    let s = Sandbox::new();
    let (id, file) = s.markdown("原始记录");
    s.manager.archive(&id).unwrap();
    assert!(s.manager.list(Some(&s.cwd)).is_empty());
    assert_eq!(s.manager.list_archived()[0].id, id);
    s.manager.restore(&id).unwrap();
    assert_eq!(s.manager.list(Some(&s.cwd)).len(), 1);
    assert_eq!(s.open(&id).history().unwrap().len(), 1);
    assert_eq!(fs::read_to_string(file).unwrap(), "原始记录");
}

#[test]
fn external_changes_follow_commits_without_taking_the_writer_lock() {
    let s = Sandbox::new();
    let writer = s.create();
    let reader = s.open(writer.id());
    writer
        .begin_edit(vec![HistoryEvent::user("待提交")])
        .unwrap();
    assert!(!reader.has_external_changes().unwrap());
    writer
        .finish(TurnStatus::Completed, SessionContext::default())
        .unwrap();
    assert!(!writer.has_external_changes().unwrap());
    assert!(reader.has_external_changes().unwrap());
    assert!(reader.history().unwrap().is_empty());
    assert!(matches!(reader.check_idle(), Err(SessionError::Stale)));
    let latest = s.open(writer.id());
    assert!(!latest.has_external_changes().unwrap());
    writer.set_title("改名", TitleGuard::Any).unwrap();
    assert!(latest.has_external_changes().unwrap());
}

#[test]
fn one_writer_per_id_rejects_stale_updates_and_releases_on_finish() {
    let s = Sandbox::new();
    let first = s.create();
    let second = s.open(first.id());
    let other = s.create();
    let token = first
        .begin_edit(vec![HistoryEvent::user("处理中")])
        .unwrap();
    assert!(!token.is_cancelled());
    assert!(matches!(first.close(), Err(SessionError::Busy)));
    assert!(matches!(first.archive(), Err(SessionError::Busy)));
    assert!(matches!(
        s.manager.archive(first.id()),
        Err(SessionError::Busy)
    ));
    assert!(matches!(first.delete(), Err(SessionError::Busy)));
    assert!(matches!(
        first.clone().begin_edit(vec![]),
        Err(SessionError::Busy)
    ));
    assert!(matches!(second.check_idle(), Err(SessionError::Busy)));
    assert!(matches!(second.clear_context(), Err(SessionError::Busy)));
    assert!(matches!(
        s.manager.delete(first.id()),
        Err(SessionError::Busy)
    ));
    answer(&other, "独立任务");
    let mut watch = first.subscribe();
    first
        .change(|current| current.set("thought_level", "off"))
        .unwrap();
    assert_eq!(
        watch.borrow_and_update().backend.thought_level(),
        Some("off")
    );
    first
        .finish(TurnStatus::Cancelled, SessionContext::default())
        .unwrap();
    assert!(token.is_cancelled());
    assert!(matches!(
        second.change(|opt| opt.set("mode", "plan")),
        Err(SessionError::Stale)
    ));
    assert_eq!(second.settings(), settings());
    assert!(matches!(second.archive(), Err(SessionError::Stale)));
    assert!(matches!(second.delete(), Err(SessionError::Stale)));
    let latest = s.open(first.id());
    assert_eq!(latest.settings().backend.thought_level(), Some("off"));
    assert_eq!(latest.history().unwrap()[0].status, TurnStatus::Cancelled);
    assert_eq!(s.open(other.id()).settings(), settings());
}

#[test]
fn save_conflict_rolls_back_both_context_and_events() {
    let s = Sandbox::new();
    let session = s.create();
    answer(&session, "完成的轮次");
    let path = s.file(session.id());
    let good = fs::read_to_string(&path).unwrap();
    let cancel = session
        .begin_edit(vec![HistoryEvent::user("未保存的轮次")])
        .unwrap();
    fs::write(&path, "外部写入").unwrap();
    assert!(matches!(
        session.finish(TurnStatus::Completed, SessionContext::default()),
        Err(SessionError::Stale)
    ));
    assert!(!session.is_active() && cancel.is_cancelled());
    assert_eq!(session.context().unwrap().messages[0].content, "完成的轮次");
    assert_eq!(session.history().unwrap().len(), 1);
    assert_eq!(fs::read_to_string(&path).unwrap(), "外部写入");
    assert!(matches!(
        s.manager.open(&s.cwd, session.id()),
        Err(SessionError::Corrupt)
    ));
    fs::write(path, good).unwrap();
    session.check_idle().unwrap();
}

#[test]
fn abandoning_a_turn_drops_the_lease_without_saving_partial_data() {
    let s = Sandbox::new();
    let active = s.create();
    let copy = s.open(active.id());
    let token = active
        .begin_edit(vec![HistoryEvent::user("未完成")])
        .unwrap();
    drop(active);
    assert!(token.is_cancelled());
    copy.check_idle().unwrap();
    assert!(copy.history().unwrap().is_empty());
}

#[test]
fn restoring_a_local_mode_still_checks_the_lease_and_revision() {
    let s = Sandbox::new();
    let owner = s.create();
    let other = s.manager.inspect(&s.cwd, owner.id()).unwrap();
    let mut local = other.settings();
    local.mode = AssistMode::Yolo;
    owner.begin_edit(vec![]).unwrap();
    assert!(matches!(
        other.activate(local.clone()),
        Err(SessionError::Busy)
    ));
    assert_eq!(other.settings().mode, AssistMode::Off);
    owner
        .finish(TurnStatus::Completed, SessionContext::default())
        .unwrap();
    owner.set_title("更新后的标题", TitleGuard::Any).unwrap();
    assert!(matches!(other.activate(local), Err(SessionError::Stale)));
    assert_eq!(other.settings().mode, AssistMode::Off);
}

#[test]
fn permissions_stay_local_but_plan_mode_persists() {
    let s = Sandbox::new();
    let session = s
        .manager
        .create(s.cwd.clone(), SessionSettings::defaults())
        .unwrap();
    assert_eq!(session.settings().mode, AssistMode::Yolo);
    assert_eq!(s.open(session.id()).settings().mode, AssistMode::Off);
    session.change(|opt| opt.set("mode", "plan")).unwrap();
    assert_eq!(s.open(session.id()).settings().mode, AssistMode::Plan);
    assert!(session.change(|opt| opt.set("mode", "unknown")).is_err());
    assert_eq!(session.settings().mode, AssistMode::Plan);
    session.change(|opt| opt.set("mode", "yolo")).unwrap();
    assert_eq!(session.settings().mode, AssistMode::Yolo);
    assert_eq!(s.open(session.id()).settings().mode, AssistMode::Off);
}

#[test]
fn renaming_a_listed_markdown_session_imports_it_without_modifying_the_source() {
    let s = Sandbox::new();
    let (id, path) = s.markdown("原始记录");
    let manager = s.manager.clone();
    assert_eq!(
        manager
            .set_title(&id, "  新标题  ", TitleGuard::Any)
            .unwrap(),
        "新标题"
    );
    assert_eq!(fs::read_to_string(path).unwrap(), "原始记录");
    let list = s.manager.list(Some(&s.cwd));
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].title.as_deref(), Some("新标题"));
    assert_eq!(s.open(&id).history().unwrap().len(), 1);
}

#[test]
fn failed_title_change_does_not_leak_into_the_next_turn_commit() {
    let s = Sandbox::new();
    let session = s.create();
    answer(&session, "原始标题");
    let path = s.file(session.id());
    let original = fs::read(&path).unwrap();
    session.begin_edit(vec![]).unwrap();
    fs::write(&path, "其他进程写入").unwrap();
    assert!(matches!(
        session.set_title("过期", TitleGuard::Any),
        Err(SessionError::Stale)
    ));
    fs::write(&path, original).unwrap();
    session
        .finish(TurnStatus::Completed, SessionContext::default())
        .unwrap();
    assert_eq!(s.manager.list(None)[0].title.as_deref(), Some("原始标题"));
}

#[test]
fn old_markdown_is_read_only_and_imported_once_with_fences_diffs_and_summary() {
    let s = Sandbox::new();
    let data = "## 时间 [context compacted · 4 messages dropped]\n\n前情摘要\n\n## 时间 [diff]\n- **File**: a.rs\n\n```diff\n+变更\n```\n## 时间\n- **Task**\n\n```text\n第一行\n## 正文标题\n```\n- **Final**\n\n```text\n原答复\n```\n";
    let (id, path) = s.markdown(data);
    let preview = s.manager.inspect(&s.cwd, &id).unwrap();
    assert!(!s.file(&id).exists());
    assert!(s.manager.list(None).is_empty());
    assert!(s.manager.list(Some(&s.base)).is_empty());
    let messages = preview.context().unwrap().messages;
    assert_eq!(messages.len(), 4);
    assert!(messages[0].content.contains("前情摘要"));
    assert!(messages[1].content.contains("+变更"));
    assert_eq!(messages[2].content, "第一行\n## 正文标题");
    assert!(messages[3].content.contains("原答复"));
    let imported = s.open(&id);
    assert!(s.file(&id).exists());
    assert_eq!(s.manager.list(Some(&s.cwd)).len(), 1);
    assert_eq!(s.open(&id).context().unwrap().messages.len(), 4);
    imported.delete().unwrap();
    assert!(s.manager.list(Some(&s.cwd)).is_empty());
    assert_eq!(fs::read_to_string(path).unwrap(), data);
}

#[test]
fn markdown_summary_keeps_headings_and_a_diff_keeps_its_file_and_command() {
    let s = Sandbox::new();
    let (id, _) = s.markdown(
        "## 12:00:00 [context compacted · 4 messages dropped]\n\n## 用户目标\n任务一\n## 下一步\n任务二\n\n\
         ## 12:01:00 [diff]\n- **Command**: `cargo fmt`\n- **File**: src/main.rs\n\n```diff\n+value\n```\n\
         ## 12:02:00\n- **Task**\n\n```text\n继续\n```\n",
    );
    let messages = s.open(&id).context().unwrap().messages;
    assert_eq!(messages.len(), 3);
    assert_eq!(
        messages[0].content,
        "[Context compacted]\n## 用户目标\n任务一\n## 下一步\n任务二"
    );
    for value in ["cargo fmt", "src/main.rs", "+value"] {
        assert!(messages[1].content.contains(value));
    }
    assert_eq!(messages[2].content, "继续");
}

#[test]
fn deleting_an_unknown_id_creates_nothing_and_unopened_legacy_records_stay_deleted() {
    let s = Sandbox::new();
    for id in [
        Uuid::new_v4(),
        Uuid::new_v5(&Uuid::NAMESPACE_URL, b"missing"),
    ] {
        s.manager.delete(&id.to_string()).unwrap();
        assert!(!s.base.join("sessions").exists());
    }
    let (id, path) = s.markdown("保留原件");
    s.manager.delete(&id).unwrap();
    s.manager.delete(&id).unwrap();
    assert!(!s.file(&id).exists());
    assert!(s.manager.list(Some(&s.cwd)).is_empty());
    assert!(matches!(
        s.manager.open(&s.cwd, &id),
        Err(SessionError::NotFound)
    ));
    assert_eq!(fs::read_to_string(path).unwrap(), "保留原件");
}

#[test]
fn changing_the_import_source_during_a_turn_aborts_the_commit() {
    let s = Sandbox::new();
    let (id, path) = s.markdown("初始内容");
    let preview = s.manager.inspect(&s.cwd, &id).unwrap();
    preview.begin_edit(Vec::new()).unwrap();
    fs::write(&path, "并发更新").unwrap();
    assert!(matches!(
        preview.finish(TurnStatus::Completed, SessionContext::default()),
        Err(SessionError::Stale)
    ));
    assert!(!s.file(&id).exists());
    assert!(!preview.is_active());
    assert_eq!(fs::read_to_string(path).unwrap(), "并发更新");
}

#[test]
fn changed_legacy_source_rejects_stale_import_and_keeps_original() {
    let s = Sandbox::new();
    let (id, path) = s.markdown("初始内容");
    let preview = s.manager.inspect(&s.cwd, &id).unwrap();
    fs::write(&path, "更新后的原文").unwrap();
    assert!(matches!(
        preview.activate(preview.settings()),
        Err(SessionError::Stale)
    ));
    assert!(!s.file(&id).exists());
    assert!(
        s.open(&id).context().unwrap().messages[0]
            .content
            .contains("更新后的原文")
    );
}

#[test]
fn old_acp_restores_tools_without_inventing_final_or_overwriting_original() {
    let s = Sandbox::new();
    let id = Uuid::new_v4().to_string();
    let dir = s.base.join("acp").join("sessions");
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join(format!("{id}.json"));
    let data = json!({
        "id":id, "cwd":s.cwd, "mode":"plan", "updated_at":"2026-01-01T00:00:00Z",
        "updates":[
            {"sessionUpdate":"user_message_chunk", "content":{"type":"text","text":"查看文件"}},
            {"sessionUpdate":"tool_call", "toolCallId":"read", "title":"读取"},
            {"sessionUpdate":"tool_call_update", "toolCallId":"read", "status":"completed",
             "content":[{"type":"content","content":{"type":"text","text":"文件正文"}}]},
            {"sessionUpdate":"agent_message_chunk", "content":{"type":"text","text":"部分回复"}}
        ]
    })
    .to_string();
    fs::write(&path, &data).unwrap();
    let old_lock = fs::File::create(path.with_extension("lock")).unwrap();
    old_lock.try_lock().unwrap();
    assert!(s.manager.inspect(&s.cwd, &id).is_ok());
    assert!(matches!(
        s.manager.open(&s.cwd, &id),
        Err(SessionError::Busy)
    ));
    assert!(matches!(s.manager.delete(&id), Err(SessionError::Busy)));
    assert!(!s.file(&id).exists());
    drop(old_lock);
    let session = s.open(&id);
    assert_eq!(session.settings().mode, AssistMode::Plan);
    let context = session.context().unwrap();
    assert!(context.messages[1].content.contains("文件正文"));
    assert!(!context.messages[2].content.contains("<final>"));
    assert_eq!(s.manager.list(None).len(), 1);
    fs::write(s.file(&id), "{}").unwrap();
    assert!(matches!(
        s.manager.open(&s.cwd, &id),
        Err(SessionError::Corrupt)
    ));
    assert!(s.manager.list(None).is_empty());
    assert_eq!(fs::read_to_string(path).unwrap(), data);
}

#[test]
fn incomplete_tool_batches_are_rejected_without_losing_the_previous_snapshot() {
    use crate::agent::provider::ToolCall;

    let s = Sandbox::new();
    let session = s.create();
    answer(&session, "已保存");
    let mut request = Message::assistant("");
    request.tool_calls.push(ToolCall::new("a", "read", "{}"));
    let result = Message::tool("a", "正确的结果");
    let invalid = [
        vec![request.clone()],
        vec![result.clone()],
        vec![request.clone(), Message::tool("b", "错误的结果")],
        vec![request.clone(), result.clone(), result.clone()],
        vec![request.clone(), Message::user("插入的内容"), result.clone()],
        vec![Message::system("非本轮系统指令")],
    ];
    for messages in invalid {
        let context = SessionContext {
            messages,
            ..Default::default()
        };
        session
            .begin_edit(vec![HistoryEvent::user("坏记录")])
            .unwrap();
        assert!(matches!(
            session.finish(TurnStatus::Completed, context),
            Err(SessionError::Corrupt)
        ));
        assert!(!session.is_active());
        assert_eq!(s.open(session.id()).history().unwrap().len(), 1);
    }
    let valid = SessionContext::capture(&[request, result], None, "");
    session.begin_edit(vec![]).unwrap();
    session.finish(TurnStatus::Completed, valid).unwrap();
    assert_eq!(
        s.open(session.id()).context().unwrap().messages[1]
            .tool_call_id
            .as_deref(),
        Some("a")
    );
}

#[test]
fn newer_storage_versions_are_never_silently_downgraded() {
    let s = Sandbox::new();
    let session = s.create();
    let path = s.file(session.id());
    let mut record: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    record["version"] = json!(999);
    let original = record.to_string();
    fs::write(&path, &original).unwrap();
    // 在时间戳精度较低的文件系统上，连续写入可能与旧索引同一时刻。
    let meta_time = fs::metadata(path.with_extension("meta.json"))
        .unwrap()
        .modified()
        .unwrap();
    fs::File::options()
        .write(true)
        .open(&path)
        .unwrap()
        .set_modified(meta_time)
        .unwrap();
    assert!(matches!(
        s.manager.open(&s.cwd, session.id()),
        Err(SessionError::Corrupt)
    ));
    assert!(matches!(session.clear_context(), Err(SessionError::Stale)));
    assert!(s.manager.list(None).is_empty());
    assert_eq!(fs::read_to_string(path).unwrap(), original);
}

#[tokio::test]
async fn turn_cancellation_is_idempotent_and_cannot_affect_the_next_turn() {
    let s = Sandbox::new();
    let session = s.create();
    let first = session
        .begin_edit(vec![HistoryEvent::tool("读取文件".into())])
        .unwrap();
    session.record(HistoryEvent::assistant("进度")).unwrap();
    let wait = first.clone();
    let subscriber = tokio::spawn(async move { wait.cancelled().await });
    first.cancel();
    first.cancel();
    tokio::time::timeout(std::time::Duration::from_secs(2), subscriber)
        .await
        .unwrap()
        .unwrap();
    session
        .finish(TurnStatus::Cancelled, SessionContext::default())
        .unwrap();
    let history = s.open(session.id()).history().unwrap();
    let events = &history[0].events;
    let HistoryEvent::Tool { id, .. } = &events[0] else {
        panic!("缺少工具调用")
    };
    let HistoryEvent::ToolUpdate { id: closed, fields } = &events[2] else {
        panic!("缺少取消结果")
    };
    assert_eq!(id, closed);
    assert_eq!(fields["status"], "failed");
    let next = session.begin_edit(vec![]).unwrap();
    first.cancel();
    assert!(!next.is_cancelled());
    session
        .finish(TurnStatus::Completed, SessionContext::default())
        .unwrap();
}

#[test]
fn replay_limits_only_text_and_keeps_command_metadata_and_edit_diffs() {
    let sandbox = Sandbox::new();
    let session = sandbox.create();
    let exact = "测".repeat(4_000);
    assert_eq!(replay_output(&exact), exact);
    let long = format!("{exact}结尾");
    let change = crate::tools::file_edits::Change {
        before: Some(exact.clone().into()),
        after: long.clone().into(),
    };
    let edit = HistoryEvent::named_tool("write", "修改".into())
        .with_target(&sandbox.cwd.join("item.txt"), Some(&change));
    session
        .begin_edit(vec![HistoryEvent::named_tool("shell", "命令".into()), edit])
        .unwrap();
    let result = ToolResult::interrupted(&long, Some(42));
    let HistoryEvent::ToolUpdate { fields, .. } = session.tool_result(&result).unwrap() else {
        panic!("缺少命令回执")
    };
    assert_eq!(fields["status"], "failed");
    assert_eq!(fields["rawOutput"], result.metadata().unwrap());
    assert_eq!(
        HistoryEvent::tool_text(&fields),
        format!("{exact}\n…（输出已截断）")
    );
    assert_eq!(result.output, long);
    session
        .tool_result(&ToolResult::new(0, "写入成功"))
        .unwrap();
    session
        .finish(TurnStatus::Completed, Default::default())
        .unwrap();
    let saved = sandbox.open(session.id()).history().unwrap();
    let HistoryEvent::ToolUpdate { fields, .. } = saved[0].events.last().unwrap() else {
        panic!("缺少编辑回执")
    };
    assert_eq!(fields["content"][0]["type"], "diff");
    assert_eq!(fields["content"][0]["oldText"], exact);
    assert_eq!(fields["content"][0]["newText"], long);
}

#[test]
fn parallel_calls_keep_their_identity_across_chunks_and_interruption() {
    let sandbox = Sandbox::new();
    let session = sandbox.create();
    session
        .begin_edit(vec![HistoryEvent::user("读取")])
        .unwrap();
    let mut ids = Vec::new();
    for name in ["a", "b", "c"] {
        let call =
            HistoryEvent::pending_tool("read", crate::types::ToolCategory::Read, name.into());
        let HistoryEvent::Tool { id, .. } = &call else {
            unreachable!()
        };
        ids.push(id.clone());
        session.record(call).unwrap();
        session.start_tool(None).unwrap();
        session
            .record_chunk(HistoryEvent::assistant("进度"))
            .unwrap();
    }
    let result = session.tool_result(&ToolResult::new(0, "成功")).unwrap();
    assert!(
        matches!(result,HistoryEvent::ToolUpdate{id,fields} if id==ids[0] && fields["status"]=="completed")
    );
    let stopped = session.interrupt_tools("取消").unwrap();
    assert_eq!(stopped.len(), 2);
    for (update, expected) in stopped.iter().zip(&ids[1..]) {
        assert!(
            matches!(update,HistoryEvent::ToolUpdate{id,fields} if id==expected && fields["status"]=="failed")
        );
    }
    assert!(session.interrupt_tools("取消").unwrap().is_empty());
    session
        .finish(TurnStatus::Cancelled, Default::default())
        .unwrap();
    let saved = sandbox.open(session.id()).history().unwrap();
    let closed = saved[0]
        .events
        .iter()
        .filter(|event| {
            matches!(
                event,HistoryEvent::ToolUpdate{fields,..} if fields["status"]!="in_progress"
            )
        })
        .count();
    assert_eq!(closed, 3);
}

#[test]
fn metadata_sidecar_accelerates_listing_and_is_removed_on_delete() {
    let sandbox = Sandbox::new();
    let session = sandbox.create();
    let id = session.id().to_owned();
    session.set_title("侧车测试", TitleGuard::Any).unwrap();
    let meta_path = sandbox
        .base
        .join("sessions")
        .join(format!("{id}.meta.json"));
    assert!(meta_path.is_file());
    let listed = sandbox.manager.list(Some(&sandbox.cwd));
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].title.as_deref(), Some("侧车测试"));

    // 外部直接改写会话文件后，提交保存必须返回 Stale 而非 Storage。
    let json_path = sandbox.base.join("sessions").join(format!("{id}.json"));
    session
        .begin_edit(vec![HistoryEvent::user("冲突提交")])
        .unwrap();
    let mut raw = fs::read_to_string(&json_path).unwrap();
    raw.push('\n');
    fs::write(&json_path, raw).unwrap();
    let err = session
        .finish(TurnStatus::Completed, Default::default())
        .unwrap_err();
    assert!(
        matches!(err, SessionError::Stale),
        "unexpected err: {err:?}"
    );

    // 重新打开后删除，应同时清理侧车文件。
    let fresh = sandbox.open(&id);
    fresh.delete().unwrap();
    assert!(!meta_path.exists());
}

#[test]
fn record_todo_updates_in_place_without_shifting_pending_tool_indices() {
    let sandbox = Sandbox::new();
    let session = sandbox.create();
    session
        .begin_edit(vec![HistoryEvent::user("多步任务")])
        .unwrap();
    session
        .record_todo(vec![TodoItem {
            label: "第一步".into(),
            status: TodoStatus::Running,
        }])
        .unwrap();
    let call = HistoryEvent::pending_tool("read", crate::types::ToolCategory::Read, "read".into());
    let HistoryEvent::Tool { id, .. } = &call else {
        unreachable!()
    };
    let call_id = id.clone();
    session.record(call).unwrap();
    session.start_tool(None).unwrap();
    session
        .record_todo(vec![
            TodoItem {
                label: "第一步".into(),
                status: TodoStatus::Done,
            },
            TodoItem {
                label: "第二步".into(),
                status: TodoStatus::Running,
            },
        ])
        .unwrap();
    let update = session.tool_result(&ToolResult::new(0, "ok")).unwrap();
    assert!(matches!(
        update,
        HistoryEvent::ToolUpdate { id, .. } if id == call_id
    ));
    session
        .finish(TurnStatus::Completed, Default::default())
        .unwrap();

    let reopened = sandbox.open(session.id());
    let events = &reopened.history().unwrap()[0].events;
    let todos: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            HistoryEvent::Todo { items } => Some(items),
            _ => None,
        })
        .collect();
    assert_eq!(todos.len(), 1);
    assert_eq!(todos[0].len(), 2);
    assert_eq!(todos[0][0].status, TodoStatus::Done);
    assert_eq!(todos[0][1].status, TodoStatus::Running);
}

#[test]
fn legacy_plan_history_event_deserializes_as_todo_and_latest_todos_tracks_turn_boundaries() {
    let sandbox = Sandbox::new();
    let session = sandbox.create();
    let id = session.id().to_owned();
    answer(&session, "初始化");

    // 模拟历史磁盘文件中以旧 `event: "plan"` 写入的记录，验证可无损加载为 `Todo`。
    let path = sandbox.file(&id);
    let mut raw: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    raw["history"][0]["status"] = json!("cancelled");
    raw["history"][0]["events"] = json!([
        {"event": "user", "text": "旧任务"},
        {
            "event": "plan",
            "entries": [
                {"content": "旧步骤一", "priority": "medium", "status": "completed"},
                {"content": "旧步骤二", "priority": "medium", "status": "in_progress"}
            ]
        }
    ]);
    fs::write(&path, serde_json::to_string_pretty(&raw).unwrap()).unwrap();

    let reopened = sandbox.open(&id);
    let latest = reopened.latest_todos().unwrap();
    assert_eq!(
        latest,
        vec![
            TodoItem {
                label: "旧步骤一".into(),
                status: TodoStatus::Done,
            },
            TodoItem {
                label: "旧步骤二".into(),
                status: TodoStatus::Pending,
            },
        ]
    );

    // 新一轮不带待办完成后，latest_todos 应归空。
    answer(&reopened, "下一轮");
    assert!(reopened.latest_todos().unwrap().is_empty());

    // 待答补答场景下，跨轮应延续上一轮待办；清空上下文后应立即归空。
    reopened
        .begin_edit(vec![HistoryEvent::user("带问题的任务")])
        .unwrap();
    reopened
        .record_todo(vec![TodoItem {
            label: "等确认".into(),
            status: TodoStatus::Running,
        }])
        .unwrap();
    reopened
        .finish(TurnStatus::WaitingForAnswer, Default::default())
        .unwrap();
    answer(&reopened, "确认继续");
    assert_eq!(reopened.latest_todos().unwrap().len(), 1);

    reopened.clear_context().unwrap();
    assert!(reopened.latest_todos().unwrap().is_empty());
}

#[test]
fn worker_tool_started_round_trips_category_and_accepts_legacy_json() {
    use crate::types::{ToolCategory, ToolName};

    let structured = WorkerEvent::ToolStarted {
        call_id: "call-1".into(),
        name: ToolName::READ.into(),
        category: Some(ToolCategory::Read),
        target: Some("lib.rs".into()),
    };
    let encoded = serde_json::to_string(&structured).unwrap();
    assert!(encoded.contains(r#""category":"read""#), "{encoded}");
    let decoded: WorkerEvent = serde_json::from_str(&encoded).unwrap();
    assert_eq!(decoded, structured);

    let without_category = WorkerEvent::ToolStarted {
        call_id: "call-2".into(),
        name: ToolName::SHELL.into(),
        category: None,
        target: None,
    };
    let encoded_none = serde_json::to_string(&without_category).unwrap();
    assert!(!encoded_none.contains("category"), "{encoded_none}");

    let legacy_json =
        r#"{"type":"tool_started","call_id":"legacy-1","name":"search","target":"main.rs"}"#;
    let legacy: WorkerEvent = serde_json::from_str(legacy_json).unwrap();
    assert_eq!(
        legacy,
        WorkerEvent::ToolStarted {
            call_id: "legacy-1".into(),
            name: ToolName::SEARCH.into(),
            category: None,
            target: Some("main.rs".into()),
        }
    );
}
