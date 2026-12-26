"""在独立桌面上运行的 Windows x64 集成测试，需要 Python 3.11+ 和 Rust 1.100.0。"""
import ctypes
from ctypes import wintypes
import hashlib
import http.server
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import threading
import time
import tomllib
import zipfile


ROOT = Path(__file__).resolve().parents[3]
BUILD = ROOT / "target" / "debug"
VERSION = tomllib.loads((ROOT / "Cargo.toml").read_text("utf8"))["workspace"]["package"]["version"]
TAG = f"v{VERSION}"
ARCHIVE = f"goldbot-{TAG}-windows-x86_64.zip"
FILES = ("goldbot.exe", "goldesk.exe")
UI = ctypes.windll.user32
UI.SetProcessDPIAware()


def sha(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def wait(check, timeout=40):
    end = time.monotonic() + timeout
    while time.monotonic() < end:
        if value := check():
            return value
        time.sleep(.15)
    raise TimeoutError("等待隔离窗口或更新结果超时")


class Release(http.server.SimpleHTTPRequestHandler):
    def __init__(self, *args, **kwargs):
        super().__init__(*args, directory=str(args[2].root), **kwargs)

    def do_GET(self):
        self.server.requests.append(self.path)
        super().do_GET()


def build_fixture(root, base):
    # 测试副本独立编译，生产二进制没有切换更新源或跳过验证的开关。
    updater = root / "updater"
    shutil.copytree(ROOT / "crates/goldbot-updater", updater)
    updater_manifest = updater / "Cargo.toml"
    updater_manifest.write_text(
        updater_manifest.read_text("utf8").replace("version.workspace = true", 'version = "0.0.0"'),
        "utf8",
    )
    source = updater / "src/release.rs"
    code = source.read_text("utf8")
    code = code.replace(
        'format!("https://api.github.com/repos/{GITHUB_REPO}/releases/latest")',
        f'"{base}/latest".to_owned()',
    )
    code = code.replace(
        'format!("https://github.com/{GITHUB_REPO}/releases/latest")',
        f'"{base}/latest-web".to_owned()',
    )
    code = code.replace(
        'format!("https://github.com/{GITHUB_REPO}/releases/download")',
        f'"{base}".to_owned()',
    )
    assert "https://" not in code.split("#[cfg(test)]")[0]
    source.write_text(code, "utf8")

    fixture = root / "fixture"
    shutil.copytree(ROOT / "crates/goldesk", fixture)
    shutil.copy(ROOT / "Cargo.lock", fixture)
    manifest = fixture / "Cargo.toml"
    text = manifest.read_text("utf8").replace('name = "goldesk"', 'name = "goldesk-fixture"')
    text = text.replace("version.workspace = true", 'version = "0.0.0"')
    text = text.replace("../goldbot-core", (ROOT / "crates/goldbot-core").as_posix())
    text = text.replace("../goldbot-updater", updater.as_posix())
    manifest.write_text(text, "utf8")
    subprocess.run(["cargo", "+1.100.0", "build", "--offline", "--manifest-path", manifest,
                    "--target-dir", root / "build", "--config",
                    f"build.build-dir='{(ROOT / 'target').as_posix()}'"], cwd=fixture, check=True)
    return root / "build/debug/goldesk-fixture.exe"


def window(exe):
    # 只向此临时目录下的程序发送窗口消息，不改变鼠标位置或查找真实安装目录。
    command = ("Get-Process -Name goldesk -ErrorAction SilentlyContinue | "
               "Where-Object { $_.Path -eq $env:TEST_GUI -and $_.MainWindowHandle -ne 0 } | "
               "ForEach-Object { [string]$_.Id + ',' + [string]$_.MainWindowHandle }")
    data = subprocess.run(["pwsh", "-NoProfile", "-Command", command],
                          env={**os.environ, "TEST_GUI": str(exe)}, stdout=subprocess.PIPE).stdout
    if data.strip():
        return tuple(map(int, data.strip().split(b",")))


def click(handle):
    rect = wintypes.RECT()
    assert UI.GetClientRect(handle, ctypes.byref(rect))
    scale = UI.GetDpiForWindow(handle) / 96
    point = round(25 * scale) | ((rect.bottom - round(25 * scale)) << 16)
    for message, buttons in [(0x200, 0), (0x201, 1), (0x202, 0)]:
        assert UI.PostMessageW(handle, message, buttons, point)


def run_case(root, server, fixture, installed, scenario="success"):
    folder = root / (("安装版" if installed else "便携版") + "-" + scenario)
    folder.mkdir()
    data = folder / "data"
    data.mkdir()
    project = folder / "project"
    project.mkdir()
    (project / ".git").mkdir()
    (data / "mcp.json").write_bytes(b"")
    gui = folder / FILES[1]
    shutil.copy(fixture, gui)
    (folder / FILES[0]).write_bytes(b"old cli")
    keep = {"user.txt": b"user", "Goldesk.lnk": b"shortcut"}
    if installed:
        keep.update({"Uninstall-GoldBot.exe": b"uninstaller", ".goldbot-install.lock": b"existing lock"})
    for name, value in keep.items():
        (folder / name).write_bytes(value)
    env = {k: v for k, v in os.environ.items() if k in {
        "SYSTEMROOT", "WINDIR", "COMSPEC", "TEMP", "TMP", "PATH", "PATHEXT", "SYSTEMDRIVE"}}
    env.update({"GOLDBOT_MEMORY_DIR": str(data), "HOME": str(folder),
           "APPDATA": str(data), "LOCALAPPDATA": str(data), "HTTPS_PROXY": "http://127.0.0.1:9",
           "GOLDBOT_MCP_SERVERS_FILE": str(data / "mcp.json"),
           "USERPROFILE": str(folder), "NO_PROXY": "127.0.0.1"})
    (data / "goldesk.json").write_text(json.dumps({"dark": installed}), "utf8")
    server.requests.clear()
    process = subprocess.Popen([gui, "--project", project], cwd=folder, env=env)
    try:
        old, handle = wait(lambda: window(gui))
        assert old == process.pid
        wait(lambda: server.requests == ["/latest"])
        time.sleep(2)
        click(handle)
        if scenario == "current":
            time.sleep(1)
            assert process.poll() is None and server.requests == ["/latest"]
            assert sha(gui) == sha(fixture)
            print("相同版本未下载 OK")
            return
        wait(lambda: len(server.requests) == 3, 10)
        if scenario == "bad_checksum":
            wait(lambda: not list(folder.glob(".goldesk-update-*")))
            assert process.poll() is None and sha(gui) == sha(fixture)
            assert (folder / FILES[0]).read_bytes() == b"old cli"
            assert window(gui)[0] == old
            print("SHA-256 不符，原程序保持运行 OK")
            return
        assert process.wait(timeout=65) == 0
        new, _ = wait(lambda: window(gui))
        assert new != old
        wait(lambda: not list(folder.glob(".goldesk-update-*")))
        if scenario == "rollback":
            assert sha(gui) == sha(fixture)
            assert (folder / FILES[0]).read_bytes() == b"old cli"
        else:
            # 并行的工作区构建可能重新链接 target 下的程序，以此次发布快照为准。
            with zipfile.ZipFile(server.root / TAG / ARCHIVE) as package:
                for name in FILES:
                    with package.open(name) as entry:
                        assert sha(folder / name) == hashlib.file_digest(entry, "sha256").hexdigest(), name
        assert json.loads((data / "goldesk.json").read_text("utf8"))["dark"] == installed
        for name, value in keep.items():
            assert (folder / name).read_bytes() == value
        assert (folder / ".goldbot-install.lock").exists() == installed
        assert server.requests == ["/latest", f"/{TAG}/SHA256SUMS.txt", f"/{TAG}/{ARCHIVE}"]
        print(f"{folder.name} {old} -> {new} OK", flush=True)
    finally:
        if owned := window(gui):
            UI.PostMessageW(owned[1], 0x10, 0, 0)
            wait(lambda: window(gui) is None)


def publish(server, base, gui, scenario="success"):
    files = server.root / TAG
    files.mkdir(parents=True, exist_ok=True)
    with zipfile.ZipFile(files / ARCHIVE, "w", zipfile.ZIP_DEFLATED, compresslevel=1) as out:
        out.write(BUILD / FILES[0], FILES[0])
        out.write(gui, FILES[1])
        out.writestr("install.ps1", "throw 'not an updater'")
    digest = "0" * 64 if scenario == "bad_checksum" else sha(files / ARCHIVE)
    (files / "SHA256SUMS.txt").write_text(f"{digest}  dist/{ARCHIVE}\n", "utf8")
    assets = [{"name": p.name, "state": "uploaded", "size": p.stat().st_size,
               "browser_download_url": f"{base}/{TAG}/{p.name}"} for p in files.iterdir()]
    tag = "v0.0.0" if scenario == "current" else TAG
    (server.root / "latest").write_text(json.dumps({"tag_name": tag, "draft": False,
        "prerelease": False, "assets": assets}), "utf8")


def main():
    subprocess.run(["cargo", "+1.100.0", "build", "--locked", "-p", "goldesk", "-p", "GoldBot"],
                   cwd=ROOT, check=True)
    with tempfile.TemporaryDirectory(prefix="goldesk-test-") as location, \
            http.server.ThreadingHTTPServer(("127.0.0.1", 0), Release) as server:
        root = Path(location).resolve()
        server.root = root / "release"
        server.requests = []
        base = f"http://127.0.0.1:{server.server_port}"
        fixture = build_fixture(root, base)
        # 版本探测正常，主程序启动立即失败，用于验证助手真实回滚与恢复启动。
        stub = root / "stub.rs"
        stub.write_text('fn main() { if std::env::args().nth(1).as_deref()==Some("--version")'
                        ' { println!("Goldesk ' + VERSION + '"); } else { std::process::exit(1) } }', "utf8")
        subprocess.run(["rustc", "+1.100.0", stub, "-o", root / "stub.exe"], cwd=root, check=True)
        threading.Thread(target=server.serve_forever, daemon=True).start()
        try:
            publish(server, base, BUILD / FILES[1])
            for installed in (True, False):
                run_case(root, server, fixture, installed)
            for scenario in ("current", "bad_checksum", "rollback"):
                publish(server, base, root / "stub.exe", scenario)
                run_case(root, server, fixture, True, scenario)
        finally:
            server.shutdown()


if __name__ == "__main__":
    main()
