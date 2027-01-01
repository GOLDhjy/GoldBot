//! 模型原生函数声明和参数校验。只解析 tool_calls 中的参数，正文不参与工具分派。

use std::{
    collections::{BTreeMap, HashSet},
    fmt,
    hash::{DefaultHasher, Hash, Hasher},
    num::NonZeroU64,
    path::Path,
    sync::LazyLock,
};

use anyhow::{Context, Result, anyhow, bail, ensure};
use serde::de::{
    self, DeserializeOwned, DeserializeSeed, Deserializer, MapAccess, SeqAccess, Visitor,
};
use serde_json::{Map, Value, json};

use super::{
    dag::{TaskGraph, validate_graph},
    profile::ExecutionPolicy,
    sub_agent::MAX_WAIT_MS,
};
use crate::types::{
    AgentAction, AgentIdentity, ArgumentDiagnostic, ArgumentIssue, AssistMode, LlmAction, Question,
    TextEdit, TodoItem, ToolName,
};

const MODES: &[&str] = &["agent", "yolo", "plan"];

// 问答会进入模型上下文和明文历史。拦截常见的直接索取凭据的提问，保留普通配置选择。
static SECRET_REQUEST: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(concat!(
        r"(?i)(?:\b(?:enter|provide|paste|send|type|share|what is)\s+(?:(?:your|the|a)\s+)?",
        r"(?:api[ _-]?key|password|passphrase|private key|(?:access |auth )?token|verification code|credit card number)\b",
        r"|(?:输入|填写|粘贴|提供|发送|告诉我)(?:你[的]?|您的)?(?:登录|账户|账号)?\s*",
        r"(?:密码|口令|密钥|私钥|验证码|令牌|银行卡号|信用卡号|api[ _-]?key|token))"
    )).expect("凭据请求的固定正则表达式应有效")
});

pub(crate) fn function(name: &str, description: &str, parameters: Value) -> Value {
    json!({
        "type": "function",
        "function": {"name": name, "description": description, "parameters": parameters}
    })
}

fn object(properties: Value, required: &[&str]) -> Value {
    json!({
        "type": "object",
        "properties": properties,
        "required": required,
        "additionalProperties": false
    })
}

fn tool(name: &str, description: &str, properties: Value, required: &[&str]) -> Value {
    function(name, description, object(properties, required))
}

fn string() -> Value {
    json!({"type":"string","minLength":1})
}

fn one_of(values: &[&str]) -> Value {
    json!({"type":"string","enum":values})
}

fn agent_fields(mut fields: Value) -> Value {
    fields["name"] = json!({
        "type":"string","minLength":1,
        "description":"Choose a short name for this worker. Omit for a general worker."
    });
    fields["instructions"] = json!({
        "type":"string","minLength":1,
        "description":"Give this worker a specific focus, method or output format. Permissions stay unchanged."
    });
    fields["template"] = json!({
        "type":"string","minLength":1,
        "description":"Optional project Markdown preset. Pass the bare name using letters, numbers, _ or - without a path or .md extension."
    });
    fields["role"] = json!({
        "type":"string","minLength":1,
        "description":"Legacy alias for name. Prefer name and specify it only once."
    });
    fields
}

fn graph_parameters(policy: ExecutionPolicy) -> Value {
    let mut fields = agent_fields(json!({
        "id":string(),
        "task":string(),
        "system_prompt":{"type":"string","minLength":1,"description":"Legacy alias for instructions. Use only one."},
        "depends_on":{"type":"array","items":string(),"uniqueItems":true},
        "input_merge":one_of(&["concat","structured"])
    }));
    if policy.allow_worker_model_override {
        fields["model"] = string();
    }
    let node = object(fields, &["id", "task"]);
    object(
        json!({
            "nodes":{"type":"array","minItems":1,"items":node},
            "output_nodes":{
                "type":"array","items":string(),"uniqueItems":true,
                "description":"Defaults to leaf nodes."
            },
            "output_merge":one_of(&["all","concat","first"])
        }),
        &["nodes"],
    )
}

/// 仅向模型声明当前执行器能处理的内置工具。实际执行仍须经过权限和路径检查。
pub(crate) fn worker_tools(read_only: bool) -> Vec<Value> {
    let positive = json!({"type":"integer","minimum":1});
    let search = json!({
        "pattern":string(),
        "path":{
            "type":"string","minLength":1,"default":".",
            "description":"Use the narrowest relevant path. Traversal skips build outputs, node_modules and Unreal Engine Content by default. Specify a skipped directory directly to search it."
        }
    });
    let mut tools = vec![
        tool(
            ToolName::READ,
            "Read a UTF-8 file with line numbers. Optional offset is one-based and limit counts lines.",
            json!({"path":string(),"offset":positive,"limit":positive}),
            &["path"],
        ),
        tool(
            ToolName::SEARCH,
            "Search file contents by regex or literal text.",
            search.clone(),
            &["pattern"],
        ),
        tool(
            ToolName::GLOB,
            "Find files by glob (e.g. **/*.rs), respecting .gitignore and sorting by modification time.",
            search,
            &["pattern"],
        ),
        tool(
            ToolName::SKILL,
            "Load a listed skill by its exact name.",
            json!({"name":string()}),
            &["name"],
        ),
    ];
    if read_only {
        return tools;
    }
    let replace_edit = object(
        json!({
            "oldText": {
                "type": "string",
                "description": "Exact text for one targeted replacement. It must be unique in the original file and must not overlap with any other edits[].oldText in the same call."
            },
            "newText": {
                "type": "string",
                "description": "Replacement text for this targeted edit."
            }
        }),
        &["oldText", "newText"],
    );
    tools.extend([
        tool(
            ToolName::WRITE,
            "Write a whole file including trailing newlines. Use write for new files or complete rewrites; use read before overwriting an existing file.",
            json!({"path":string(),"content":{"type":"string"}}),
            &["path", "content"],
        ),
        tool(
            ToolName::UPDATE,
            "Edit a single file using exact text replacement. Every edits[].oldText must match a unique, non-overlapping region of the original file. If two changes affect the same block or nearby lines, merge them into one edit instead of emitting overlapping edits. Do not include large unchanged regions just to connect distant changes.",
            json!({
                "path": {
                    "type": "string",
                    "minLength": 1,
                    "description": "Path to the file to edit (relative or absolute)"
                },
                "edits": {
                    "type": "array",
                    "minItems": 1,
                    "items": replace_edit,
                    "description": "One or more targeted replacements. Each edit is matched against the original file, not incrementally. Do not include overlapping or nested edits. If two changes touch the same block or nearby lines, merge them into one edit instead."
                }
            }),
            &["path", "edits"],
        ),
        tool(
            ToolName::SHELL,
            "Run a shell command in the workspace. Prefer native file tools for file operations.",
            json!({"command":string()}),
            &["command"],
        ),
        tool(
            ToolName::WEB_SEARCH,
            "Search the web for current or online information.",
            json!({"query":string()}),
            &["query"],
        ),
    ]);
    tools
}

