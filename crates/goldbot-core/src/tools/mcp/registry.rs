use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    fs,
    path::{Path, PathBuf},
    sync::Arc,
    thread,
    time::{Duration, Instant},
};

use anyhow::{Result, bail};
use serde_json::Value;

use super::{
    DEFAULT_MCP_SERVERS_FILENAME, ENV_MCP_SERVERS, ENV_MCP_SERVERS_FILE, GLOBAL_MCP_CONFIG_FILES,
    GLOBAL_TOML_CONFIG_FILES, LOCAL_MCP_CONFIG_FILES, MAX_MCP_TOOLS,
    config::{
        RawServerEntry, extract_local_command_and_args, mcp_discovery_timeout,
        parse_server_entries, parse_toml_mcp_servers, walk_to_git_root_mcp,
    },
    discovery::list_tools_for_server,
    executor::{call_tool_once, call_tool_remote, tool_timeout},
    types::{
        DiscoveredTool, LocalServerSpec, McpCallResult, McpDiscoveryWarning, McpRegistry,
        McpStartupStatus, McpToolSpec, ProjectMcpBundle, RemoteServerSpec, ServerSpec,
    },
    util::{
        normalize_action_name_for_lookup, normalize_arguments_for_tool, resolve_env_var_refs,
        unique_action_name,
    },
};

const TRUSTED_MCP_FILENAME: &str = "trusted_mcp.json";

fn canonical_workspace_key(workspace: &Path) -> String {
    let canonical = fs::canonicalize(workspace).unwrap_or_else(|_| workspace.to_path_buf());
    canonical.to_string_lossy().into_owned()
}

