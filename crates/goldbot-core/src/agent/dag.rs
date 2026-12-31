//! 可选的 DAG 编排。只处理依赖和数据传递，子代理的执行、并发与取消由管理器负责。

use std::collections::{HashMap, VecDeque};

use anyhow::{Context, Result, ensure};
use serde::Deserialize;

use super::sub_agent::{Job, Manager, SubAgentResult, SubAgentStatus};
use crate::session::{WorkerPhase, WorkerReport};
use crate::types::AgentIdentity;

/// DAG 节点 ID，由模型在 sub_agent 的 nodes 中指定，便于引用依赖。
type NodeId = String;

// ── DAG 节点 ─────────────────────────────────────────────────
/// DAG 中的一个任务节点
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TaskNode {
    /// 节点唯一标识，在同一 TaskGraph 中不可重复
    pub id: NodeId,
    /// 子任务描述，直接传给 Sub-Agent 作为其任务（应包含所有必要上下文）
    pub task: String,
    /// 可选指定后端模型；None = 继承主 Agent 当前模型
    pub model: Option<String>,
    /// 兼容旧名称，反序列化时拒绝新旧字段同时出现。
    #[serde(alias = "role")]
    pub name: Option<String>,
    #[serde(alias = "system_prompt")]
    pub instructions: Option<String>,
    pub template: Option<String>,
    /// 上游依赖节点 ID 列表；空 = 无依赖，可立即启动
    #[serde(default)]
    pub depends_on: Vec<NodeId>,
    /// 当有多个上游依赖时，如何合并它们的输出作为本节点的输入
    #[serde(default)]
    pub input_merge: InputMerge,
}

impl TaskNode {
    pub(super) fn identity(&self) -> AgentIdentity {
        AgentIdentity {
            name: self.name.clone(),
            instructions: self.instructions.clone(),
            template: self.template.clone(),
        }
    }
}

/// 多上游输出的合并策略
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InputMerge {
    /// 按 depends_on 声明顺序拼接输出文本（默认）
    #[default]
    Concat,
    /// 以结构化 JSON 数组传入：`[{"from":"a","output":"..."},...]`
    /// 适合下游节点需要区分各路输入来源的场景
    Structured,
}

/// 由主代理一次性提交的任务图。
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TaskGraph {
    pub nodes: Vec<TaskNode>,
    /// 哪些节点的输出最终汇总返回给主 Agent；空 = 所有叶节点
    #[serde(default)]
    pub output_nodes: Vec<NodeId>,
    /// 最终多路输出的汇总策略
    #[serde(default)]
    pub output_merge: OutputMerge,
}

/// 最终输出汇总策略
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutputMerge {
    /// 收集所有 output_nodes 的完整结果（默认）
    #[default]
    All,
    /// 汇总时只取最先完成的输出节点
    First,
    /// 将所有输出文本顺序拼接后作为单一结果
    Concat,
}

struct Dependencies {
    indices: HashMap<NodeId, usize>,
    children: Vec<Vec<usize>>,
    remaining: Vec<usize>,
    ready: VecDeque<usize>,
}

impl Dependencies {
    fn new(graph: &TaskGraph) -> Result<Self> {
        let nodes = &graph.nodes;
        let indices: HashMap<_, _> = nodes
            .iter()
            .enumerate()
            .map(|(i, n)| (n.id.clone(), i))
            .collect();
        ensure!(
            !nodes.is_empty() && indices.len() == nodes.len(),
            "任务图为空或节点重复"
        );
        let mut children = vec![Vec::new(); nodes.len()];
        let mut remaining = Vec::with_capacity(nodes.len());
        let mut ready = VecDeque::new();
        for (i, node) in nodes.iter().enumerate() {
            remaining.push(node.depends_on.len());
            if node.depends_on.is_empty() {
                ready.push_back(i);
            }
            for dep in &node.depends_on {
                let parent = *indices.get(dep).context("子任务依赖不存在")?;
                children[parent].push(i);
            }
        }
        ensure!(
            graph.output_nodes.iter().all(|id| indices.contains_key(id)),
            "输出节点不存在"
        );
        let mut deps = Self {
            indices,
            children,
            remaining,
            ready,
        };
        // 复用同一套就绪队列算法验环，保留正式执行所需的入度和起始节点。
        let initial = (deps.remaining.clone(), deps.ready.clone());
        let mut visited = 0;
        while let Some(index) = deps.ready.pop_front() {
            visited += 1;
            deps.finish(index);
        }
        ensure!(visited == nodes.len(), "子任务依赖存在循环");
        (deps.remaining, deps.ready) = initial;
        Ok(deps)
    }