/// 声明与运行时检查使用相同的宿主和模式。第三方工具不参与内置路径授权。
pub(crate) fn apply_file_rules(tools: &mut Vec<Value>, policy: ExecutionPolicy, mode: AssistMode) {
    if policy.check_shell(mode).is_err() {
        tools.retain(|tool| tool["function"]["name"] != ToolName::SHELL);
    }
    let external_rule = policy
        .uses_mode_managed_external_files()
        .then_some(match mode {
            AssistMode::Plan => " Read-only access includes paths outside the workspace.",
            AssistMode::Off => {
                " For outside paths, call this tool directly. The host requests consent before access."
            }
            AssistMode::Yolo => {
                " Full access includes paths outside the workspace under the current OS account."
            }
        });
    let one_time_shell = mode == AssistMode::Off && policy.one_time_command_approval;
    if external_rule.is_none() && !one_time_shell {
        return;
    }
    for tool in tools {
        let function = &mut tool["function"];
        if one_time_shell && function["name"] == ToolName::SHELL {
            function["description"] = json!(
                "Request one specific shell command. Each call needs explicit one-time approval. The command runs as the current OS user and can access files outside the workspace. Use native file tools for files. Never bypass a denial with a script."
            );
        }
        if let Some(rule) = external_rule
            && matches!(
                function["name"].as_str(),
                Some(
                    ToolName::READ
                        | ToolName::SEARCH
                        | ToolName::GLOB
                        | ToolName::WRITE
                        | ToolName::UPDATE
                )
            )
            && let Some(Value::String(description)) = function.get_mut("description")
        {
            description.push_str(rule);
        }
    }
}

pub(super) fn add_memory_tools(tools: &mut Vec<Value>, read_only: bool) {
    tools.push(tool(
        ToolName::MEMORY_SEARCH,
        "Search active project decisions by topic. Returns only matching notes and stable ids.",
        json!({"query":string()}),
        &["query"],
    ));
    if !read_only {
        tools.extend([
            tool(ToolName::MEMORY_ADD,"Save one complete durable decision quoted from the latest user statement.", json!({"note":string()}), &["note"]),
            tool(ToolName::MEMORY_UPDATE,"Replace the unique rule explicitly changed by the user. Use its id from search and the complete new decision.",json!({"id":string(),"note":string()}), &["id","note"]),
            tool(ToolName::MEMORY_INVALIDATE,"Mark a specific rule explicitly retired by the user inactive. Use its id from search.",json!({"id":string()}), &["id"])
        ]);
    }
}

pub(crate) fn tools(policy: ExecutionPolicy, read_only: bool) -> Vec<Value> {
    let mut tools = worker_tools(read_only);
    let positive = json!({"type":"integer","minimum":1});
    let item = object(
        json!({
            "label":string(),"status":one_of(&["pending","running","done"])
        }),
        &["label", "status"],
    );
    tools.extend([
        tool(
            ToolName::PLAN,
            "Present the full plan with numbered steps in Markdown.",
            json!({"content":string()}),
            &["content"],
        ),
        tool(
            ToolName::QUESTION,
            "Ask for one user decision as the last call in a batch. Provide at least one option even when allow_custom is true for free text. When you have a clear recommendation, place it first in options and set recommended to true without writing a recommended tag inside the option text. Never request passwords, secrets, authentication codes or payment details.",
            json!({
                "text":string(),"options":{"type":"array","items":string(),"minItems":1},
                "allow_custom":{"type":"boolean","default":false},
                "recommended":{"type":"boolean","default":false}
            }),
            &["text","options"],
        ),
        tool(
            ToolName::TODO,
            "Replace the progress checklist with all current steps and statuses.",
            json!({"items":{"type":"array","items":item}}),
            &["items"],
        ),
        function(
            ToolName::SUB_AGENT,
            "Delegate a DAG of self-contained tasks with unique IDs. Use depends_on for prerequisites.",
            graph_parameters(policy),
        ),
        tool(
            ToolName::SPAWN_AGENT,
            "Start a background worker with a self-contained prompt. Independent workers can start together. Results arrive automatically.",
            agent_fields(json!({"description":string(),"prompt":string()})),
            &["description","prompt"],
        ),
        tool(
            ToolName::SEND_MESSAGE,
            "Send new instructions or context to a running worker.",
            json!({"agent_id":positive,"message":string()}),
            &["agent_id","message"],
        ),
        tool(
            ToolName::RESUME_AGENT,
            "Continue a resumable dynamic worker with its existing context, including across turns. Use the agent_id from list_agents.",
            json!({"agent_id":positive,"message":string(),
                "description":{"type":"string","minLength":1,"description":"Short public label for this follow-up, without private instructions."}
            }),
            &["agent_id","message"],
        ),
        tool(
            ToolName::LIST_AGENTS,
            "List dynamic workers in this open session, their agent_id, status and resumable flag. Check this before assigning related follow-ups.",
            json!({}),
            &[],
        ),
        tool(
            ToolName::WAIT_AGENT,
            "Optionally rest until a result, user input or timeout. Omit agent_id for any result. Another worker can wake a targeted wait. Status 'waiting' leaves the target running. Results are delivered once, here or automatically.",
            json!({
                "agent_id":positive,
                "timeout_ms":{"type":"integer","minimum":1,"maximum":MAX_WAIT_MS,"default":MAX_WAIT_MS}
            }),
            &[],
        ),
        tool(
            ToolName::CANCEL_AGENT,
            "Request cancellation of one background worker. Its final status will be reported automatically.",
            json!({"agent_id":positive}),
            &["agent_id"],
        ),
    ]);
    if !read_only && policy.allow_model_mode_change {
        tools.push(tool(
            ToolName::SET_MODE,
            "Enter plan mode or reduce local permissions. Only the user can leave plan mode or enable Yolo.",
            json!({"mode":one_of(MODES)}),
            &["mode"],
        ));
    }
    if !read_only && policy.allows_mcp_setup() {
        tools.push(tool(
            ToolName::CREATE_MCP,
            "Configure a local MCP server only when requested. Restart GoldBot to activate.",
            json!({
                "name":string(),
                "command":{
                    "type":"array","items":{"type":"string"},"minItems":1,
                    "description":"Executable followed by its arguments."
                },
                "env":{"type":"object","additionalProperties":{"type":"string"}},
                "cwd":string()
            }),
            &["name", "command"],
        ));
    }
    tools
}

#[derive(Debug, Clone)]
pub(super) struct ArgumentError {
    pub diagnostic: ArgumentDiagnostic,
    pub fingerprint: u64,
}