fn read_trusted_mcp(data_dir: &Path) -> BTreeMap<String, String> {
    let path = data_dir.join(TRUSTED_MCP_FILENAME);
    fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

fn is_project_mcp_trusted(data_dir: &Path, workspace: &Path, fingerprint: &str) -> bool {
    let key = canonical_workspace_key(workspace);
    read_trusted_mcp(data_dir)
        .get(&key)
        .is_some_and(|saved| saved == fingerprint)
}

/// 将指定工作区当前版本的项目级 MCP 配置摘要写入本机信任清单（配置变更后需重新确认）。
pub fn trust_project_mcp(data_dir: &Path, workspace: &Path, fingerprint: &str) -> Result<()> {
    let mut map = read_trusted_mcp(data_dir);
    map.insert(canonical_workspace_key(workspace), fingerprint.to_owned());
    let path = data_dir.join(TRUSTED_MCP_FILENAME);
    let content = serde_json::to_string_pretty(&map)?;
    crate::tools::atomic_file::write_overwrite(&path, &content, true)?;
    Ok(())
}

impl McpRegistry {
    /// 编辑器只授权了本会话传入的服务，不在这里扫描项目或环境中的 MCP 配置。
    pub async fn for_client(servers: BTreeMap<String, ServerSpec>) -> (Self, usize) {
        use super::discovery::parse_discovered_tools_response;
        let mut registry = Self::default();
        let mut workers = tokio::task::JoinSet::new();
        for (name, mut spec) in servers {
            workers.spawn(async move {
                let started = Instant::now();
                let result = spec
                    .client_request("tools/list", serde_json::json!({}), mcp_discovery_timeout())
                    .await
                    .and_then(|value| parse_discovered_tools_response(&value));
                (name, spec, result, started.elapsed().as_millis() as u64)
            });
        }
        let mut found = BTreeMap::new();
        let mut failed = 0;
        while let Some(result) = workers.join_next().await {
            if let Ok((name, spec, Ok(tools), elapsed)) = result {
                registry.startup_ms.insert(name.clone(), elapsed);
                registry.servers.insert(name.clone(), spec);
                found.insert(name, tools);
            } else {
                // 错误可能包含命令行参数或环境信息，只向调用方返回失败数。
                failed += 1;
            }
        }
        let mut names = BTreeSet::new();
        for (server, tools) in found {
            registry.register_discovered_tools(&server, tools, &mut names);
        }
        (registry, failed)
    }

    /// 审批展示的是 prepare_call 返回的参数，执行时不能再次改写。
    pub(crate) async fn call_client_tool(
        &mut self,
        name: &str,
        arguments: Value,
    ) -> Result<McpCallResult> {
        use super::executor::parse_tool_call_response;
        let tool = self
            .resolve_tool_spec(name)
            .ok_or_else(|| anyhow::anyhow!("未知的 MCP 工具"))?;
        let params = serde_json::json!({"name":tool.tool_name, "arguments":arguments});
        let server = tool.server_name.clone();
        let spec = self
            .servers
            .get_mut(&server)
            .ok_or_else(|| anyhow::anyhow!("未知的 MCP 服务"))?;
        let value = spec
            .client_request("tools/call", params, tool_timeout())
            .await?;
        parse_tool_call_response(&value)
    }

    pub fn from_env() -> (Self, Vec<String>) {
        let workspace = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        let data_dir = crate::paths::data_dir();
        let (registry, _pending, warnings) = Self::for_workspace(&workspace, &data_dir, false);
        (registry, warnings)
    }

    /// 按显式工作区与数据目录加载本地 MCP 配置，不依赖进程当前目录。
    /// 全局及显式环境变量配置默认信任；项目仓库内发现的 MCP 配置未经确认不会自动拉起进程，
    /// 而是通过第二个返回值交由宿主请求用户授权。
    pub fn for_workspace(
        workspace: &Path,
        data_dir: &Path,
        auto_trust_project: bool,
    ) -> (Self, Option<ProjectMcpBundle>, Vec<String>) {
        Self::for_workspace_with_user_config(workspace, data_dir, auto_trust_project, true)
    }

    pub(crate) fn for_workspace_with_user_config(
        workspace: &Path,
        data_dir: &Path,
        auto_trust_project: bool,
        inherit_user_mcp: bool,
    ) -> (Self, Option<ProjectMcpBundle>, Vec<String>) {
        let mut warnings = Vec::new();

        // Explicit env override: inline JSON string.
        if inherit_user_mcp
            && let Some(v) = crate::agent::credentials::resolve_env(ENV_MCP_SERVERS)
            && !v.trim().is_empty()
        {
            let mut registry = Self::default();
            match parse_server_entries(&v) {
                Ok(entries) => Self::populate_from_entries(
                    &mut registry,
                    entries,
                    Some(workspace),
                    &mut warnings,
                ),
                Err(e) => warnings.push(format!(
                    "MCP config is invalid: {e}. MCP tools are disabled."
                )),
            }
            return (registry, None, warnings);
        }

        // Explicit env override: single file path.
        if inherit_user_mcp
            && let Some(path) = crate::agent::credentials::resolve_env(ENV_MCP_SERVERS_FILE)
        {
            let p = PathBuf::from(path);
            if !p.as_os_str().is_empty() {
                match fs::read_to_string(&p) {
                    Ok(text) if !text.trim().is_empty() => {
                        let mut registry = Self::default();
                        match parse_server_entries(&text) {
                            Ok(entries) => Self::populate_from_entries(
                                &mut registry,
                                entries,
                                Some(workspace),
                                &mut warnings,
                            ),
                            Err(e) => warnings.push(format!(
                                "MCP config `{}` is invalid: {e}. MCP tools are disabled.",
                                p.display()
                            )),
                        }
                        return (registry, None, warnings);
                    }
                    Ok(_) => return (Self::default(), None, warnings),
                    Err(e) => {
                        warnings.push(format!("failed to read MCP config `{}`: {e}", p.display()));
                        return (Self::default(), None, warnings);
                    }
                }
            }
        }

        // 1. 项目内配置：严格按会话工作区向上查找到 Git 根目录，单独收集以便确认后再启动。
        let mut project_entries: BTreeMap<String, RawServerEntry> = BTreeMap::new();
        let mut project_paths: Vec<PathBuf> = Vec::new();
        let mut managed = BTreeSet::new();
        let mut fingerprint_buf = Vec::new();
        for dir in walk_to_git_root_mcp(workspace) {
            for &sub in LOCAL_MCP_CONFIG_FILES {
                let path = dir.join(sub);
                if let Ok(text) = fs::read_to_string(&path)
                    && !text.trim().is_empty()
                {
                    match parse_server_entries(&text) {
                        Ok(entries) => {
                            let added = !entries.is_empty();
                            for (name, entry) in entries {
                                // 仅标记真正获选的根目录配置，避免同名服务被映射到错误的编辑入口。
                                if let std::collections::btree_map::Entry::Vacant(slot) =
                                    project_entries.entry(name)
                                {
                                    if dir == workspace && sub == DEFAULT_MCP_SERVERS_FILENAME {
                                        managed.insert(slot.key().clone());
                                    }
                                    slot.insert(entry);
                                }
                            }
                            if added {
                                project_paths.push(path.clone());
                                fingerprint_buf
                                    .extend_from_slice(path.to_string_lossy().as_bytes());
                                fingerprint_buf.push(0);
                                fingerprint_buf.extend_from_slice(text.as_bytes());
                                fingerprint_buf.push(0);
                            }
                        }
                        Err(e) => warnings.push(format!(
                            "MCP config `{}` is invalid: {e}. Skipped.",
                            path.display()
                        )),
                    }
                }
            }
        }

        let mut project_registry = Self::default();
        if !project_entries.is_empty() {
            Self::populate_from_entries(
                &mut project_registry,
                project_entries,
                Some(workspace),
                &mut warnings,
            );
        }

        // 2. 全局配置（用户主目录下）。
        let mut global_entries: BTreeMap<String, RawServerEntry> = BTreeMap::new();
        if inherit_user_mcp && let Some(home) = crate::paths::home_dir() {
            for &sub in GLOBAL_MCP_CONFIG_FILES {
                let path = home.join(sub);
                if let Ok(text) = fs::read_to_string(&path)
                    && !text.trim().is_empty()
                {
                    match parse_server_entries(&text) {
                        Ok(entries) => {
                            for (k, v) in entries {
                                global_entries.entry(k).or_insert(v);
                            }
                        }
                        Err(e) => warnings.push(format!(
                            "MCP config `{}` is invalid: {e}. Skipped.",
                            path.display()
                        )),
                    }
                }
            }
            for &sub in GLOBAL_TOML_CONFIG_FILES {
                let path = home.join(sub);
                if let Ok(text) = fs::read_to_string(&path)
                    && !text.trim().is_empty()
                {
                    match parse_toml_mcp_servers(&text) {
                        Ok(entries) => {
                            for (k, v) in entries {
                                global_entries.entry(k).or_insert(v);
                            }
                        }
                        Err(e) => warnings.push(format!(
                            "MCP config `{}` is invalid: {e}. Skipped.",
                            path.display()
                        )),
                    }
                }
            }
        }

        let mut registry = Self::default();
        if !global_entries.is_empty() {
            Self::populate_from_entries(
                &mut registry,
                global_entries,
                Some(workspace),
                &mut warnings,
            );
        }

        let pending_project = if project_registry.servers.is_empty() {
            None
        } else {
            managed.retain(|name| project_registry.servers.contains_key(name));
            let bundle = ProjectMcpBundle {
                workspace: workspace.to_path_buf(),
                fingerprint: crate::paths::sha256_hex(&fingerprint_buf),
                servers: project_registry.servers,
                config_paths: project_paths,
                managed,
            };
            if auto_trust_project
                || is_project_mcp_trusted(data_dir, workspace, &bundle.fingerprint)
            {
                registry.merge_project(bundle);
                None
            } else {
                Some(bundle)
            }
        };

        (registry, pending_project, warnings)
    }

    /// 只在项目配置通过信任检查后合入服务与来源信息。
    pub(crate) fn merge_project(&mut self, bundle: ProjectMcpBundle) {
        self.merge_servers(bundle.servers);
        self.project.extend(bundle.managed);
    }

    /// 合入同名服务时，新的配置优先。
    pub fn merge_servers(&mut self, servers: BTreeMap<String, ServerSpec>) {
        self.status.take();
        for (name, spec) in servers {
            self.project.remove(&name);
            self.builtin.remove(&name);
            self.startup_ms.remove(&name);
            self.servers.insert(name, spec);
        }
        self.exclude_disabled();
    }

    /// 仅在本机会话初始化时设置，后续项目授权和内置服务切换沿用同一名单。
    pub(crate) fn disable_servers(&mut self, names: Arc<BTreeSet<String>>) {
        self.disabled_names = names;
        self.exclude_disabled();
    }

    fn exclude_disabled(&mut self) {
        if self.disabled_names.is_empty() {
            return;
        }
        self.status.take();
        self.servers.retain(|name, spec| {
            if !self.disabled_names.contains(name) {
                return true;
            }
            self.disabled
                .insert(name.clone(), matches!(spec, ServerSpec::Remote(_)));
            false
        });
        self.tools
            .retain(|_, tool| !self.disabled_names.contains(&tool.server_name));
        self.failed
            .retain(|name| !self.disabled_names.contains(name));
        self.startup_ms
            .retain(|name, _| !self.disabled_names.contains(name));
    }

    fn populate_from_entries(
        registry: &mut Self,
        entries: BTreeMap<String, RawServerEntry>,
        default_cwd: Option<&Path>,
        warnings: &mut Vec<String>,
    ) {
        for (server_name, entry) in entries {
            match entry {
                RawServerEntry::Disabled(false) => {}
                RawServerEntry::Disabled(true) => warnings.push(format!(
                    "MCP server `{server_name}` config is boolean `true`; expected an object. Skipped."
                )),
                RawServerEntry::Config(cfg) => {
                    if !cfg.enabled {
                        continue;
                    }
                    let ty = cfg.r#type.to_lowercase();
                    if ty == "remote" {
                        let Some(url) = cfg.url.clone() else {
                            warnings.push(format!(
                                "MCP server `{server_name}` type `remote` is missing `url`. Skipped."
                            ));
                            continue;
                        };
                        let headers: HashMap<String, String> = cfg
                            .headers
                            .iter()
                            .map(|(k, v)| (k.clone(), resolve_env_var_refs(v)))
                            .collect();
                        registry
                            .servers
                            .insert(server_name, ServerSpec::Remote(RemoteServerSpec::new(url, headers)));
                        continue;
                    } else if ty != "local" {
                        warnings.push(format!(
                            "MCP server `{server_name}` type `{ty}` is not supported yet. Skipped."
                        ));
                        continue;
                    }
                    let Some((command, args)) = extract_local_command_and_args(&cfg) else {
                        warnings.push(format!(
                            "MCP server `{server_name}` is missing a valid command. Use either `\"command\":\"npx\"` or `\"command\":[\"npx\",\"-y\",...]`. Skipped."
                        ));
                        continue;
                    };
                    let mut env = cfg.env.clone();
                    for (k, v) in &cfg.headers {
                        env.entry(k.clone()).or_insert_with(|| v.clone());
                    }
                    // STDIO 子进程自动继承启动时的进程环境。仅校验传递名称，避免提前读取或缓存凭据。
                    if !cfg.env_vars.is_empty()
                        && let Err(e) = super::validate_env_names(env.keys().chain(&cfg.env_vars))
                    {
                        warnings.push(format!("MCP 服务 `{server_name}` 的环境变量配置无效，已跳过。{e}"));
                        continue;
                    }

                    let cwd = match cfg.cwd.map(PathBuf::from) {
                        Some(path) if path.is_absolute() => Some(path),
                        Some(relative) => {
                            Some(default_cwd.map_or(relative.clone(), |base| base.join(&relative)))
                        }
                        None => default_cwd.map(Path::to_path_buf),
                    };

                    registry.servers.insert(
                        server_name,
                        ServerSpec::Local(LocalServerSpec {
                            command,
                            args,
                            env,
                            cwd,
                            transport: cfg.transport.clone(),
                        }),
                    );
                }
            }
        }
    }

    /// Whether any MCP servers are configured (discovery not yet run).
    pub fn has_servers(&self) -> bool {
        !self.servers.is_empty()
    }

    /// 切换模型时只清理实际注入的服务，保留用户手动配置的同前缀服务。
    pub fn inject_builtin_for_backend(&mut self, backend_label: &str) {
        self.status.take();
        for name in std::mem::take(&mut self.builtin) {
            self.servers.remove(&name);
            self.tools.retain(|_, tool| tool.server_name != name);
            self.failed.retain(|failed| failed != &name);
            self.startup_ms.remove(&name);
            self.disabled.remove(&name);
        }

        const MINIMAX: &str = "builtin_minimax";
        if backend_label == "MiniMax"
            && !self.disabled.contains_key(MINIMAX)
            && let std::collections::btree_map::Entry::Vacant(slot) =
                self.servers.entry(MINIMAX.into())
        {
            let mut env = HashMap::new();
            if let Some(key) = crate::agent::credentials::resolve_key("MINIMAX_API_KEY") {
                env.insert("MINIMAX_API_KEY".to_string(), key);
            }
            env.insert(
                "MINIMAX_API_HOST".to_string(),
                "https://api.minimaxi.com".to_string(),
            );
            self.builtin.insert(MINIMAX.into());
            slot.insert(ServerSpec::Local(LocalServerSpec {
                command: "uvx".to_string(),
                args: vec!["minimax-coding-plan-mcp".to_string(), "-y".to_string()],
                env,
                cwd: None,
                transport: None,
            }));
        }
        self.exclude_disabled();
    }

    /// Run tool discovery synchronously. Intended to be called from a background thread.
    pub fn run_discovery(self) -> (Self, Vec<McpDiscoveryWarning>) {
        self.discover_with_cancel(&crate::session::TurnCancel::default())
    }

    pub(super) fn discover_with_cancel(
        mut self,
        cancel: &crate::session::TurnCancel,
    ) -> (Self, Vec<McpDiscoveryWarning>) {
        if self.servers.is_empty() {
            return (self, Vec::new());
        }
        let warnings = self.discover_tools(mcp_discovery_timeout(), cancel);
        (self, warnings)
    }

    pub fn startup_status(&self) -> McpStartupStatus {
        self.status.get_or_init(|| self.build_status()).clone()
    }

    fn build_status(&self) -> McpStartupStatus {
        let mut by_server = BTreeMap::new();
        let mut remote = BTreeSet::new();
        for (name, &is_remote) in &self.disabled {
            if is_remote {
                remote.insert(name.clone());
            }
        }
        for (name, spec) in &self.servers {
            if matches!(spec, ServerSpec::Remote(_)) {
                remote.insert(name.clone());
            }
            if !self.failed.contains(name) {
                by_server.insert(name.clone(), Vec::new());
            }
        }
        for tool in self.tools.values() {
            if let Some(specs) = by_server.get_mut(&tool.server_name) {
                specs.push(tool);
            }
        }
        let mut tools = BTreeMap::new();
        let mut tool_tokens = BTreeMap::new();
        for (server, specs) in by_server {
            if let Some(tokens) = McpToolSpec::estimate_tokens(&specs) {
                tool_tokens.insert(server.clone(), tokens);
            }
            let mut names = specs
                .into_iter()
                .map(|tool| tool.tool_name.clone())
                .collect::<Vec<_>>();
            names.sort_unstable();
            tools.insert(server, names);
        }
        McpStartupStatus {
            ok: tools
                .iter()
                .map(|(name, v)| (name.clone(), v.len()))
                .collect(),
            failed: self.failed.clone(),
            tools: tools.into(),
            remote: remote.into(),
            disabled: Arc::new(self.disabled.keys().cloned().collect()),
            project: self.project.clone().into(),
            builtin: self.builtin.clone().into(),
            startup_ms: self.startup_ms.clone().into(),
            tool_tokens: tool_tokens.into(),
        }
    }

    /// 保持稳定的工具顺序，避免发现顺序影响请求内容。
    pub(crate) fn model_tools(&self) -> impl Iterator<Item = &McpToolSpec> {
        self.tools.values().take(MAX_MCP_TOOLS)
    }

    pub(crate) fn prepare_call(
        &self,
        action_name: &str,
        arguments: &Value,
    ) -> Result<(&McpToolSpec, Value)> {
        let Some(tool) = self.resolve_tool_spec(action_name) else {
            let suggestions = self.suggest_tool_names(action_name, 5);
            if suggestions.is_empty() {
                bail!("unknown MCP tool `{action_name}`");
            }
            bail!(
                "unknown MCP tool `{action_name}`. Try one of: {}",
                suggestions.join(", ")
            );
        };

        if !arguments.is_object() {
            bail!("MCP arguments must be a JSON object");
        }

        if !self.servers.contains_key(&tool.server_name) {
            bail!(
                "MCP server `{}` is not available for tool `{}`",
                tool.server_name,
                action_name
            );
        }
        Ok((tool, normalize_arguments_for_tool(tool, arguments)))
    }

    pub fn execute_tool(&self, action_name: &str, arguments: &Value) -> Result<McpCallResult> {
        self.execute_tool_with_cancel(action_name, arguments, None)
    }

    pub fn execute_tool_with_cancel(
        &self,
        action_name: &str,
        arguments: &Value,
        cancel: Option<&crate::session::TurnCancel>,
    ) -> Result<McpCallResult> {
        let (tool, args) = self.prepare_call(action_name, arguments)?;
        match &self.servers[&tool.server_name] {
            ServerSpec::Local(server) => call_tool_once(server, &tool.tool_name, &args, cancel),
            ServerSpec::Remote(server) => call_tool_remote(server, &tool.tool_name, &args, cancel),
        }
    }

    pub(crate) fn resolve_tool_spec(&self, action_name: &str) -> Option<&McpToolSpec> {
        if let Some(spec) = self.tools.get(action_name) {
            return Some(spec);
        }

        let normalized = normalize_action_name_for_lookup(action_name)?;
        self.tools.get(&normalized)
    }

    fn suggest_tool_names(&self, action_name: &str, limit: usize) -> Vec<String> {
        let normalized = normalize_action_name_for_lookup(action_name).unwrap_or_default();
        let needle = normalized.strip_prefix("mcp_").unwrap_or(&normalized);

        let mut out: Vec<String> = self
            .tools
            .keys()
            .filter(|name| {
                let hay = name.as_str();
                if needle.is_empty() {
                    return false;
                }
                hay.contains(needle) || needle.contains(hay.trim_start_matches("mcp_"))
            })
            .take(limit)
            .cloned()
            .collect();

        if out.is_empty() {
            out.extend(self.tools.keys().take(limit).cloned());
        }
        out
    }

    fn register_discovered_tools(
        &mut self,
        server_name: &str,
        tools: Vec<DiscoveredTool>,
        used_names: &mut BTreeSet<String>,
    ) {
        for tool in tools {
            let action_name = unique_action_name(server_name, &tool.tool_name, used_names);
            self.tools.insert(
                action_name.clone(),
                McpToolSpec {
                    action_name,
                    server_name: server_name.to_string(),
                    tool_name: tool.tool_name,
                    description: tool.description,
                    read_only_hint: tool.read_only_hint,
                    destructive_hint: tool.destructive_hint,
                    input_schema: tool.input_schema,
                },
            );
        }
    }

    fn record_discovery_failure(
        &mut self,
        server_name: &str,
        error: anyhow::Error,
        warnings: &mut Vec<McpDiscoveryWarning>,
    ) {
        self.failed.push(server_name.to_string());
        warnings.push(McpDiscoveryWarning {
            server: server_name.to_string(),
            message: format!(
                "Failed to load MCP tools from `{server_name}`: {error}. Server skipped."
            ),
        });
    }

    fn discover_tools(
        &mut self,
        timeout: Duration,
        cancel: &crate::session::TurnCancel,
    ) -> Vec<McpDiscoveryWarning> {
        self.status.take();
        self.tools.clear();
        self.failed.clear();
        self.startup_ms.clear();
        let server_entries: Vec<(String, ServerSpec)> = self
            .servers
            .iter()
            .map(|(name, spec)| (name.clone(), spec.clone()))
            .collect();

        if server_entries.is_empty() {
            return Vec::new();
        }

        // 并行发现并回收所有工作线程后再交回结果。按名称排序保持工具顺序稳定。
        let mut all_results = thread::scope(|scope| {
            let workers = server_entries
                .into_iter()
                .map(|(name, server)| {
                    let worker = scope.spawn(move || {
                        // 在工作线程内计时，避免把等待其他服务结束的时间算进来。
                        let started = Instant::now();
                        let result = list_tools_for_server(&server, timeout, cancel);
                        (result, started.elapsed().as_millis() as u64)
                    });
                    (name, worker)
                })
                .collect::<Vec<_>>();
            workers
                .into_iter()
                .map(|(name, worker)| (name, worker.join()))
                .collect::<Vec<_>>()
        });
        all_results.sort_by(|a, b| a.0.cmp(&b.0));

        let mut warnings = Vec::new();
        let mut used_names = BTreeSet::new();
        for (server_name, outcome) in all_results {
            let result = match outcome {
                Ok((result, elapsed)) => {
                    self.startup_ms.insert(server_name.clone(), elapsed);
                    result
                }
                Err(_) => Err(anyhow::anyhow!("MCP 工具发现异常终止")),
            };
            match result {
                Ok(tools) => self.register_discovered_tools(&server_name, tools, &mut used_names),
                Err(e) => self.record_discovery_failure(&server_name, e, &mut warnings),
            }
        }
        warnings
    }
}
