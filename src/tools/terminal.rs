//! 单次审批对应一次宿主执行。进程启动方式及结果与具体编辑器、传输协议无关。

use std::{path::PathBuf, time::Duration};

use anyhow::Result;

use crate::session::TurnCancel;

pub(crate) struct Command {
    pub program: &'static str,
    pub args: Vec<String>,
    pub cwd: PathBuf,
    pub output_limit: usize,
    pub timeout: Duration,
    pub cancel: TurnCancel,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ShellExit {
    Exited(i32),
    Canceled,
    TimedOut,
}

/// 在命令的阻塞工作线程中调用。宿主可能已经启动进程，失败也不重放到本机。
pub(crate) type Terminal = Box<dyn FnOnce(Command) -> Result<(ShellExit, String)> + Send + Sync>;
