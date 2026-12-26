use std::{
    io::{BufRead, BufReader, Read, Write},
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
    time::Duration,
};

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};

use super::{
    MCP_PROTOCOL_VERSION,
    types::{LocalServerSpec, RemoteServerSpec, ServerSpec},
};

const MAX_HTTP_RESPONSE_BYTES: usize = 8 * 1024 * 1024;

fn initialize_params() -> Value {
    json!({
        "protocolVersion": MCP_PROTOCOL_VERSION,
        "capabilities": {},
        "clientInfo": {
            "name": "goldbot",
            "version": env!("CARGO_PKG_VERSION")
        }
    })
}

struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        crate::tools::shell::terminate_child_process(&mut self.0);
    }
}

pub(super) struct StdioMcpSession {
    child: Option<ChildGuard>,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next_id: u64,
    wire_format: StdioWireFormat,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StdioWireFormat {
    Framed,
    LineDelimited,
}

impl StdioMcpSession {
    pub(super) fn spawn(spec: &LocalServerSpec) -> Result<Self> {
        let wire_format = detect_stdio_wire_format(spec);
        let mut command = local_command(spec);
        command
            .args(&spec.args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        if let Some(cwd) = &spec.cwd {
            command.current_dir(cwd);
        }
        for (k, v) in &spec.env {
            command.env(k, v);
        }

        let mut child = crate::tools::shell::spawn_process_group(&mut command)
            .context("failed to spawn MCP server command")?;

        let stdin = child.stdin.take().context("MCP server has no stdin")?;
        let stdout = child.stdout.take().context("MCP server has no stdout")?;

        Ok(Self {
            child: Some(ChildGuard(child)),
            stdin,
            stdout: BufReader::new(stdout),
            next_id: 1,
            wire_format,
        })
    }

    /// 在后台线程执行单次 stdio 请求；超时或取消时先终止进程组以唤醒阻塞读取并回收线程。
    pub(super) fn blocking_request_with_cancel(
        spec: &LocalServerSpec,
        method: &'static str,
        params: Value,
        timeout: Duration,
        cancel: Option<&crate::session::TurnCancel>,
    ) -> Result<Value> {
        let mut session = Self::spawn(spec)?;
        let child = session.child.take();
        let (tx, rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            let result = session
                .initialize()
                .and_then(|()| session.request(method, params));
            let _ = tx.send(result);
        });

        let deadline = std::time::Instant::now() + timeout;
        let outcome = loop {
            if cancel.is_some_and(crate::session::TurnCancel::is_cancelled) {
                break Err(anyhow::anyhow!("MCP 请求已取消"));
            }
            let now = std::time::Instant::now();
            if now >= deadline {
                break Err(anyhow::anyhow!(
                    "MCP stdio `{method}` timed out after {}ms",
                    timeout.as_millis()
                ));
            }
            let slice = (deadline - now).min(Duration::from_millis(50));
            match rx.recv_timeout(slice) {
                Ok(result) => break result,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    break Err(anyhow::anyhow!("MCP worker terminated unexpectedly"));
                }
            }
        };

        // 先终止子进程组使管道立即 EOF，再等待工作线程退出，杜绝线程与子进程泄漏。
        drop(child);
        let _ = worker.join();
        outcome
    }

    /// 由等待方持有进程。超时、会话取消或断开连接时，先终止进程再释放管道。
    pub(super) async fn client_request(
        spec: &LocalServerSpec,
        method: &'static str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value> {
        let mut session = Self::spawn(spec)?;
        let _child = session.child.take();
        let worker = tokio::task::spawn_blocking(move || {
            session.initialize()?;
            session.request(method, params)
        });
        tokio::time::timeout(timeout, worker).await??
    }

    pub(super) fn initialize(&mut self) -> Result<()> {
        let response = self.request("initialize", initialize_params())?;

        if let Some(msg) = extract_jsonrpc_error(&response) {
            bail!("initialize error: {msg}");
        }

        self.notify("notifications/initialized", json!({}))
    }

