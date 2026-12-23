//! 同一次取消同时唤醒等待网络的异步任务，并通知执行命令或遍历文件的阻塞线程。

use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use tokio::sync::watch;

#[derive(Clone)]
pub(crate) struct TurnCancel(Arc<Signal>);

struct Signal {
    flag: AtomicBool,
    wake: watch::Sender<()>,
}

impl Default for TurnCancel {
    fn default() -> Self {
        Self(Arc::new(Signal {
            flag: AtomicBool::new(false),
            wake: watch::channel(()).0,
        }))
    }
}

impl TurnCancel {
    pub fn flag(&self) -> &AtomicBool {
        &self.0.flag
    }

    pub fn is_cancelled(&self) -> bool {
        self.flag().load(Ordering::Acquire)
    }

    pub fn cancel(&self) {
        if !self.flag().swap(true, Ordering::AcqRel) {
            self.0.wake.send_replace(());
        }
    }

    pub async fn cancelled(&self) {
        // 先订阅再检查状态，调用前和订阅期间发出的取消都不会丢失。
        let mut signal = self.0.wake.subscribe();
        if !self.is_cancelled() {
            let _ = signal.changed().await;
        }
    }
}
