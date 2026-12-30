//! 聊天中的地址来自模型。只在点击时解析链接目标，绝不把标签或链接作为命令执行。
#[cfg(windows)]
mod explorer;

use std::path::{Path, PathBuf};

use gpui_kit::{App, AppContext, Context, SharedString, Task};
use percent_encoding::percent_decode_str;

use crate::{Goldesk, editor};

type Position = (u32, u32);

#[derive(Debug, PartialEq)]
pub(crate) enum Action {
    Open(PathBuf),
    Edit(PathBuf, Option<Position>),
    Reveal(PathBuf),
}

pub(super) fn open(url: SharedString, cx: &mut Context<Goldesk>) {
    let inspect = cx.background_spawn(async move { resolve(&url) });
    cx.spawn(async move |this, cx| {
        let result = match inspect.await {
            Ok(action) => cx.update(|cx| action.launch(cx)).await,
            Err(message) => Err(message),
        };
        if let Err(message) = result {
            let _ = this.update(cx, |desk, cx| {
                desk.ui.notice = Some(message);
                cx.notify();
            });
        }
    })
    .detach();
}

// 内存窗口在平台边界截获动作，不启动编辑器、关联程序或资源管理器。
#[cfg(test)]
pub(crate) struct Capture(pub Option<Action>);
#[cfg(test)]
impl gpui_kit::Global for Capture {}

impl Action {
    fn launch(self, cx: &mut App) -> Task<Result<(), String>> {
        #[cfg(test)]
        if cx.has_global::<Capture>() {
            cx.set_global(Capture(Some(self)));
            return Task::ready(Ok(()));
        }
        match self {
            Self::Edit(path, position) => cx.background_spawn(async move {
                editor::open_editor(editor::Target::Source(&path, position))
            }),
            #[cfg(windows)]
            Self::Open(path) => cx.background_spawn(async move { explorer::open(&path, false) }),
            #[cfg(windows)]
            Self::Reveal(path) => cx.background_spawn(async move { explorer::open(&path, true) }),
            #[cfg(not(windows))]
            Self::Open(path) => {
                cx.open_with_system(&path);
                Task::ready(Ok(()))
            }
            #[cfg(not(windows))]
            Self::Reveal(path) => {
                cx.reveal_path(&path);
                Task::ready(Ok(()))
            }
        }
    }
}

fn metadata(path: &Path) -> Result<std::fs::Metadata, String> {
    path.symlink_metadata().map_err(|err| {
        if err.kind() == std::io::ErrorKind::NotFound {
            format!("找不到文件或目录：{}", path.display())
        } else {
            format!("无法访问文件或目录：{err}")
        }
    })
}

fn resolve(input: &str) -> Result<Action, String> {
    let (path, position) =
        parse(input).ok_or("无法打开该链接。只支持网页和本机文件的绝对路径。")?;
    #[cfg(windows)]
    let meta = explorer::local_metadata(&path)?;
    #[cfg(not(windows))]
    let meta = metadata(&path)?;
    if meta.is_symlink() {
        return Ok(Action::Reveal(path));
    }
    if meta.is_dir() {
        #[cfg(target_os = "macos")]
        if path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("app"))
        {
            return Ok(Action::Reveal(path));
        }
        return Ok(Action::Open(path));
    }
    if !meta.is_file() {
        return Err("无法打开此类型的文件。".into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if meta.permissions().mode() & 0o111 != 0 {
            return Ok(Action::Reveal(path));
        }
    }
    Ok(file_action(path, position))
}

fn file_action(path: PathBuf, position: Option<Position>) -> Action {
    // 只允许常见文档和媒体走系统关联。行号、伪装的标签和双扩展名均不能放宽规则。
    let ext = path.extension().unwrap_or_default().to_ascii_lowercase();
    match ext.to_str().unwrap_or_default() {
        "txt" | "pdf" | "docx" | "xlsx" | "pptx" | "odt" | "ods" | "odp" | "png" | "jpg"
        | "jpeg" | "webp" | "gif" | "bmp" | "mp4" | "mov" | "webm" | "mp3" | "wav" => {
            Action::Open(path)
        }
        "rs" | "c" | "h" | "cc" | "cpp" | "hpp" | "cs" | "go" | "java" | "kt" | "swift" | "ts"
        | "tsx" | "jsx" | "vue" | "html" | "css" | "sql" | "xml" | "json" | "toml" | "yaml"
        | "yml" | "md" | "csv" | "log" => Action::Edit(path, position),
        _ => Action::Reveal(path),
    }
}

fn positive(value: &str) -> Option<u32> {
    value.parse().ok().filter(|n| *n > 0)
}

