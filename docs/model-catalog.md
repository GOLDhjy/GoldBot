# 本地模型目录

核心将 [models.json](../crates/goldbot-core/src/agent/LLMProvider/models.json) 编译进程序。修改预设和别名后运行 `cargo +1.100.0 test --locked -p goldbot-core agent::provider` 并重建。用户可在数据目录的 `models.toml` 覆盖能力，不用改源码。各入口共用同一目录。

## 字段和资料

以下按 JSON 的 `source` 分组，核对日期为 2026-12-31。各长度单位均为 Token。总窗口 `context_window_tokens` 包括输入和输出，`max_input_tokens` 只记录厂商另行规定的独立输入上限，`max_output_tokens` 是单次生成上限。未确认的值为 `null`。默认输出与最大输出分开记录。图片能力沿用 GoldBot 已支持的请求路径。价格为国内通用 API 每百万 Token 人民币参考价，按未命中输入、命中输入和输出分别记录，套餐、批处理和网关另计。只统计服务端回执，不据此计费。

### glm

[GLM-5.4](https://docs.bigmodel.cn/cn/guide/models/glm-5.4) 的 1M 按[厂商客户端配置](https://docs.z.ai/devpack/latest-model)取 1,000,000。[参数表](https://docs.bigmodel.cn/cn/guide/start/concept-param)列出默认 65,536、最大 131,072。[国内 Coding 建议](https://docs.bigmodel.cn/cn/coding-plan/latest-model)的 512,000 是可选压缩策略，可用环境变量单独设置窗口。[价格](https://docs.bigmodel.cn/cn/guide/start/pricing)适用于通用端点。

### kimi

[通用 K2 系列](https://platform.kimi.com/docs/pricing/chat)的窗口为 262,144，`kimi-k2.5` [已下线](https://platform.kimi.com/docs/changelog)，为兼容既有网关保留。[Coding 端点](https://www.kimi.com/code/docs/kimi-code/models)的 `kimi-for-coding` 对应 K2.8 Preview，窗口 1,048,576，公告计划于 2027-01-12 下线。`coding_aliases` 只在该端点归一。客户端指定的 32,768 是请求预算，未查到这两款独立的最大输出。

### mimo

[当前模型](https://mimo.mi.com/docs/zh-CN/quick-start/summary/model)三款 V2.6 均为 1M / 128K，按[官方配置示例](https://mimo.mi.com/docs/zh-CN/integration/opencode)统一取 1,048,576 / 131,072。[聊天接口](https://mimo.mi.com/docs/zh-CN/api/chat/openai-api-post)的默认输出与最大输出相同，包含思考。[实时价格](https://mimo.mi.com/docs/zh-CN/price/pay-as-you-go)按国内实时推理一栏记录。

### mimo-legacy

[发布历史](https://mimo.mi.com/docs/zh-CN/updates/model)中 V2.5 两款和 V2-Pro 为 1M，V2-Flash、V2-Omni 为 256K，沿用 1M = 1,048,576 和 256K = 262,144 的换算。这五款[已下线](https://mimo.mi.com/docs/zh-CN/updates/deprecate)，仅保留历史和明确配置的 ID。旧版默认输出不能证明最大输出。

### deepseek

[模型清单](https://api-docs.deepseek.com/api/list-models/)对两款模型均列出总窗口 1,048,576 和最大输出 393,216。[请求文档](https://api-docs.deepseek.com/api/create-chat-completion/)中未指定输出时，非思考、思考、最高思考强度分别为 8,192、65,536 和 131,072。[别名与分时价格](https://api-docs.deepseek.com/zh-cn/quick_start/pricing/)按空闲和高峰两档记录。

### minimax

[M2.5、M2.7 及高速版](https://platform.minimax.cn/docs/faq/models)已从按量 API 下线，部分套餐会转到 M3.1 Flash。保留 GoldBot 原有 204,800 兼容窗口和可选 ID。实际路由依赖账户，未将新型号的输出上限和价格用于旧 ID。请按网关实际限制覆盖。

## 自动压缩

1. 总窗口 W 依次取正数的全局 `GOLDBOT_CONTEXT_WINDOW_TOKENS`、模型级 `models.toml`、供应商窗口环境变量、对应型号或通用供应商声明。均未知时使用核心的 128,000 估算值。网关窗口更小时请显式设置。
2. 输出预算 O 优先采用实际请求值（如 Kimi 的 `max_completion_tokens`），省略时采用该型号和思考模式的服务端默认值，再回退到已知最大输出。模型级 `max_output_tokens` 可覆盖内置上限，预算不能超过该有效上限。若原预算留不下 1,024 个输入 Token，则最多取窗口的四分之一并同步下调请求字段，最少为 1。未配置且输出未知时不发送猜测值，仅用动态余量。
3. 安全预留 S 为近期输出移动平均的三倍，通常限制在 8,192 至 32,768，沿用小窗口保护。估算输入达到 `min(独立输入上限, W - max(O, S))` 即触发自动检查。未列独立上限时只看总窗口。工具定义计入输入，图片另有保护，须有合适的历史可整理。手动 `/compact` 不受自动阈值限制。

初始安全余量为 8,192 时，MiMo V2.6 Pro 在 1,048,576 − 131,072 = **917,504** 触发。相同窗口的 DeepSeek Flash 使用 high 时为 **983,040**，切换 max 后为 **917,504**。Kimi 通用 K2.5 按客户端请求计算为 262,144 − 32,768 = **229,376**。自定义网关若总窗口 128,000、最大输出 32,000、独立输入 90,000，则在 **90,000** 触发。上述值是估算输入阈值，实际用量以回执为准。

发送前按实际消息、工具定义和重试时追加的提示重新估算输入。若已知输出预算超过总窗口剩余空间，会在最终请求中收窄 `max_tokens` 或 `max_completion_tokens`。输入本身已超限时仍可能被服务端拒绝，此时应减少输入或改用更大的窗口。
