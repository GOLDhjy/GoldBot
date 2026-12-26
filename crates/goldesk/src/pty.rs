//! 用户终端不与 Agent 的命令执行器、会话记录或授权通道相连。
use std::{
    io::{Read, Write},
    path::PathBuf,
    sync::{
        Arc, Mutex,
        mpsc::{self, RecvTimeoutError, SyncSender},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

use portable_pty::{CommandBuilder, PtySize, native_pty_system};

type Error = Box<dyn std::error::Error + Send + Sync>;
pub type Display = Arc<Mutex<vt100::Parser>>;

pub enum Event {
    Redraw,
    Finished(Option<u32>),
}
enum Control {
    Resize(PtySize),
    Stop,
}

pub struct Shell {
    pub display: Display,
    pub events: async_channel::Receiver<Event>,
    control: mpsc::Sender<Control>,
    input: SyncSender<Vec<u8>>,
    thread: Option<JoinHandle<()>>,
}

fn command(path: PathBuf) -> CommandBuilder {
    #[cfg(windows)]
    let mut cmd = {
        let program = std::env::var_os("SystemRoot")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\Windows"))
            .join("System32/WindowsPowerShell/v1.0/powershell.exe");
        let mut cmd = CommandBuilder::new(program);
        cmd.args(["-NoLogo", "-NoProfile"]);
        cmd
    };
    #[cfg(not(windows))]
    let mut cmd = CommandBuilder::new(
        std::env::var_os("SHELL")
            .filter(|p| std::path::Path::new(p).is_absolute())
            .unwrap_or_else(|| "/bin/sh".into()),
    );
    cmd.cwd(path);
    cmd.env("TERM", "xterm-256color");
    cmd
}

impl Shell {
    pub fn start(path: PathBuf) -> Self {
        let display = Arc::new(Mutex::new(vt100::Parser::new(12, 100, 2000)));
        let (control, controls) = mpsc::channel();
        let (input, writes) = mpsc::sync_channel::<Vec<u8>>(512);
        let (notify, events) = async_channel::bounded(2);
        let worker = display.clone();
        let replies = input.clone();
        let thread = thread::spawn(move || {
            let result = (|| -> Result<u32, Error> {
                let pair = native_pty_system().openpty(PtySize {
                    rows: 12,
                    cols: 100,
                    ..Default::default()
                })?;
                let mut r = pair.master.try_clone_reader()?;
                let mut w = pair.master.take_writer()?;
                let mut child = pair.slave.spawn_command(command(path))?;
                drop(pair.slave);
                let display = worker.clone();
                let pending = notify.clone();
                thread::spawn(move || {
                    let mut bytes = [0u8; 8192];
                    let mut query = 0;
                    while let Ok(n) = r.read(&mut bytes) {
                        if n == 0 {
                            break;
                        }
                        let mut parser = display.lock().unwrap_or_else(|e| e.into_inner());
                        parser.process(&bytes[..n]);
                        // ConPTY 和交互式程序可能会请求当前光标位置，转义序列可跨包。
                        for b in &bytes[..n] {
                            if *b == b"\x1b[6n"[query] {
                                query += 1
                            } else {
                                query = usize::from(*b == 0x1b)
                            }
                            if query == 4 {
                                query = 0;
                                let (row, col) = parser.screen().cursor_position();
                                let _ = replies.try_send(
                                    format!("\x1b[{};{}R", row + 1, col + 1).into_bytes(),
                                );
                            }
                        }
                        drop(parser);
                        let _ = pending.try_send(Event::Redraw);
                    }
                });
                // 阻塞写入独立运行，应用退出不必等待一个从未读取标准输入的命令。
                thread::spawn(move || {
                    while let Ok(data) = writes.recv() {
                        if w.write_all(&data).and_then(|_| w.flush()).is_err() {
                            break;
                        }
                    }
                });
                loop {
                    match controls.recv_timeout(Duration::from_millis(80)) {
                        Ok(Control::Resize(size)) => {
                            if pair.master.resize(size).is_ok() {
                                worker
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .screen_mut()
                                    .set_size(size.rows, size.cols);
                                let _ = notify.try_send(Event::Redraw);
                            }
                        }
                        Ok(Control::Stop) | Err(RecvTimeoutError::Disconnected) => {
                            let _ = child.kill();
                            return Ok(child.wait()?.exit_code());
                        }
                        Err(RecvTimeoutError::Timeout) => {}
                    }
                    if let Some(status) = child.try_wait()? {
                        return Ok(status.exit_code());
                    }
                }
            })();
            // 终态必须能送达。退出时关闭接收端，可唤醒卡在发送处的线程。
            let _ = notify.send_blocking(Event::Finished(result.ok()));
        });
        Self {
            display,
            events,
            control,
            input,
            thread: Some(thread),
        }
    }

    pub fn send(&self, bytes: Vec<u8>) -> bool {
        self.input.try_send(bytes).is_ok()
    }

    pub fn resize(&self, rows: u16, cols: u16) {
        let _ = self.control.send(Control::Resize(PtySize {
            rows,
            cols,
            ..Default::default()
        }));
    }

    pub fn stop(&mut self) -> Option<JoinHandle<()>> {
        self.events.close();
        let _ = self.control.send(Control::Stop);
        self.thread.take()
    }
}
impl Drop for Shell {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::Shell;
    use std::time::{Duration, Instant};

    #[test]
    fn interactive_resize_and_shutdown() {
        let mut shell = Shell::start(std::env::temp_dir());
        shell.resize(10, 90);
        #[cfg(windows)]
        let command = b"Write-Output (2017+303)\r".to_vec();
        #[cfg(not(windows))]
        let command = b"echo $((2017+303))\r".to_vec();
        assert!(shell.send(command));
        let started = Instant::now();
        let mut observed = false;
        while started.elapsed() < Duration::from_secs(15) {
            while let Ok(e) = shell.events.try_recv() {
                if matches!(e, super::Event::Finished(None)) {
                    panic!("PTY failed to start");
                }
            }
            let screen = shell.display.lock().unwrap();
            if screen.screen().contents().contains("2320") && screen.screen().size() == (10, 90) {
                observed = true;
                break;
            }
            drop(screen);
            std::thread::sleep(Duration::from_millis(50));
        }
        let thread = shell.stop().unwrap();
        thread.join().unwrap();
        assert!(observed, "missing shell output");
        assert!(shell.stop().is_none());
    }
}
