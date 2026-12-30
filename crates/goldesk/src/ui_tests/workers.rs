use goldbot_core::{ActivityState, WorkerEvent};

use super::*;

fn worker(id: &str, state: ActivityState) -> CoreEvent {
    CoreEvent::HistoryAppended(HistoryItem::Worker {
        id: id.to_owned(),
        title: format!("{id} · 检查工作树"),
        state,
    })
}

#[gpui_kit::test]
fn worker_summary_groups_live_and_finished_jobs_and_keeps_details(cx: &mut TestAppContext) {
    let host = Fixture::start(cx);
    host.window(cx, |w, cx| {
        let id = host.view.read(cx).active.clone().unwrap();
        let events = vec![
            CoreEvent::TurnStarted { input: vec![] },
            worker("Trace ui", ActivityState::Running),
            CoreEvent::HistoryAppended(HistoryItem::WorkerDetail {
                id: "Trace ui".into(),
                detail: WorkerEvent::Message {
                    text: "检查结束".into(),
                },
            }),
            worker("Trace ui", ActivityState::Completed),
            worker("Core git", ActivityState::Running),
        ];
        host.view
            .update(cx, |desk, cx| desk.receive(&id, events, cx));
        w.render_frame(cx);
        if !host.view.read(cx).chat().unwrap().show_review {
            w.click("review", cx);
        }
        w.click("worker-summary", cx);
        assert!(w.find("workers-active").visible());
        assert!(w.find("workers-ended").visible());
        let done = ("worker", 0usize);
        let active = ("worker", 1usize);
        let detail = ("worker-details", 0usize);
        assert!(w.find(active).bounds().top() < w.find(done).bounds().top());
        w.click(done, cx);
        assert!(w.find(detail).visible());
        assert!(
            host.view
                .read(cx)
                .chat()
                .unwrap()
                .history
                .expanded
                .is_empty()
        );
        host.view.update(cx, |desk, cx| {
            desk.receive(
                &id,
                vec![CoreEvent::TurnFinished {
                    final_reply: None,
                    duration_ms: None,
                    status: TurnStatus::Cancelled,
                }],
                cx,
            )
        });
        w.render_frame(cx);
        assert!(w.try_find("workers-active").is_none());
        assert!(w.find("workers-ended").visible());
        assert!(w.find(detail).visible());
        w.click(done, cx);
        assert!(w.try_find(detail).is_none());
    });
    host.close(cx);
}