    fn finish(&mut self, index: usize) {
        for &child in &self.children[index] {
            self.remaining[child] -= 1;
            if self.remaining[child] == 0 {
                self.ready.push_back(child);
            }
        }
    }
}

pub(super) fn validate_graph(graph: &TaskGraph) -> Result<()> {
    Dependencies::new(graph).map(|_| ())
}

pub(super) struct DagRun {
    graph: TaskGraph,
    deps: Dependencies,
    ids: Vec<u64>,
    running: HashMap<u64, usize>,
    outputs: Vec<usize>,
    first: Option<usize>,
    failed: bool,
}

impl DagRun {
    pub(super) fn start(graph: TaskGraph, manager: &mut Manager) -> Result<Self> {
        let deps = Dependencies::new(&graph)?;
        let outputs = if graph.output_nodes.is_empty() {
            (0..graph.nodes.len())
                .filter(|&i| deps.children[i].is_empty())
                .collect()
        } else {
            graph
                .output_nodes
                .iter()
                .map(|id| deps.indices[id])
                .collect()
        };
        let group_id = uuid::Uuid::new_v4().to_string();
        let ids = graph
            .nodes
            .iter()
            .map(|node| {
                let identity = node.identity();
                let title = if node.depends_on.is_empty() {
                    format!("DAG · {}", node.id)
                } else {
                    format!("DAG · {} ← {}", node.id, node.depends_on.join(", "))
                };
                manager.register(
                    identity.title(&title),
                    WorkerReport {
                        group_id: group_id.clone(),
                        node: Some(node.id.clone()),
                        role: identity.display_role().map(str::to_owned),
                        dependencies: node.depends_on.clone(),
                        waiting_for: node.depends_on.clone(),
                        phase: if node.depends_on.is_empty() {
                            WorkerPhase::Queued
                        } else {
                            WorkerPhase::Waiting
                        },
                        ..Default::default()
                    },
                )
            })
            .collect();
        let mut run = Self {
            graph,
            deps,
            ids,
            running: HashMap::new(),
            outputs,
            first: None,
            failed: false,
        };
        run.dispatch(manager);
        Ok(run)
    }

    fn input(&self, node: &TaskNode, manager: &Manager) -> Result<String> {
        if node.depends_on.is_empty() {
            return Ok(node.task.clone());
        }
        let mut inputs = Vec::with_capacity(node.depends_on.len());
        for dep in &node.depends_on {
            let id = self.ids[self.deps.indices[dep]];
            let result = manager.result(id).context("缺少上游结果")?;
            ensure!(result.success(), "上游 {dep} 未成功，跳过本节点");
            inputs.push((dep.clone(), result.output.clone()));
        }
        Ok(format!(
            "Task: {}\n\n---\n\nUpstream Inputs:\n{}",
            node.task,
            merge_inputs(&inputs, node.input_merge)
        ))
    }

    fn dispatch(&mut self, manager: &mut Manager) {
        while let Some(index) = self.deps.ready.pop_front() {
            let id = self.ids[index];
            let node = &self.graph.nodes[index];
            match self.input(node, manager) {
                Ok(prompt) => {
                    self.running.insert(id, index);
                    manager.queue(
                        id,
                        Job {
                            prompt,
                            identity: node.identity(),
                            model: node.model.clone(),
                            ..Default::default()
                        },
                    );
                }
                Err(error) => {
                    // 跳过也算终态，继续传播失败，其他分支不受影响。
                    self.failed = true;
                    manager.finish(
                        id,
                        SubAgentResult::stopped(SubAgentStatus::Skipped, &error.to_string()),
                    );
                    self.deps.finish(index);
                }
            }
        }
    }

    pub(super) fn advance(
        &mut self,
        finished: &[u64],
        manager: &mut Manager,
    ) -> Option<(bool, String)> {
        for id in finished {
            // 同一轮可能还有与当前图无关的后台任务。
            if let Some(index) = self.running.remove(id) {
                let succeeded = manager.result(*id).is_some_and(SubAgentResult::success);
                // 已成功的依赖从等待列表移除，失败的保留到跳过回执。
                if succeeded {
                    for &child in &self.deps.children[index] {
                        manager.release_dependency(self.ids[child], &self.graph.nodes[index].id);
                    }
                }
                self.failed |= !succeeded;
                if self.first.is_none()
                    && self.outputs.contains(&index)
                    && (self.graph.output_merge != OutputMerge::First || succeeded)
                {
                    self.first = Some(index);
                }
                self.deps.finish(index);
            }
        }
        self.dispatch(manager);
        if !self.running.is_empty() {
            return None;
        }
        let (selected, failed) = match (self.graph.output_merge, self.first.as_ref()) {
            (OutputMerge::First, Some(index)) => (std::slice::from_ref(index), false),
            _ => (self.outputs.as_slice(), self.failed),
        };
        let results: Vec<_> = selected
            .iter()
            .map(|&i| {
                let result = manager.result(self.ids[i]).expect("图中节点均已结束");
                (self.graph.nodes[i].id.clone(), result.output.clone())
            })
            .collect();
        Some((failed, merge_outputs(&results, self.graph.output_merge)))
    }
}