    fn notify(&mut self, method: &str, params: Value) -> Result<()> {
        self.send(&json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params
        }))
    }

    pub(super) fn request(&mut self, method: &str, params: Value) -> Result<Value> {
        let id = self.next_id;
        self.next_id += 1;

        self.send(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params
        }))?;

        loop {
            let message = self.read()?;
            if message.get("id").and_then(Value::as_u64) == Some(id) {
                return Ok(message);
            }
        }
    }

    fn send(&mut self, message: &Value) -> Result<()> {
        match self.wire_format {
            StdioWireFormat::Framed => {
                let payload = serde_json::to_vec(message)?;
                write!(self.stdin, "Content-Length: {}\r\n\r\n", payload.len())?;
                self.stdin.write_all(&payload)?;
            }
            StdioWireFormat::LineDelimited => {
                let payload = serde_json::to_string(message)?;
                self.stdin.write_all(payload.as_bytes())?;
                self.stdin.write_all(b"\n")?;
            }
        }
        self.stdin.flush()?;
        Ok(())
    }

    fn read(&mut self) -> Result<Value> {
        match self.wire_format {
            StdioWireFormat::Framed => self.read_framed(),
            StdioWireFormat::LineDelimited => self.read_line_delimited(),
        }
    }

    fn read_framed(&mut self) -> Result<Value> {
        const MAX_STDIO_FRAME_BYTES: usize = 16 * 1024 * 1024;
        let mut content_length: Option<usize> = None;
        let mut line = String::new();

        loop {
            line.clear();
            let n = self.stdout.read_line(&mut line)?;
            if n == 0 {
                bail!("MCP server closed output stream");
            }
            let trimmed = line.trim_end_matches(['\r', '\n']);
            if trimmed.is_empty() {
                break;
            }
            if let Some((name, rest)) = trimmed.split_once(':')
                && name.trim().eq_ignore_ascii_case("content-length")
            {
                let len = rest
                    .trim()
                    .parse::<usize>()
                    .context("invalid Content-Length header")?;
                anyhow::ensure!(
                    len <= MAX_STDIO_FRAME_BYTES,
                    "MCP frame exceeds 16 MiB limit"
                );
                content_length = Some(len);
            }
        }

        let len = content_length.context("missing Content-Length header")?;
        let mut body = vec![0u8; len];
        self.stdout.read_exact(&mut body)?;
        serde_json::from_slice::<Value>(&body).context("invalid JSON-RPC payload")
    }

    fn read_line_delimited(&mut self) -> Result<Value> {
        let mut line = String::new();
        loop {
            line.clear();
            let n = self.stdout.read_line(&mut line)?;
            if n == 0 {
                bail!("MCP server closed output stream");
            }
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
                return Ok(v);
            }
            if let Ok(v) = serde_json::from_str::<Value>(&line) {
                return Ok(v);
            }
        }
    }
}

pub(super) fn extract_jsonrpc_error(value: &Value) -> Option<String> {
    let err = value.get("error")?;
    let code = err.get("code").and_then(Value::as_i64).unwrap_or_default();
    let message = err
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("unknown JSON-RPC error");
    let data = err.get("data").and_then(|v| {
        let pretty = serde_json::to_string(v).ok()?;
        (!pretty.is_empty()).then_some(pretty)
    });

    Some(match data {
        Some(d) => format!("code={code}, message={message}, data={d}"),
        None => format!("code={code}, message={message}"),
    })
}

fn local_command(spec: &LocalServerSpec) -> Command {
    // Windows 的 Node 安装通常只有 npx.cmd。直接运行同目录的 Node 入口，
    // 保持参数边界，不把用户参数拼成 cmd.exe 命令行。
    #[cfg(windows)]
    if spec.command.eq_ignore_ascii_case("npx") {
        let path = spec
            .env
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("PATH"))
            .map(|(_, v)| std::ffi::OsString::from(v))
            .or_else(|| std::env::var_os("PATH"));
        if let Some(path) = path
            && let Some(command) = windows_npx(&path)
        {
            return command;
        }
    }
    Command::new(&spec.command)
}

#[cfg(windows)]
fn windows_npx(path: &std::ffi::OsStr) -> Option<Command> {
    for dir in std::env::split_paths(path).filter(|p| p.is_absolute()) {
        if dir.join("npx.exe").is_file() {
            return None;
        }
        if !dir.join("npx.cmd").is_file() {
            continue;
        }
        let node = dir.join("node.exe");
        let cli = dir.join("node_modules/npm/bin/npx-cli.js");
        if !node.is_file() || !cli.is_file() {
            return None;
        }
        let mut command = Command::new(node);
        command.arg(cli);
        return Some(command);
    }
    None
}

#[cfg(all(windows, test))]
#[test]
fn npx_uses_installed_node_without_a_shell_and_respects_exe_precedence() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("node install");
    let cli = dir.join("node_modules/npm/bin/npx-cli.js");
    std::fs::create_dir_all(cli.parent().unwrap()).unwrap();
    for file in [dir.join("npx.cmd"), dir.join("node.exe"), cli.clone()] {
        std::fs::write(file, "").unwrap();
    }
    let command = windows_npx(dir.as_os_str()).unwrap();
    assert_eq!(command.get_program(), dir.join("node.exe"));
    assert_eq!(command.get_args().collect::<Vec<_>>(), [cli.as_os_str()]);
    std::fs::write(dir.join("npx.exe"), "").unwrap();
    assert!(windows_npx(dir.as_os_str()).is_none());
}