impl ArgumentError {
    // 只回显内置工具声明中的顶层字段。MCP 参数、环境变量名等都可能含有敏感信息。
    pub fn new(
        call: usize,
        name: &str,
        raw: &str,
        kind: ArgumentIssue,
        field: Option<&str>,
    ) -> Self {
        static BUILTINS: LazyLock<Vec<Value>> =
            LazyLock::new(|| tools(ExecutionPolicy::LOCAL, false));
        let schema = BUILTINS.iter().find(|t| t["function"]["name"] == name);
        let properties = schema.map(|tool| &tool["function"]["parameters"]["properties"]);
        let field = field.filter(|key| properties.and_then(|p| p.get(*key)).is_some());
        // 调用 ID 在重试时会变化，只在内存中比较工具名和参数原文。
        let mut hash = DefaultHasher::new();
        (name, raw).hash(&mut hash);
        Self {
            diagnostic: ArgumentDiagnostic {
                call,
                kind,
                tool: schema.map(|_| name.to_owned()),
                field: field.map(str::to_owned),
            },
            fingerprint: hash.finish(),
        }
    }
}

impl fmt::Display for ArgumentError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let info = &self.diagnostic;
        write!(f, "第 {} 个调用校验失败，", info.call)?;
        if let Some(name) = &info.tool {
            write!(f, "{name} 参数")?;
        } else {
            f.write_str("工具参数")?;
        }
        match info.kind {
            ArgumentIssue::DuplicateField => match &info.field {
                Some(name) => write!(f, " {name} 重复"),
                None => f.write_str("字段重复"),
            },
            ArgumentIssue::InvalidJson => f.write_str(" JSON 无效"),
            ArgumentIssue::NotObject => f.write_str("必须是 JSON 对象"),
            ArgumentIssue::InvalidParameters => f.write_str("校验失败"),
        }
    }
}

impl std::error::Error for ArgumentError {}

// 直接反序列化为 Value 会让后出现的同名字段覆盖前值。每一层都要拒绝歧义，
// 包括动态 MCP 参数和嵌套的任务节点，避免预览、审批和执行使用不同参数。
struct JsonVisitor<'a> {
    top_level: bool,
    duplicate: &'a mut Option<String>,
}

impl JsonVisitor<'_> {
    fn nested(&mut self) -> JsonVisitor<'_> {
        JsonVisitor {
            top_level: false,
            duplicate: self.duplicate,
        }
    }
}

impl<'de> DeserializeSeed<'de> for JsonVisitor<'_> {
    type Value = Value;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Value, D::Error> {
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for JsonVisitor<'_> {
    type Value = Value;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("有效的 JSON 参数")
    }

    fn visit_map<A: MapAccess<'de>>(mut self, mut map: A) -> Result<Value, A::Error> {
        let mut fields = Map::new();
        while let Some(key) = map.next_key::<String>()? {
            if fields.contains_key(&key) {
                // 嵌套字段名不参与诊断，空字符串也不会匹配内置参数。
                *self.duplicate = Some(if self.top_level { key } else { String::new() });
                return Err(de::Error::custom("参数字段重复"));
            }
            fields.insert(key, map.next_value_seed(self.nested())?);
        }
        Ok(Value::Object(fields))
    }

    fn visit_seq<A: SeqAccess<'de>>(mut self, mut seq: A) -> Result<Value, A::Error> {
        let mut values = Vec::new();
        while let Some(value) = seq.next_element_seed(self.nested())? {
            values.push(value);
        }
        Ok(Value::Array(values))
    }

    fn visit_bool<E>(self, value: bool) -> Result<Value, E> {
        Ok(value.into())
    }

    fn visit_i64<E>(self, value: i64) -> Result<Value, E> {
        Ok(value.into())
    }

    fn visit_u64<E>(self, value: u64) -> Result<Value, E> {
        Ok(value.into())
    }

    fn visit_f64<E>(self, value: f64) -> Result<Value, E> {
        Ok(value.into())
    }

    fn visit_str<E>(self, value: &str) -> Result<Value, E> {
        Ok(value.into())
    }

    fn visit_unit<E>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }
}

struct Arguments(Map<String, Value>);

impl Arguments {
    fn optional<T: DeserializeOwned>(&mut self, key: &str) -> Result<Option<T>> {
        self.0
            .remove(key)
            .map(serde_json::from_value)
            .transpose()
            .map_err(|_| anyhow!("工具参数 {key} 类型或值无效"))
    }

    fn required<T: DeserializeOwned>(&mut self, key: &str) -> Result<T> {
        self.optional(key)?
            .with_context(|| format!("缺少工具参数 {key}"))
    }

    fn text(&mut self, key: &str) -> Result<String> {
        let value: String = self.required(key)?;
        ensure!(!value.trim().is_empty(), "工具参数 {key} 不能为空");
        Ok(value)
    }

    fn agent_id(&mut self) -> Result<u64> {
        Ok(self.required::<NonZeroU64>("agent_id")?.get())
    }

    fn identity(&mut self) -> Result<AgentIdentity> {
        let name = self.optional("name")?;
        let role = self.optional("role")?;
        ensure!(name.is_none() || role.is_none(), "子代理名称不能重复指定");
        let identity = AgentIdentity {
            name: name.or(role),
            instructions: self.optional("instructions")?,
            template: self.optional("template")?,
        };
        validate_identity(&identity)?;
        Ok(identity)
    }

    fn file_path(&mut self) -> Result<String> {
        let path = self.text("path")?;
        ensure!(
            !path.contains(['<', '>'])
                && !path.chars().any(char::is_control)
                && Path::new(&path).file_name().is_some(),
            "文件路径无效"
        );
        Ok(path)
    }

    fn search_path(&mut self) -> Result<String> {
        let path = self
            .optional::<String>("path")?
            .unwrap_or_else(|| ".".into());
        ensure!(
            !path.trim().is_empty() && !path.chars().any(char::is_control),
            "搜索路径无效"
        );
        Ok(path)
    }

    fn question(&mut self) -> Result<LlmAction> {
        let text = self.text("text")?;
        let options: Vec<String> = self.required("options")?;
        ensure!(
            !options.is_empty() && options.iter().all(|s| Question::valid_answer(s)),
            "问题选项无效"
        );
        let allow_custom = self.optional("allow_custom")?.unwrap_or(false);
        let recommended = self.optional("recommended")?.unwrap_or(false);
        if allow_custom {
            ensure!(
                !SECRET_REQUEST.is_match(&text)
                    && !options.iter().any(|s| SECRET_REQUEST.is_match(s)),
                "请勿通过问答收集凭据或支付信息"
            );
        }
        Ok(LlmAction::Question(Question {
            text,
            options,
            allow_custom,
            recommended,
        }))
    }

    fn create_mcp(&mut self) -> Result<LlmAction> {
        let name = self.text("name")?;
        let command: Vec<String> = self.required("command")?;
        ensure!(
            command.first().is_some_and(|s| !s.trim().is_empty()),
            "缺少 MCP 启动命令"
        );
        let mut config = json!({"name":name,"command":command});
        if let Some(env) = self.optional::<BTreeMap<String, String>>("env")? {
            config["env"] = json!(env);
        }
        if let Some(cwd) = self.optional::<String>("cwd")? {
            ensure!(!cwd.trim().is_empty(), "MCP 工作目录不能为空");
            config["cwd"] = cwd.into();
        }
        Ok(LlmAction::CreateMcp { config })
    }
}

