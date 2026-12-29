# goldesk-activity Specification

## Purpose
定义 Goldesk 跨项目 Activity 视图汇总当前窗口会话状态并安全处理待办审批与问答请求的行为。

## Requirements
### Requirement: 跨项目活动
Goldesk SHALL 在侧栏显示 Activity 和需关注数量，主区先列待处理请求，再按近期活动列运行中、完成未读和失败项目，显示项目、会话、时间和状态。

#### Scenario: 并发与空状态
- **WHEN** 多个项目有活动
- **THEN** 显示所有相关会话，运行本身不计入角标，无活动时展示空状态

#### Scenario: 阅读与导航
- **WHEN** 在后台、设置或 Activity 中收到结果
- **THEN** 保持未读，点击条目返回原项目会话并保留各自草稿，实际查看才清未读

### Requirement: 安全处理具体请求
Goldesk SHALL 在 Activity 复用会话的审批、选项和自填校验，绑定会话和具体请求。

#### Scenario: 请求已失效
- **WHEN** 请求取消、完成、替换或重复提交
- **THEN** 待办同步移除，旧动作不能处理其他请求

#### Scenario: 后台问题
- **WHEN** 在 Activity 回答后台会话的问题或允许、拒绝审批
- **THEN** 只向所属句柄发送合法决定，当前会话和未发送草稿保持不变