fn detect_stdio_wire_format(spec: &LocalServerSpec) -> StdioWireFormat {
    // Explicit config takes priority.
    if let Some(t) = &spec.transport {
        return match t.to_ascii_lowercase().as_str() {
            "framed" | "lsp" | "content-length" => StdioWireFormat::Framed,
            _ => StdioWireFormat::LineDelimited,
        };
    }
    // MCP stdio standard is newline-delimited JSON; default to that.
    StdioWireFormat::LineDelimited
}

/// HTTP 请求的超时覆盖握手、通知和实际调用，取消时直接释放请求和响应流。
impl ServerSpec {
    pub(super) async fn client_request(
        &mut self,
        method: &'static str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value> {
        match self {
            Self::Local(spec) => {
                StdioMcpSession::client_request(spec, method, params, timeout).await
            }
            Self::Remote(spec) => {
                tokio::time::timeout(timeout, spec.client_request(method, params)).await?
            }
        }
    }
}

impl RemoteServerSpec {
    async fn client_request(&mut self, method: &str, params: Value) -> Result<Value> {
        // 只复用本会话已完成握手的连接。失败或取消后，下一次调用重新握手，不重放操作。
        let mut session = match self.session.take() {
            Some(session) => session,
            None => {
                let mut session = RemoteMcpSession::new(self, true)?;
                session.initialize().await?;
                session
            }
        };
        let response = session.request(method, params).await?;
        self.session = Some(session);
        // 远端错误详情可能含认证信息，不能直接写入模型上下文或会话历史。
        if response.get("error").is_some() || response["result"]["isError"] == true {
            bail!("MCP 服务返回错误");
        }
        // 某些网关会把认证失败的诊断包装成成功结果。拒绝原样回显的凭据和服务地址。
        if self.contains_credentials(&response["result"]) {
            bail!("MCP 返回内容包含连接配置");
        }
        Ok(response)
    }

    fn contains_credentials(&self, result: &Value) -> bool {
        fn sensitive(name: &str) -> bool {
            let key = name.to_ascii_lowercase();
            [
                "authorization",
                "cookie",
                "token",
                "api-key",
                "api_key",
                "apikey",
                "secret",
                "password",
                "signature",
            ]
            .iter()
            .any(|part| key.contains(part))
        }
        let text = result.to_string();
        let contains = |value: &str| {
            // 短标识也可能出现在 JSON 的字段名中，仅匹配完整值。
            if value.is_empty() {
                return false;
            }
            let quoted = Value::String(value.to_owned()).to_string();
            if value.len() < 6 {
                text.contains(&quoted)
            } else {
                text.contains(&quoted[1..quoted.len() - 1])
            }
        };
        let Some(session) = &self.session else {
            return false;
        };
        contains(&self.url)
            || session
                .session_id
                .as_ref()
                .and_then(|id| id.to_str().ok())
                .is_some_and(contains)
            || session
                .url
                .query_pairs()
                .any(|(key, value)| sensitive(&key) && contains(&value))
            || self.headers.iter().any(|(name, value)| {
                sensitive(name)
                    && (contains(value)
                        || value
                            .split_once(' ')
                            .is_some_and(|(_, token)| contains(token)))
            })
    }
}

#[derive(Clone)]
pub(super) struct RemoteMcpSession {
    url: reqwest::Url,
    client: reqwest::Client,
    next_id: u64,
    session_id: Option<reqwest::header::HeaderValue>,
    version: Option<String>,
}

impl RemoteMcpSession {
    fn new(spec: &RemoteServerSpec, external: bool) -> Result<Self> {
        use reqwest::header::{HeaderMap, HeaderName, HeaderValue};

        let url = reqwest::Url::parse(&spec.url)?;
        if !matches!(url.scheme(), "http" | "https") {
            bail!("MCP 服务必须使用 HTTP 或 HTTPS");
        }
        let mut headers = HeaderMap::new();
        for (key, value) in &spec.headers {
            let name = HeaderName::from_bytes(key.as_bytes())?;
            // 避免自定义头改变路由、消息边界或协议协商结果。
            if matches!(
                name.as_str(),
                "host"
                    | "content-length"
                    | "transfer-encoding"
                    | "content-type"
                    | "accept"
                    | "mcp-session-id"
                    | "mcp-protocol-version"
            ) {
                continue;
            }
            let mut value = HeaderValue::from_str(value)?;
            value.set_sensitive(true);
            headers.try_insert(name, value).context("MCP 请求头过多")?;
        }
        let mut builder = reqwest::Client::builder().default_headers(headers);
        if external {
            // 禁止将客户端的私有请求头转发到另一个地址。
            builder = builder.redirect(reqwest::redirect::Policy::none());
        }
        let client = builder.build().context("无法创建 MCP HTTP 客户端")?;
        Ok(Self {
            url,
            client,
            next_id: 1,
            session_id: None,
            version: None,
        })
    }