fn unique_ids(ids: &[String]) -> bool {
    ids.iter().collect::<HashSet<_>>().len() == ids.len()
}

fn validate_identity(identity: &AgentIdentity) -> Result<()> {
    if let Some(name) = &identity.name {
        ensure!(!name.trim().is_empty(), "子代理名称不能为空");
    }
    if let Some(instructions) = &identity.instructions {
        ensure!(!instructions.trim().is_empty(), "子代理指引不能为空");
    }
    if let Some(template) = &identity.template {
        ensure!(
            AgentIdentity::valid_template_name(template),
            "子代理模板名仅支持字母、数字、下划线和短横线，不含路径或 .md 后缀，不能使用设备名"
        );
    }
    Ok(())
}

fn parse_graph(arguments: Value) -> Result<TaskGraph> {
    // serde 也能从数组读取结构体、从对象读取枚举。此处只接受声明中的 JSON 形状。
    let nodes = arguments["nodes"].as_array().context("子任务列表无效")?;
    ensure!(
        !nodes.is_empty() && arguments.get("output_merge").is_none_or(Value::is_string),
        "子任务列表为空或输出合并策略无效"
    );
    for node in nodes {
        let fields = node.as_object().context("子任务节点应为对象")?;
        ensure!(
            fields.values().all(|v| !v.is_null())
                && fields.get("input_merge").is_none_or(Value::is_string),
            "子任务字段无效"
        );
    }
    let graph: TaskGraph =
        serde_json::from_value(arguments).map_err(|_| anyhow!("子任务图参数无效"))?;
    let mut ids = HashSet::new();
    for node in &graph.nodes {
        ensure!(
            !node.id.trim().is_empty() && ids.insert(&node.id) && !node.task.trim().is_empty(),
            "子任务缺少内容或节点标识重复"
        );
        validate_identity(&node.identity())?;
        ensure!(
            node.model
                .as_ref()
                .is_none_or(|model| !model.trim().is_empty()),
            "子任务模型无效"
        );
        ensure!(unique_ids(&node.depends_on), "子任务依赖重复");
    }
    ensure!(
        unique_ids(&graph.output_nodes) && graph.output_nodes.iter().all(|id| ids.contains(id)),
        "子任务输出节点无效"
    );
    validate_graph(&graph).map_err(|_| anyhow!("子任务依赖不存在或有循环"))?;
    Ok(graph)
}

/// 输入来自模型，不将原始参数或可能含有机密的反序列化错误带入日志。
pub(super) fn parse_call(call: usize, name: &str, arguments: &str) -> Result<LlmAction> {
    let mut decoder = serde_json::Deserializer::from_str(arguments);
    let mut duplicate = None;
    let value = JsonVisitor {
        top_level: true,
        duplicate: &mut duplicate,
    }
    .deserialize(&mut decoder)
    .and_then(|value| decoder.end().map(|()| value))
    .map_err(|_| {
        let kind = if duplicate.is_some() {
            ArgumentIssue::DuplicateField
        } else {
            ArgumentIssue::InvalidJson
        };
        ArgumentError::new(call, name, arguments, kind, duplicate.as_deref())
    })?;
    let Value::Object(fields) = value else {
        return Err(
            ArgumentError::new(call, name, arguments, ArgumentIssue::NotObject, None).into(),
        );
    };
    parse_fields(name, Arguments(fields)).map_err(|error| {
        let issue = ArgumentError::new(
            call,
            name,
            arguments,
            ArgumentIssue::InvalidParameters,
            None,
        );
        anyhow!(issue).context(format!("第 {call} 个调用校验失败，{error}"))
    })
}

fn parse_unique_json(raw: &str) -> Result<Value> {
    let mut decoder = serde_json::Deserializer::from_str(raw);
    let mut duplicate = None;
    JsonVisitor {
        top_level: false,
        duplicate: &mut duplicate,
    }
    .deserialize(&mut decoder)
    .and_then(|value| decoder.end().map(|()| value))
    .map_err(|_| {
        if duplicate.is_some() {
            anyhow!("工具参数 edits 存在重复字段")
        } else {
            anyhow!("工具参数 edits JSON 无效")
        }
    })
}

fn parse_single_edit(value: Value) -> Result<TextEdit> {
    let Value::Object(mut fields) = value else {
        bail!("工具参数 edits 的每一项必须是对象");
    };
    let old_text = match fields.remove("oldText") {
        Some(Value::String(s)) => s,
        Some(_) => bail!("工具参数 oldText 必须是字符串"),
        None => bail!("缺少工具参数 oldText"),
    };
    let new_text = match fields.remove("newText") {
        Some(Value::String(s)) => s,
        Some(_) => bail!("工具参数 newText 必须是字符串"),
        None => bail!("缺少工具参数 newText"),
    };
    ensure!(fields.is_empty(), "工具参数 edits 项存在未声明的字段");
    Ok(TextEdit { old_text, new_text })
}

fn parse_update_edits(args: &mut Arguments) -> Result<Vec<TextEdit>> {
    let mut edits = Vec::new();
    // 兼容部分模型（如 GLM / Opus）把 edits 序列化为 JSON 字符串或直接传入单个对象的情况（对齐 Pi）。
    if let Some(raw_edits) = args.0.remove("edits") {
        let normalized = match raw_edits {
            Value::String(text) => parse_unique_json(&text)?,
            other => other,
        };
        match normalized {
            Value::Array(items) => {
                for item in items {
                    edits.push(parse_single_edit(item)?);
                }
            }
            obj @ Value::Object(_) => {
                edits.push(parse_single_edit(obj)?);
            }
            _ => bail!("工具参数 edits 类型或值无效"),
        }
    }
    // 兼容单处替换的旧式顶层参数：{ path, oldText, newText }（对齐 Pi legacy shim）。
    if matches!(args.0.get("oldText"), Some(Value::String(_)))
        && matches!(args.0.get("newText"), Some(Value::String(_)))
    {
        let Some(Value::String(old_text)) = args.0.remove("oldText") else {
            unreachable!()
        };
        let Some(Value::String(new_text)) = args.0.remove("newText") else {
            unreachable!()
        };
        edits.push(TextEdit { old_text, new_text });
    }
    ensure!(!edits.is_empty(), "工具参数 edits 至少需要包含一项替换");
    Ok(edits)
}

