//! 排队、转为本轮插话和自动出队都在同一把运行锁下决定，并按决定顺序发布快照。

use std::sync::{Arc, atomic::Ordering};

use tokio::sync::watch;
use uuid::Uuid;

use super::{ActiveWork, RunState, SessionHandle, TurnControl};
use crate::{
    CoreEvent, HistoryEvent, NoticeKind, NoticeLevel, QueuedMessage, SessionError, SessionResult,
    TurnInput,
    agent::runtime::{Interjection, InterjectionReply},
};

impl SessionHandle {
    /// 仅活动轮次允许排队。当前轮次成功提交后，按顺序开始下一条。
    pub fn enqueue_followup(&self, text: impl Into<String>) -> SessionResult<usize> {
        let text = text.into();
        if text.trim().is_empty() {
            return Err(SessionError::Invalid("请输入追问内容"));
        }
        let mut state = self.control.run.lock().map_err(|_| SessionError::Storage)?;
        if self.control.closed.load(Ordering::Acquire) {
            return Err(SessionError::NotFound);
        }
        if state.active != ActiveWork::Turn || state.cancel.is_none() {
            return Err(SessionError::Busy);
        }
        state.followups.push_back(QueuedMessage {
            id: Uuid::new_v4(),
            text: text.into(),
            sending: false,
            request: Uuid::new_v4(),
        });
        self.control.publish_queue(&state, Vec::new());
        Ok(state.followups.len())
    }

    /// 请求将快照中的一条追问作为本轮插话。成功仅表示已排入本轮通道。
    /// 宿主仍需处理审批与提问，未受理的原文经 QueuedMessagesReturned 退回。
    pub fn send_queued_now(&self, item: &QueuedMessage) -> SessionResult<()> {
        let mut state = self.control.run.lock().map_err(|_| SessionError::Storage)?;
        if self.control.closed.load(Ordering::Acquire) {
            return Err(SessionError::NotFound);
        }
        if state.cancel.is_none() {
            return Err(SessionError::Busy);
        }
        let RunState {
            followups,
            interjections,
            ..
        } = &mut *state;
        let entry = followups
            .iter_mut()
            .find(|q| q.id == item.id && q.request == item.request && !q.sending)
            .ok_or(SessionError::Invalid("这条消息已发送或队列已更新"))?;
        let sender = interjections.as_ref().ok_or(SessionError::Busy)?;
        let input = TurnInput::new(vec![HistoryEvent::user(entry.text.to_string())])?;
        let request = entry.request;
        let control = Arc::downgrade(&self.control);
        let accepted = InterjectionReply::Queued(Box::new(move |result| {
            if let Some(control) = control.upgrade() {
                control.finish_queued_message(request, result);
            }
        }));
        sender
            .try_send(Interjection { input, accepted })
            .map_err(|_| SessionError::Busy)?;
        entry.sending = true;
        self.control.publish_queue(&state, Vec::new());
        Ok(())
    }
}

impl TurnControl {
    fn publish_queue(&self, state: &RunState, unsent: Vec<String>) {
        let messages: Vec<_> = state.followups.iter().map(|q| q.text.to_string()).collect();
        self.update_snapshot(|s| {
            s.queued_messages.clone_from(&messages);
            s.queued_followups = state.followups.iter().cloned().collect();
        });
        if !unsent.is_empty() {
            self.emit(CoreEvent::QueuedMessagesReturned(unsent));
        }
        self.emit(CoreEvent::QueueChanged(messages));
    }

    fn finish_queued_message(&self, request: Uuid, result: SessionResult<()>) {
        let mut state = self.run.lock().unwrap_or_else(|e| e.into_inner());
        let Some(index) = state
            .followups
            .iter()
            .position(|q| q.request == request && q.sending)
        else {
            return;
        };
        let entry = state.followups.remove(index).unwrap();
        let mut unsent = Vec::new();
        if let Err(error) = result {
            unsent.push(entry.text.to_string());
            self.emit(CoreEvent::Notice {
                level: NoticeLevel::Warning,
                kind: NoticeKind::General,
                message: error.to_string(),
            });
        }
        self.publish_queue(&state, unsent);
    }

    pub(in crate::core) fn drain_followups(&self) {
        self.finish_followups(false);
    }

    pub(in crate::core) fn finish_followups(
        &self,
        completed: bool,
    ) -> Option<(TurnInput, watch::Receiver<()>)> {
        let mut state = self.run.lock().unwrap_or_else(|e| e.into_inner());
        state.interjections = None;
        let can_continue = completed
            && state.cancel.is_some()
            && !self.closed.load(Ordering::Acquire)
            && !self.events_tx.is_closed();
        let had_queue = !state.followups.is_empty();
        let mut unsent = Vec::new();
        // 轮次关闭通道时可能仍有未处理的插话。已请求立即发送的消息不能改投下一轮。
        state.followups.retain(|q| {
            if !can_continue || q.sending {
                unsent.push(q.text.to_string());
                false
            } else {
                true
            }
        });
        let mut next = None;
        if let Some(entry) = state.followups.front() {
            match TurnInput::new(vec![HistoryEvent::user(entry.text.to_string())]) {
                Ok(input) => {
                    state.followups.pop_front();
                    // 仍在队列的条目保持标识，旧轮次的点击失效。
                    for q in &mut state.followups {
                        q.request = Uuid::new_v4();
                    }
                    let (tx, rx) = watch::channel(());
                    state.cancel = Some(tx);
                    next = Some((input, rx));
                }
                Err(error) => {
                    unsent.extend(state.followups.drain(..).map(|q| q.text.to_string()));
                    self.emit(CoreEvent::Notice {
                        level: NoticeLevel::Warning,
                        kind: NoticeKind::General,
                        message: format!("排队追问无效，{error}"),
                    });
                }
            }
        }
        if next.is_none() {
            state.active = ActiveWork::Idle;
            state.cancel = None;
        }
        if had_queue {
            self.publish_queue(&state, unsent);
        }
        next
    }
}