    /// 终端的同步入口已在阻塞线程中执行，沿用对无状态服务的兼容处理，并支持超时与取消。
    pub(super) fn blocking_request(
        spec: &RemoteServerSpec,
        method: &str,
        params: Value,
        timeout: Duration,
        cancel: Option<&crate::session::TurnCancel>,
    ) -> Result<Value> {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(async {
                let mut session = Self::new(spec, false)?;
                let run = async {
                    let _ = tokio::time::timeout(timeout, session.initialize()).await;
                    tokio::time::timeout(timeout, session.request(method, params)).await?
                };
                if let Some(cancel) = cancel {
                    tokio::select! {
                        biased;
                        _ = cancel.cancelled() => bail!("MCP 请求已取消"),
                        result = run => result,
                    }
                } else {
                    run.await
                }
            })
    }

    async fn initialize(&mut self) -> Result<()> {
        let response = self.request("initialize", initialize_params()).await?;
        if !response["result"].is_object() {
            bail!("MCP 初始化失败");
        }
        self.version = Some(
            response["result"]["protocolVersion"]
                .as_str()
                .unwrap_or(MCP_PROTOCOL_VERSION)
                .to_owned(),
        );
        self.post(&json!({
            "jsonrpc":"2.0", "method":"notifications/initialized", "params":{}
        }))
        .await?;
        Ok(())
    }

    async fn post(&self, payload: &Value) -> Result<reqwest::Response> {
        let mut req = self
            .client
            .post(self.url.clone())
            .header("Accept", "application/json, text/event-stream");
        if let Some(version) = &self.version {
            req = req.header("MCP-Protocol-Version", version);
        }
        if let Some(id) = &self.session_id {
            req = req.header("MCP-Session-Id", id);
        }
        let response = req
            .json(payload)
            .send()
            .await
            .context("MCP HTTP 请求失败")?;
        if !response.status().is_success() {
            bail!("MCP HTTP 请求失败（{}）", response.status().as_u16());
        }
        Ok(response)
    }

    async fn request(&mut self, method: &str, params: Value) -> Result<Value> {
        let id = self.next_id;
        self.next_id += 1;
        let response = self
            .post(&json!({
                "jsonrpc": "2.0", "id":id, "method":method, "params":params
            }))
            .await?;
        if method == "initialize"
            && let Some(value) = response.headers().get("MCP-Session-Id")
        {
            let mut sid = value.clone();
            sid.set_sensitive(true);
            self.session_id = Some(sid);
        }
        read_http_response(response, id).await
    }
}

/// Streamable HTTP 的 POST 响应可为 JSON 或事件流。匹配到响应即返回，无需等待连接关闭。
async fn read_http_response(mut response: reqwest::Response, id: u64) -> Result<Value> {
    let stream = response
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(';').next())
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("text/event-stream"));
    let mut body = Vec::new();
    let mut event = Vec::new();
    let mut total = 0;
    while let Some(chunk) = response.chunk().await? {
        total += chunk.len();
        if total > MAX_HTTP_RESPONSE_BYTES {
            bail!("MCP HTTP 响应过大");
        }
        if !stream {
            body.extend_from_slice(&chunk);
            continue;
        }
        for part in chunk.split_inclusive(|&b| b == b'\n') {
            body.extend_from_slice(part);
            if !part.ends_with(b"\n") {
                continue;
            }
            let line = body.trim_ascii_end();
            if line.is_empty() && !event.is_empty() {
                if let Ok(value) = serde_json::from_slice::<Value>(&event)
                    && is_response(&value, id)
                {
                    return Ok(value);
                }
                event.clear();
            } else if let Some(data) = line.strip_prefix(b"data:") {
                event.extend_from_slice(data);
                event.push(b'\n');
            }
            body.clear();
        }
    }
    if stream {
        if !body.is_empty()
            && let Some(data) = body.trim_ascii_end().strip_prefix(b"data:")
        {
            event.extend_from_slice(data);
        }
        if !event.is_empty()
            && let Ok(value) = serde_json::from_slice::<Value>(&event)
            && is_response(&value, id)
        {
            return Ok(value);
        }
    } else if let Ok(value) = serde_json::from_slice::<Value>(&body)
        && is_response(&value, id)
    {
        return Ok(value);
    }
    bail!("MCP HTTP 响应缺少匹配的 JSON-RPC 结果")
}

fn is_response(value: &Value, id: u64) -> bool {
    value["id"] == id && (value.get("result").is_some() || value.get("error").is_some())
}