fn parse_fields(name: &str, mut args: Arguments) -> Result<LlmAction> {
    let action = match name {
        ToolName::READ => {
            let path = args.file_path()?;
            let offset = args.optional("offset")?;
            let limit = args.optional("limit")?;
            ensure!(
                offset != Some(0) && limit != Some(0),
                "读取行号和行数必须为正整数"
            );
            LlmAction::ReadFile {
                path,
                offset,
                limit,
            }
        }
        ToolName::WRITE => LlmAction::WriteFile {
            path: args.file_path()?,
            content: args.required("content")?,
        },
        ToolName::UPDATE => {
            let path = args.file_path()?;
            let edits = parse_update_edits(&mut args)?;
            LlmAction::UpdateFile { path, edits }
        }
        ToolName::SEARCH => LlmAction::SearchFiles {
            pattern: args.text("pattern")?,
            path: args.search_path()?,
        },
        ToolName::GLOB => LlmAction::GlobFiles {
            pattern: args.text("pattern")?,
            path: args.search_path()?,
        },
        ToolName::SHELL => LlmAction::Shell {
            command: args.text("command")?,
        },
        ToolName::WEB_SEARCH => LlmAction::WebSearch {
            query: args.text("query")?,
        },
        ToolName::SKILL => LlmAction::Skill {
            name: args.text("name")?,
        },
        name if ToolName::is_memory(name) => {
            use crate::types::MemoryAction;
            let operation = match name {
                ToolName::MEMORY_SEARCH => MemoryAction::Search {
                    query: args.text("query")?,
                },
                ToolName::MEMORY_ADD => MemoryAction::Add {
                    note: args.text("note")?,
                },
                ToolName::MEMORY_UPDATE => MemoryAction::Update {
                    id: args.text("id")?,
                    note: args.text("note")?,
                },
                ToolName::MEMORY_INVALIDATE => MemoryAction::Invalidate {
                    id: args.text("id")?,
                },
                _ => anyhow::bail!("未提供该工具"),
            };
            LlmAction::Memory {
                operation,
                epoch: None,
            }
        }
        ToolName::PLAN => LlmAction::Plan {
            content: args.text("content")?,
        },
        ToolName::QUESTION => args.question()?,
        ToolName::TODO => {
            ensure!(
                args.0
                    .get("items")
                    .and_then(Value::as_array)
                    .is_some_and(|items| items.iter().all(|item| item["status"].is_string())),
                "待办事项应为对象数组"
            );
            let items: Vec<TodoItem> = args.required("items")?;
            ensure!(
                items.iter().all(|item| !item.label.trim().is_empty()),
                "待办事项不能为空"
            );
            LlmAction::Todo { items }
        }
        ToolName::SET_MODE => {
            let name = args.text("mode")?;
            ensure!(MODES.contains(&name.as_str()), "模式无效");
            let mode = AssistMode::parse_llm_name(&name).context("模式无效")?;
            LlmAction::SetMode { mode }
        }
        ToolName::SUB_AGENT => {
            return Ok(LlmAction::SubAgent {
                graph: parse_graph(Value::Object(args.0))?,
            });
        }
        ToolName::SPAWN_AGENT => LlmAction::Agent(AgentAction::Spawn {
            description: args.text("description")?,
            prompt: args.text("prompt")?,
            identity: args.identity()?,
        }),
        ToolName::SEND_MESSAGE => LlmAction::Agent(AgentAction::Send {
            agent_id: args.agent_id()?,
            message: args.text("message")?,
        }),
        ToolName::RESUME_AGENT => LlmAction::Agent(AgentAction::Resume {
            agent_id: args.agent_id()?,
            description: args
                .0
                .contains_key("description")
                .then(|| args.text("description"))
                .transpose()?,
            message: args.text("message")?,
        }),
        ToolName::LIST_AGENTS => LlmAction::Agent(AgentAction::List),
        ToolName::WAIT_AGENT => {
            let agent_id = args
                .optional::<NonZeroU64>("agent_id")?
                .map(NonZeroU64::get);
            let timeout_ms = args.optional("timeout_ms")?;
            ensure!(
                timeout_ms.is_none_or(|ms| (1..=MAX_WAIT_MS).contains(&ms)),
                "工具参数 timeout_ms 应为 1 至 {MAX_WAIT_MS} 的整数"
            );
            LlmAction::Agent(AgentAction::Wait {
                agent_id,
                timeout_ms,
            })
        }
        ToolName::CANCEL_AGENT => LlmAction::Agent(AgentAction::Cancel {
            agent_id: args.agent_id()?,
        }),
        ToolName::CREATE_MCP => args.create_mcp()?,
        name if name.starts_with("mcp_") && name.len() > 4 => {
            return Ok(LlmAction::Mcp {
                tool: name.to_owned(),
                arguments: Value::Object(args.0),
            });
        }
        _ => bail!("工具名称无效"),
    };
    ensure!(args.0.is_empty(), "工具参数存在未声明的字段");
    Ok(action)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::dag::{InputMerge, OutputMerge};
    use crate::types::TodoStatus;

    fn parse_call(name: &str, arguments: &str) -> Result<LlmAction> {
        super::parse_call(1, name, arguments)
    }

    fn call(name: &str, args: Value) -> Result<LlmAction> {
        parse_call(name, &args.to_string())
    }

    #[test]
    fn declarations_match_required_arguments_for_every_builtin() {
        let samples = json!({
            "read":{"path":"file"},
            "search":{"pattern":"abc"},
            "glob":{"pattern":"*.rs"},
            "skill":{"name":"review"},
            "write":{"path":"file","content":""},
            "update":{"path":"file","edits":[{"oldText":"a","newText":"b"}]},
            "shell":{"command":"pwd"},
            "web_search":{"query":"abc"},
            "memory_search":{"query":"记录"},
            "memory_add":{"note":"记录"},
            "memory_update":{"id":"item","note":"记录"},
            "memory_invalidate":{"id":"item"},
            "plan":{"content":"第一步"},
            "question":{"text":"要执行吗？","options":["是","否"]},
            "todo":{"items":[{"label":"测试","status":"done"}]},
            "sub_agent":{"nodes":[{"id":"a","task":"查找"}]},
            "spawn_agent":{"description":"查找","prompt":"查找用例"},
            "send_message":{"agent_id":1,"message":"检查相关测试"},
            "resume_agent":{"agent_id":1,"message":"复核结果"},
            "list_agents":{},
            "wait_agent":{},
            "cancel_agent":{"agent_id":1},
            "set_mode":{"mode":"agent"},
            "create_mcp":{"name":"fixture","command":["server"]}
        });
        let mut declarations = tools(ExecutionPolicy::LOCAL, false);
        add_memory_tools(&mut declarations, false);
        let mut names = HashSet::new();
        for schema in &declarations {
            assert_eq!(schema["type"], "function");
            let function = &schema["function"];
            let name = function["name"].as_str().unwrap();
            assert!(names.insert(name));
            let params = &function["parameters"];
            assert_eq!(params["type"], "object");
            assert_eq!(params["additionalProperties"], false);
            let sample = &samples[name];
            call(name, sample.clone()).unwrap();
            let required = params["required"].as_array().unwrap();
            assert_eq!(required.len(), sample.as_object().unwrap().len(), "{name}");
            for field in required {
                let key = field.as_str().unwrap();
                assert!(params["properties"].get(key).is_some(), "{name}.{key}");
                let mut missing = sample.clone();
                missing.as_object_mut().unwrap().remove(key).unwrap();
                assert!(call(name, missing).is_err(), "{name}.{key}");
            }
            let mut unexpected = sample.clone();
            unexpected["extra"] = json!(true);
            assert!(call(name, unexpected).is_err(), "{name}");
        }
        assert_eq!(names.len(), samples.as_object().unwrap().len());
    }

    #[test]
    fn declarations_follow_executor_capabilities() {
        use crate::agent::profile::{HostProfile, McpSource};

        let local = HostProfile::local("", "").policy();
        let hosted = HostProfile::hosted("", "").policy();
        assert_eq!(HostProfile::headless("").policy(), local);
        assert_eq!(local, ExecutionPolicy::LOCAL);
        assert_eq!(hosted, ExecutionPolicy::HOSTED);
        // 模型选择与 MCP 配置权限各自独立。
        let mixed = ExecutionPolicy {
            mcp_source: McpSource::Local { allow_setup: false },
            ..local
        };
        assert!(mixed.uses_local_mcp() && !mixed.allows_mcp_setup());
        for policy in [hosted, local, mixed] {
            let main = tools(policy, false);
            let names = main
                .iter()
                .map(|t| t["function"]["name"].as_str().unwrap())
                .collect::<Vec<_>>();
            assert_eq!(names.contains(&"set_mode"), policy.allow_model_mode_change);
            assert_eq!(names.contains(&"create_mcp"), policy.allows_mcp_setup());
            assert!(!names.contains(&"task"));
            for name in [
                "spawn_agent",
                "send_message",
                "resume_agent",
                "list_agents",
                "wait_agent",
                "cancel_agent",
            ] {
                assert!(names.contains(&name));
            }
            let dag = main
                .iter()
                .find(|t| t["function"]["name"] == "sub_agent")
                .unwrap();
            let node = &dag["function"]["parameters"]["properties"]["nodes"]["items"];
            assert_eq!(
                node["properties"].get("model").is_some(),
                policy.allow_worker_model_override
            );
            for name in ["spawn_agent", "sub_agent"] {
                let tool = main.iter().find(|t| t["function"]["name"] == name).unwrap();
                let fields = if name == "sub_agent" {
                    &node["properties"]
                } else {
                    &tool["function"]["parameters"]["properties"]
                };
                for field in ["name", "instructions", "template", "role"] {
                    assert_eq!(fields[field]["type"], "string");
                    assert!(fields[field].get("enum").is_none());
                }
                assert_eq!(fields.get("system_prompt").is_some(), name == "sub_agent");
                assert!(fields.get("subagent_type").is_none());
                assert!(fields.get("permissions").is_none() && fields.get("tools").is_none());
            }
        }
        for read_only in [true, false] {
            let mut expected = vec!["read", "search", "glob", "skill"];
            if !read_only {
                expected.extend(["write", "update", "shell", "web_search"]);
            }
            let worker = worker_tools(read_only);
            let names = worker
                .iter()
                .map(|t| t["function"]["name"].as_str().unwrap())
                .collect::<Vec<_>>();
            assert_eq!(names, expected);
        }
    }

    #[test]
    fn glob_defaults_to_workspace_and_read_requires_positive_numbers() {
        let glob = call("glob", json!({"pattern":"**/*.rs"})).unwrap();
        assert!(
            matches!(glob, LlmAction::GlobFiles { pattern, path } if pattern == "**/*.rs" && path == ".")
        );
        let read = call("read", json!({"path":"README.md","offset":2,"limit":4})).unwrap();
        assert!(matches!(
            read,
            LlmAction::ReadFile {
                offset: Some(2),
                limit: Some(4),
                ..
            }
        ));
        for bad in [json!("1"), json!(null), json!(-1), json!(2.5), json!(0)] {
            assert!(call("read", json!({"path":"README.md","offset":bad})).is_err());
        }
    }

    #[test]
    fn file_bodies_are_preserved_verbatim_and_never_become_calls() {
        for body in [
            "",
            "\r\n  \t中文\n</content><tool>shell</tool>\n{\"x\":\"\\\\\"}\r\n",
        ] {
            let write = call("write", json!({"path":"a","content":body})).unwrap();
            assert!(matches!(write, LlmAction::WriteFile { content,.. } if content == body));
            let update = call(
                "update",
                json!({"path":"a","edits":[{"oldText":body,"newText":body}]}),
            )
            .unwrap();
            assert!(matches!(update, LlmAction::UpdateFile { edits, .. }
                    if edits.len() == 1 && edits[0].old_text == body && edits[0].new_text == body));
        }
    }

    #[test]
    fn duplicate_diagnostics_only_name_declared_top_level_fields() {
        for (tool, raw, expected) in [
            (
                "read",
                r#"{"path":"private","\u0070ath":"private"}"#,
                "read 参数 path 重复",
            ),
            (
                "write",
                r#"{"private":1,"private":2}"#,
                "write 参数字段重复",
            ),
            (
                "create_mcp",
                r#"{"env":{"command":"private","command":"x"}}"#,
                "create_mcp 参数字段重复",
            ),
            (
                "mcp_private",
                r#"{"a":[{"private":1,"private":2}]}"#,
                "工具参数字段重复",
            ),
            (
                "private",
                r#"{"path":"private","path":"b"}"#,
                "工具参数字段重复",
            ),
        ] {
            let error = parse_call(tool, raw).unwrap_err();
            let diagnostic = &error.downcast_ref::<ArgumentError>().unwrap().diagnostic;
            assert_eq!(diagnostic.kind, ArgumentIssue::DuplicateField);
            assert_eq!(
                format!("{error:#}"),
                format!("第 1 个调用校验失败，{expected}")
            );
            assert!(
                !serde_json::to_string(diagnostic)
                    .unwrap()
                    .contains("private")
            );
        }
        for raw in [r#"{"path":"private"#, r#"{"path":"private"}{}"#] {
            let error = parse_call("read", raw).unwrap_err();
            assert_eq!(
                error
                    .downcast_ref::<ArgumentError>()
                    .unwrap()
                    .diagnostic
                    .kind,
                ArgumentIssue::InvalidJson
            );
            assert_eq!(
                format!("{error:#}"),
                "第 1 个调用校验失败，read 参数 JSON 无效"
            );
        }
    }

    #[test]
    fn malformed_edits_and_ambiguous_calls_fail_without_echoing_inputs() {
        for path in ["", "  ", ".", "a\0b", "a\nb", "a<path>b", "a</path><path>b"] {
            assert!(call("write", json!({"path":path,"content":"x"})).is_err());
        }
        for raw in [
            r#"{"path":"secret","content":"first","content":"second"}"#,
            r#"{"path":"secret","\u0070ath":"second","content":""}"#,
            r#"{"path":"secret","content":null}"#,
            r#"{"path":"secret","content":"unfinished"#,
            r#"{"path":"secret","content":1}"#,
            r#"{"path":"secret","content":"ok"}{}"#,
            r#"["secret","text"]"#,
        ] {
            let error = parse_call("write", raw).unwrap_err();
            assert!(!format!("{error:#}").contains("secret"));
        }
        for bad in [
            json!({"path":"a","edits":[]}),
            json!({"path":"a","edits":"not-json-secret"}),
            json!({"path":"a","edits":[{"oldText":"x"}]}),
            json!({"path":"a","edits":[{"oldText":"x","newText":"y","extra":true}]}),
            json!({"path":"a","edits":[{"oldText":1,"newText":"y"}]}),
            json!({"path":"a","oldText":"only-old"}),
            json!({"path":"a","line_start":1,"line_end":1,"new_string":"x"}),
        ] {
            let error = call("update", bad).unwrap_err();
            assert!(!format!("{error:#}").contains("secret"));
        }
        assert!(
            parse_call(
                "update",
                r#"{"path":"a","edits":"[{\"oldText\":\"secret\",\"oldText\":\"dup\",\"newText\":\"y\"}]"}"#
            )
            .is_err()
        );
        assert!(parse_call("final", r#"{"summary":"done"}"#).is_err());
        assert!(parse_call("unknown", "{}").is_err());
    }

    #[test]
    fn update_supports_pi_argument_shims_for_stringified_single_and_legacy_inputs() {
        let expected = vec![TextEdit {
            old_text: "foo".into(),
            new_text: "bar".into(),
        }];
        for args in [
            json!({"path":"a.rs","edits":[{"oldText":"foo","newText":"bar"}]}),
            json!({"path":"a.rs","edits":r#"[{"oldText":"foo","newText":"bar"}]"#}),
            json!({"path":"a.rs","edits":r#"{"oldText":"foo","newText":"bar"}"#}),
            json!({"path":"a.rs","edits":{"oldText":"foo","newText":"bar"}}),
            json!({"path":"a.rs","oldText":"foo","newText":"bar"}),
        ] {
            let parsed = call("update", args).unwrap();
            assert!(
                matches!(parsed, LlmAction::UpdateFile { path, edits } if path == "a.rs" && edits == expected)
            );
        }
        let combined = call(
            "update",
            json!({
                "path":"a.rs",
                "edits":[{"oldText":"one","newText":"ONE"}],
                "oldText":"two",
                "newText":"TWO"
            }),
        )
        .unwrap();
        assert!(matches!(combined, LlmAction::UpdateFile { edits, .. } if edits.len() == 2));
    }

    #[test]
    fn free_text_questions_cannot_directly_solicit_credentials() {
        for prompt in [
            "请提供你的密码",
            "请粘贴 API_KEY",
            "Enter your access token",
            "Paste the private key",
        ] {
            let result = call(
                "question",
                json!({"text":prompt,"options":["跳过"],"allow_custom":true}),
            );
            assert!(result.is_err());
        }
        assert!(call("question",json!({"text":"使用哪种身份验证？","options":["API key","OAuth"],"allow_custom":true})).is_ok());
    }

    #[test]
    fn questions_and_progress_use_typed_arguments() {
        let question = call(
            "question",
            json!({"text":"a < b?","options":["yes"],"allow_custom":true}),
        )
        .unwrap();
        assert!(
            matches!(question, LlmAction::Question(Question {text,options,allow_custom:true,recommended:false}) if text == "a < b?" && options == ["yes"])
        );
        let recommended = call(
            "question",
            json!({"text":"用哪个？","options":["方案 A","方案 B"],"recommended":true}),
        )
        .unwrap();
        match recommended {
            LlmAction::Question(q) => {
                assert!(q.recommended && q.is_recommended(0) && !q.is_recommended(1));
                assert_eq!(q.recommended_option(), Some("方案 A"));
            }
            _ => panic!("未得到提问动作"),
        }
        assert!(
            call(
                "question",
                json!({"text":"Q","options":["a"],"recommended":"yes"})
            )
            .is_err()
        );
        assert!(call("question", json!({"text":"Q","options":[]})).is_err());
        for invalid in ["", "   ", "bad\x1b", &"x".repeat(8193)] {
            assert!(call("question", json!({"text":"Q","options":[invalid]})).is_err());
        }
        let todo = call(
            "todo",
            json!({"items":[{"label":"读文件","status":"running"}]}),
        )
        .unwrap();
        assert!(matches!(todo, LlmAction::Todo {items} if items[0].status == TodoStatus::Running));
        for item in [
            json!(["a", "pending"]),
            json!({"label":"a","status":"invalid"}),
            json!({"label":"a","status":{"done":null}}),
            json!({"label":"a"}),
        ] {
            assert!(call("todo", json!({"items":[item]})).is_err());
        }
        assert!(call("set_mode", json!({"mode":"unknown"})).is_err());
    }

    fn delegated_identity(tool: &str, mut fields: Value) -> Result<AgentIdentity> {
        if tool == "sub_agent" {
            fields["id"] = json!("a");
            fields["task"] = json!("检查");
            fields = json!({"nodes":[fields]});
        } else {
            fields["description"] = json!("查找");
            fields["prompt"] = json!("检查");
        }
        match call(tool, fields)? {
            LlmAction::SubAgent { graph } => Ok(graph.nodes[0].identity()),
            LlmAction::Agent(AgentAction::Spawn { identity, .. }) => Ok(identity),
            _ => panic!("未得到子代理操作"),
        }
    }

    #[test]
    fn delegation_accepts_custom_identities_and_maps_legacy_fields() {
        let expected = AgentIdentity {
            name: Some("兼容性评审员".into()),
            instructions: Some("检查兼容性\n标出差异".into()),
            template: Some("跨平台_v2-beta".into()),
        };
        for tool in ["spawn_agent", "sub_agent"] {
            assert_eq!(
                delegated_identity(tool, json!({})).unwrap(),
                AgentIdentity::default()
            );
            let fields = json!({
                "name":expected.name, "instructions":expected.instructions, "template":expected.template
            });
            assert_eq!(delegated_identity(tool, fields).unwrap(), expected);
            let old = delegated_identity(tool, json!({"role":"任意名称"})).unwrap();
            assert_eq!(old.name.as_deref(), Some("任意名称"));
        }
        let legacy = json!({
            "role":expected.name, "system_prompt":expected.instructions, "template":expected.template
        });
        assert_eq!(delegated_identity("sub_agent", legacy).unwrap(), expected);
    }

    #[test]
    fn delegation_rejects_ambiguous_identity_paths_and_access_overrides() {
        for tool in ["spawn_agent", "sub_agent"] {
            for bad in [
                json!({"subagent_type":"explore"}),
                json!({"name":"n","role":"r"}),
                json!({"name":"  "}),
                json!({"role":null}),
                json!({"instructions":"\n"}),
                json!({"template":null}),
                json!({"permissions":"all"}),
                json!({"tools":["shell"]}),
            ] {
                assert!(delegated_identity(tool, bad).is_err(), "{tool}");
            }
            for template in [
                "", " ", ".", "..", "../a", r"a\b", "c:a", "a.md", "a\0b", "NUL", "com1",
            ] {
                assert!(
                    delegated_identity(tool, json!({"template":template})).is_err(),
                    "{tool}"
                );
            }
        }
        assert!(delegated_identity("spawn_agent", json!({"system_prompt":"test"})).is_err());
        let conflict = json!({"instructions":"a","system_prompt":"b"});
        assert!(delegated_identity("sub_agent", conflict).is_err());
    }

    #[test]
    fn background_agents_support_typed_messages_and_wait_targets() {
        let spawn = call(
            "spawn_agent",
            json!({"description":"查找","prompt":"查找用例","role":"search"}),
        )
        .unwrap();
        assert!(matches!(
            spawn,
            LlmAction::Agent(AgentAction::Spawn { description, prompt, identity })
                if description == "查找" && prompt == "查找用例" && identity.name.as_deref() == Some("search")
        ));
        let args = json!({"agent_id":7,"message":"检查测试"});
        assert!(matches!(
            call("send_message", args.clone()).unwrap(),
            LlmAction::Agent(AgentAction::Send { agent_id: 7, message }) if message == "检查测试"
        ));
        assert!(matches!(
            call("resume_agent", args).unwrap(),
            LlmAction::Agent(AgentAction::Resume { agent_id: 7, message, description:None }) if message == "检查测试"
        ));
        for (name, args, expected) in [
            ("list_agents", json!({}), AgentAction::List),
            (
                "wait_agent",
                json!({}),
                AgentAction::Wait {
                    agent_id: None,
                    timeout_ms: None,
                },
            ),
            (
                "wait_agent",
                json!({"agent_id":7}),
                AgentAction::Wait {
                    agent_id: Some(7),
                    timeout_ms: None,
                },
            ),
            (
                "cancel_agent",
                json!({"agent_id":7}),
                AgentAction::Cancel { agent_id: 7 },
            ),
        ] {
            assert!(
                matches!(call(name, args).unwrap(), LlmAction::Agent(action) if action == expected)
            );
        }
    }

    #[test]
    fn wait_timeout_schema_and_parser_agree_on_millisecond_limits() {
        let tools = tools(ExecutionPolicy::LOCAL, false);
        let wait = tools
            .iter()
            .find(|t| t["function"]["name"] == "wait_agent")
            .unwrap();
        let timeout = &wait["function"]["parameters"]["properties"]["timeout_ms"];
        assert_eq!(timeout["minimum"], 1);
        assert_eq!(timeout["maximum"], MAX_WAIT_MS);
        assert_eq!(timeout["default"], MAX_WAIT_MS);
        for ms in [1, MAX_WAIT_MS] {
            let wait = call("wait_agent", json!({"timeout_ms":ms})).unwrap();
            assert!(matches!(
                wait,
                LlmAction::Agent(AgentAction::Wait { agent_id: None, timeout_ms: Some(n) }) if n == ms
            ));
        }
        for bad in [
            json!(0),
            json!(-1),
            json!(MAX_WAIT_MS + 1),
            json!(1.5),
            json!("1"),
            json!(null),
        ] {
            assert!(call("wait_agent", json!({"agent_id":1,"timeout_ms":bad})).is_err());
        }
    }

    #[test]
    fn background_agents_reject_invalid_fields_ids_and_blank_messages() {
        for bad in [
            json!({"description":"查找","prompt":"测试","role":" "}),
            json!({"description":"查找","prompt":"测试","role":null}),
            json!({"description":"查找","prompt":"测试","model":"other"}),
            json!({"description":"查找","prompt":"测试","system_prompt":"override"}),
            json!({"description":"查找","prompt":"  "}),
            json!({"description":"","prompt":"测试"}),
        ] {
            assert!(call("spawn_agent", bad).is_err());
        }
        for bad in [json!(null), json!(0), json!(-1), json!(1.5), json!("1")] {
            for name in ["wait_agent", "cancel_agent"] {
                assert!(call(name, json!({"agent_id":bad})).is_err());
            }
            for name in ["send_message", "resume_agent"] {
                assert!(call(name, json!({"agent_id":bad,"message":"检查"})).is_err());
            }
        }
        for name in ["send_message", "resume_agent"] {
            assert!(call(name, json!({"agent_id":1,"message":"  "})).is_err());
        }
    }

    #[test]
    fn removed_task_tool_is_rejected_but_dag_nodes_still_require_task() {
        let mut args = json!({"description":"查找","prompt":"查找用例"});
        assert!(call("task", args.clone()).is_err());
        args["subagent_type"] = json!("explore");
        assert!(call("task", args).is_err());
        assert!(call("sub_agent", json!({"nodes":[{"id":"a"}]})).is_err());
        let nodes = json!([{"id":"a","task":"查找用例"}]);
        let LlmAction::SubAgent { graph } = call("sub_agent", json!({"nodes":nodes})).unwrap()
        else {
            panic!("应当解析为任务图");
        };
        assert_eq!(graph.nodes[0].task, "查找用例");
    }

    #[test]
    fn dag_uses_typed_nodes_and_validates_references() {
        let args = json!({"nodes":[
            {"id":"a","task":"read"},
            {"id":"b","task":"write","role":"docs","depends_on":["a"],"input_merge":"structured"}
        ]});
        let LlmAction::SubAgent { graph } = call("sub_agent", args).unwrap() else {
            panic!()
        };
        assert_eq!(graph.nodes[0].input_merge, InputMerge::Concat);
        assert_eq!(graph.nodes[1].input_merge, InputMerge::Structured);
        assert_eq!(graph.output_merge, OutputMerge::All);
        for bad in [
            json!({"nodes":[]}),
            json!({"nodes":[{"id":"a","task":"read"},{"id":"a","task":"write"}]}),
            json!({"nodes":[{"id":"a","task":"read","depends_on":["a"]}]}),
            json!({"nodes":[{"id":"a","task":"read","depends_on":["b"]}]}),
            json!({"nodes":[{"id":"a","task":"read"}],"output_nodes":["b"]}),
            json!({"nodes":[{"id":"a","task":"read","role":""}]}),
            json!({"nodes":[{"id":"a","task":"read","input_merge":"invalid"}]}),
        ] {
            assert!(call("sub_agent", bad).is_err());
        }
    }

    #[test]
    fn mcp_arguments_are_objects_with_unique_fields_at_every_depth() {
        // 不同对象可以有相同字段，字符串里的 JSON 片段也不参与查重。
        let params = json!({"query":{"items":[1,-2,0.5,null,false,"文本",
            {"key":"a"},{"key":r#"{"x":1,"x":2}"#}
        ]}});
        let action = call("mcp_example", params.clone()).unwrap();
        assert!(
            matches!(action,LlmAction::Mcp {tool,arguments} if tool == "mcp_example" && arguments == params)
        );
        for bad in [
            r#"[1,2]"#,
            r#"{"a":{"k":1,"k":2}}"#,
            r#"{"a":[{"q":null,"q":0}]}"#,
        ] {
            assert!(parse_call("mcp_example", bad).is_err());
        }
        assert!(call("create_mcp", json!({"name":"s","command":[]})).is_err());
    }
}