fn merge_inputs(inputs: &[(NodeId, String)], strategy: InputMerge) -> String {
    if inputs.is_empty() {
        return String::new();
    }

    match strategy {
        InputMerge::Concat => inputs
            .iter()
            .map(|(id, output)| format!("[Output from {}]:\n{}", id, output))
            .collect::<Vec<_>>()
            .join("\n\n---\n\n"),
        InputMerge::Structured => {
            let entries: Vec<serde_json::Value> = inputs
                .iter()
                .map(|(id, output)| serde_json::json!({"from": id, "output": output}))
                .collect();
            serde_json::to_string_pretty(&entries).unwrap_or_else(|_| "[]".to_string())
        }
    }
}

fn merge_outputs(results: &[(NodeId, String)], strategy: OutputMerge) -> String {
    if results.is_empty() {
        return String::new();
    }

    match strategy {
        OutputMerge::All => {
            let entries: Vec<serde_json::Value> = results
                .iter()
                .map(|(id, output)| serde_json::json!({"node": id, "output": output}))
                .collect();
            serde_json::to_string_pretty(&entries).unwrap_or_else(|_| "[]".to_string())
        }
        OutputMerge::First => results.first().map(|(_, o)| o.clone()).unwrap_or_default(),
        OutputMerge::Concat => results
            .iter()
            .map(|(id, output)| format!("[{}]:\n{}", id, output))
            .collect::<Vec<_>>()
            .join("\n\n"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn graph(nodes: serde_json::Value) -> TaskGraph {
        serde_json::from_value(json!({"nodes":nodes})).unwrap()
    }

    #[test]
    fn invalid_graph_starts_no_workers() {
        for nodes in [
            json!([{"id":"a","task":"read","depends_on":["missing"]}]),
            json!([{"id":"a","task":"a","depends_on":["b"]},{"id":"b","task":"b","depends_on":["a"]}]),
            json!([{"id":"a","task":"a"},{"id":"a","task":"b"}]),
        ] {
            let mut manager = Manager::default();
            assert!(DagRun::start(graph(nodes), &mut manager).is_err());
            assert!(manager.snapshot().is_none());
        }
    }

    #[test]
    fn graph_titles_preserve_names_node_ids_and_dependencies() {
        let graph = graph(json!([
            {"id":"a","task":"准备"},
            {"id":"b","task":"检查","name":"评审员","depends_on":["a"]},
            {"id":"c","task":"核对","template":"verifier","depends_on":["a"]}
        ]));
        let mut manager = Manager::default();
        DagRun::start(graph, &mut manager).unwrap();
        let views = manager.snapshot().unwrap();
        assert_eq!(views[0].title, "DAG · a");
        assert_eq!(views[1].title, "评审员 · DAG · b ← a");
        assert_eq!(views[2].title, "verifier · DAG · c ← a");
        let root = views[0].report.as_ref().unwrap();
        let dep = views[1].report.as_ref().unwrap();
        let templated = views[2].report.as_ref().unwrap();
        assert_eq!(root.group_id, dep.group_id);
        assert_eq!(root.role, None);
        assert_eq!(dep.role.as_deref(), Some("评审员"));
        assert_eq!(templated.role.as_deref(), Some("verifier"));
        assert_eq!(dep.dependencies, ["a"]);
        assert_eq!(dep.phase, WorkerPhase::Waiting);
        assert_eq!(root.phase, WorkerPhase::Queued);
        assert!(
            !serde_json::to_string(&manager.transitions())
                .unwrap()
                .contains("准备")
        );
    }

    #[test]
    fn waiting_snapshot_only_lists_unresolved_dependencies() {
        let graph = graph(json!([
            {"id":"a","task":"a"}, {"id":"b","task":"b"},
            {"id":"c","task":"c","depends_on":["a","b"]}
        ]));
        let mut manager = Manager::default();
        let mut run = DagRun::start(graph, &mut manager).unwrap();
        let [a, b, _] = run.ids[..] else { panic!() };
        manager.finish(a, SubAgentResult::stopped(SubAgentStatus::Completed, "ok"));
        assert!(run.advance(&[a], &mut manager).is_none());
        let views = manager.snapshot().unwrap();
        let waiting = views[2].report.as_ref().unwrap();
        assert_eq!(waiting.dependencies, ["a", "b"]);
        assert_eq!(waiting.waiting_for, ["b"]);
        assert_eq!(waiting.phase, WorkerPhase::Waiting);
        manager.finish(b, SubAgentResult::stopped(SubAgentStatus::Timeout, "超时"));
        assert!(run.advance(&[b], &mut manager).unwrap().0);
        let views = manager.snapshot().unwrap();
        let skipped = views[2].report.as_ref().unwrap();
        assert_eq!(skipped.waiting_for, ["b"]);
        assert_eq!(skipped.phase, WorkerPhase::Skipped);
    }

    #[test]
    fn failed_dependencies_skip_descendants_and_preserve_independent_outputs() {
        let graph = graph(json!([
            {"id":"a","task":"a"},
            {"id":"b","task":"b","depends_on":["a"]},
            {"id":"c","task":"c","depends_on":["b"]},
            {"id":"d","task":"d"}
        ]));
        let mut manager = Manager::default();
        let mut run = DagRun::start(graph, &mut manager).unwrap();
        let [a, b, c, d] = run.ids[..] else { panic!() };
        manager.finish(a, SubAgentResult::stopped(SubAgentStatus::Timeout, "超时"));
        assert!(run.advance(&[a], &mut manager).is_none());
        for id in [b, c] {
            assert!(matches!(
                manager.result(id).unwrap().status,
                SubAgentStatus::Skipped
            ));
        }
        assert_eq!(run.running.len(), 1);
        let views = manager.snapshot().unwrap();
        let reports: Vec<_> = views.iter().map(|v| v.report.as_ref().unwrap()).collect();
        assert_eq!(reports[0].phase, WorkerPhase::TimedOut);
        assert_eq!(reports[1].phase, WorkerPhase::Skipped);
        assert_eq!(reports[1].waiting_for, ["a"]);
        assert_eq!(reports[2].waiting_for, ["b"]);
        assert_eq!(reports[2].runs, 0);
        manager.finish(
            d,
            SubAgentResult::stopped(SubAgentStatus::Completed, "独立结果"),
        );
        let (failed, output) = run.advance(&[d], &mut manager).unwrap();
        assert!(failed);
        let rows: serde_json::Value = serde_json::from_str(&output).unwrap();
        assert_eq!(rows[0]["node"], "c");
        assert!(rows[0]["output"].as_str().unwrap().contains("跳过"));
        assert_eq!(rows[1]["output"], "独立结果");
    }

    #[test]
    fn merge_uses_declared_order_and_preserves_sources() {
        let inputs = [
            ("b".to_owned(), "2".to_owned()),
            ("a".to_owned(), "1".to_owned()),
        ];
        let merged = merge_inputs(&inputs, InputMerge::Structured);
        let rows: serde_json::Value = serde_json::from_str(&merged).unwrap();
        assert_eq!(rows[0], json!({"from":"b","output":"2"}));
        assert_eq!(
            merge_outputs(&inputs, OutputMerge::Concat),
            "[b]:\n2\n\n[a]:\n1"
        );
    }

    #[test]
    fn first_merge_picks_first_successful_output_even_after_earlier_failure() {
        let graph: TaskGraph = serde_json::from_value(json!({
            "output_merge": "first",
            "nodes": [
                {"id": "a", "task": "a"},
                {"id": "b", "task": "b"},
                {"id": "c", "task": "c"}
            ]
        }))
        .unwrap();
        let mut manager = Manager::default();
        let mut run = DagRun::start(graph, &mut manager).unwrap();
        let [a, b, c] = run.ids[..] else { panic!() };
        // 第一个输出节点失败不应被 First 选中
        manager.finish(a, SubAgentResult::stopped(SubAgentStatus::Timeout, "超时"));
        assert!(run.advance(&[a], &mut manager).is_none());
        // 第二个输出节点成功，第三个节点后失败也不应将 First 标为整体失败
        manager.finish(
            b,
            SubAgentResult::stopped(SubAgentStatus::Completed, "命中结果"),
        );
        assert!(run.advance(&[b], &mut manager).is_none());
        manager.finish(
            c,
            SubAgentResult::stopped(
                SubAgentStatus::Failed(crate::WorkerFailure::ModelRequest, "次要失败".into()),
                "次要失败",
            ),
        );
        let (failed, output) = run.advance(&[c], &mut manager).unwrap();
        assert!(!failed);
        assert_eq!(output, "命中结果");
    }
}