fn location(input: &str) -> Option<(&str, Option<Position>)> {
    if let Some((path, fragment)) = input.split_once('#') {
        let line = fragment.strip_prefix('L')?;
        let (line, column) = line.split_once('C').unwrap_or((line, "1"));
        return Some((path, Some((positive(line)?, positive(column)?))));
    }
    // 只取末尾的十进制行列，保留 Windows 盘符。
    let suffix = |value: &str| value.bytes().all(|b| b.is_ascii_digit());
    if let Some((head, number)) = input.rsplit_once(':')
        && suffix(number)
    {
        if let Some((path, line)) = head.rsplit_once(':')
            && suffix(line)
        {
            return Some((path, Some((positive(line)?, positive(number)?))));
        }
        return Some((head, Some((positive(number)?, 1))));
    }
    Some((input, None))
}

fn parse(input: &str) -> Option<(PathBuf, Option<Position>)> {
    if input.contains('?') {
        return None;
    }
    // file URI 必须没有主机名，保留路径的起始斜杠以识别 UNC 和设备前缀。
    let raw = match input.split_once("://") {
        Some((scheme, path)) if scheme.eq_ignore_ascii_case("file") && path.starts_with('/') => {
            path
        }
        Some(_) => return None,
        None => input,
    };
    let (raw, position) = location(raw)?;
    let decoded = percent_decode_str(raw).decode_utf8().ok()?;
    if decoded.chars().any(char::is_control) || decoded.starts_with("//") {
        return None;
    }

    #[cfg(windows)]
    let path = {
        let path = decoded.strip_prefix('/').unwrap_or(&decoded);
        let [drive, b':', b'/' | b'\\', ..] = path.as_bytes() else {
            return None;
        };
        if !drive.is_ascii_alphabetic() || path[2..].contains([':', '"', '?', '*', '<', '>', '|']) {
            return None;
        }
        if path[3..]
            .split(['/', '\\'])
            .any(explorer::invalid_component)
        {
            return None;
        }
        PathBuf::from(path.replace('/', "\\"))
    };
    #[cfg(not(windows))]
    let path = PathBuf::from(decoded.as_ref());
    path.is_absolute().then_some((path, position))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn location_never_overrides_reveal() {
        for name in [
            "goldesk.EXE",
            "notes.pdf.cmd",
            "run.bat",
            "setup.msi",
            "login.ps1",
            "test.js",
            "start.vbs",
            "run.py",
            "run.sh",
            "file.lnk",
            "site.url",
            "script",
            "report.unknown",
        ] {
            assert_eq!(
                file_action(name.into(), Some((5, 1))),
                Action::Reveal(name.into())
            );
        }
    }

    #[test]
    #[cfg(windows)]
    fn windows_paths_preserve_drive_and_decode_once() {
        let expected = PathBuf::from(r"E:\项目 A+B\100%20#1.rs");
        for link in [
            "file:///E:/%E9%A1%B9%E7%9B%AE%20A+B/100%2520%231.rs#L64C2",
            "E:/项目 A+B/100%2520%231.rs:64:2",
            r"E:\项目 A+B\100%2520%231.rs#L64C2",
            "/E:/项目%20A+B/100%2520%231.rs:64:2",
        ] {
            assert_eq!(
                parse(link),
                Some((expected.clone(), Some((64, 2)))),
                "{link}"
            );
        }
        assert_eq!(
            parse("file:///E:/goldesk.exe"),
            Some((r"E:\goldesk.exe".into(), None))
        );
        for link in [
            "E:relative",
            "E:/program.exe:stream.txt",
            "E:/app.exe%3Astream.txt",
            "E:/bad%22arg.txt",
            "E:/bad.exe./file.rs",
            "E:/bad.exe%20",
            "E:/NUL.txt",
            "E:/CONIN$",
            "E:/com1.rs",
            "x://host/doc.txt",
            r"\\?\C:\my.txt",
            r"\\.\pipe\name",
            "file://E:/bad",
            "E:/../file.txt",
        ] {
            assert_eq!(parse(link), None, "{link}");
        }
    }

    #[test]
    fn local_positions_and_unsupported_links() {
        let base = if cfg!(windows) {
            "C:/项目"
        } else {
            "/tmp/项目"
        };
        for suffix in [":17", "#L17"] {
            assert_eq!(
                parse(&format!("{base}/lib.rs{suffix}")).unwrap().1,
                Some((17, 1))
            );
        }
        for suffix in [
            "#L0",
            ":0",
            "#L1C0",
            "#L123456789012",
            "#unknown",
            "?edit",
            "%00",
            "%ff",
        ] {
            assert_eq!(parse(&format!("{base}/lib.rs{suffix}")), None);
        }
        for link in [
            "file://remote/share/a",
            "file:////server/a",
            "file:///%2Fhost/share",
            "//server/share",
            r"\\server\share",
            "relative.md",
            "command:open",
            "javascript:alert(1)",
            "vscode://file/path",
            "data:text/plain,hi",
        ] {
            assert_eq!(parse(link), None, "{link}");
        }
    }
}
