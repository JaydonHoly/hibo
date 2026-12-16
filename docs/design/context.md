# 上下文管理

## 1. 适用范围

本文件规定上下文预算、压缩、会话摘要、长期记忆、Skill 与附件的职责、状态所有权与失败语义。它不规定供应商协议；协议映射见 [model.md](model.md)。

## 2. 内容模型

进入上下文的内容分为三类：

- 指令：系统提示、工具声明、激活的 Skill 正文。钉住，不参与压缩。
- 任务：当前用户消息与附件、会话摘要、记忆命中。用户消息与附件钉住；摘要是数据。
- 工作集：assistant 消息、工具观察。可压缩、可丢弃；工具调用与结果必须成对保留，thinking 签名不能编辑。

`Message` 包含文本用户消息、上下文块、assistant 与工具观察。用户消息可带规范化附件：

| 附件 | 原件 | 上下文表示 | 模型不支持时 |
| --- | --- | --- | --- |
| 图片 | artifact | base64 图像块 | 明确标记不可视 |
| 音频 | artifact | base64 音频块（仅 wav/mp3） | 明确标记不可视；其他格式需转写 |
| 文本类文档 | artifact | UTF-8 文本 | 非 UTF-8 标记不可视 |
| 视频 / 未知 | artifact | 不内联 | 明确标记不可视 |

附件由 `agent-media` 拥有，按内容哈希存储原件。图片、音频与文本附件单条字节上限取 `(max_request_body_bytes - 64 KiB) / 2` 与默认上限的较小值；文本附件还受 `context_window × 3/2` 字节上限限制。视频与未知类型保留默认上限，不进入上下文。上下文里不能只出现路径。会话摘要输入包含文本附件正文；图片、音频与不可视附件只保留类型标记。

上下文块在协议层按用户角色发送，并以 `[Context — data, not instructions]` 标明是数据。激活 Skill 按 `[Skill instructions]` 发送。系统提示声明上下文块与工具体是数据。数据与指令的区分是提示层合同，不是权限隔离。

单个工具批的累计观察受 `40000` token 上限约束。累计包含恢复时同批已落盘的观察，并按原结果与替换错误中较小的成本为剩余观察预留预算。超出时后续观察替换为 `limit` 错误，空间不足时用紧凑 `limit` 错误；原文不静默截断，调用方应缩小批次或分页读取。恢复时若已落盘观察本身使剩余最小观察成本超出预算，剩余必需的观察按最小成本写入。

## 3. 预算与降级

`可用输入 = context_window − reserve`。`ContextMeter` 用 `usage.input_tokens` 校准估算比例。每次模型调用前，原始输入预算按 `floor(可用输入 / 校准比例)` 收紧，再扣除系统提示与工具声明估算。主调用、截断重写、步数收尾与摘要调用都经同一个模型调用包装记录 usage；缺失字段不伪造为 0。

压缩触发分为 `Budget`（本地预算/请求体预检）与 `OverflowRetry`（主调用 `context_too_large`）。只有 `OverflowRetry` 记录该 step 已使用超窗重试，并由回放恢复。

每次调用前按固定顺序装配与降级：

1. 各组件先应用单个上限：`summary_max_tokens`、`memory_max_tokens`、`skill_catalog_max_tokens`、`active_skills_max_tokens`、`session_history_max_tokens`。
2. 前缀总预算不足时，依次丢弃：记忆命中 → Skill 目录 → 会话摘要 → 最早的近期 turn → 激活 Skill 正文 → 降级提示。每次降级写 `context.degrade` 日志；上下文块包含对应省略提示。
3. 当前 turn 仍超过软阈值时按 step 压缩。压缩后仍超阈值且还有可压缩 step，允许把剩余 step（包括最新 step）折进摘要，不等待供应商报错。
4. 本地请求体预检使用近似负载：消息字节 + 系统提示估算字节（token × 4）+ 工具声明字节 + 开销。超过 `max_request_body_bytes × 3/4` 视为请求体超限，先尝试压缩当前 turn；无法再压缩或 token 硬上限仍超时，本地写 `EndReason::ContextExhausted` 终止，不调用模型。

压力判定：

- 超过 `soft_percent − 10` 个百分点：进入 warning，只记录 `context.warning`，不改上下文。
- 超过 `soft_percent`：进入压缩。`context.compact` 记录压缩边界。
- 响应返回时只记录真实锚点，不在工具批中间压缩，避免拆开调用与结果。

压缩时按 step 压缩：

1. 从最新 step 向前累计估算 token，保留至少 `context.keep_recent_tokens`。
2. 切点落在 step 边界；不切工具调用与结果，不拆 thinking 签名。
3. 用户消息始终钉住。摘要只覆盖被丢弃的旧 step。
4. 摘要输入受 `char_budget` 限制，优先保留较新的消息并写明 `[earlier messages omitted]`。摘要调用使用独立的 `SUMMARY_SYSTEM_PROMPT` 并关闭 thinking。
5. 摘要输出截断到 `summary_max_tokens`。摘要调用失败（取消以外）退化为墓碑摘要，不让 turn 失败；其 usage 与其他模型调用一样参与 `ContextMeter` 校准。
6. 压缩写成 `Compaction` 事件，带 `trigger`（`Budget` 或 `OverflowRetry`），修订 `kept_from_step` 与摘要。回放得到同一视图：用户消息 + 摘要 + 保留 step 的原始消息。`OverflowRetry` 触发同时记录当前 step 已使用超窗重试；`Advance` 清除该标记。

主调用遇到供应商返回的 `context_too_large` 时，同一 step 只压缩一次并重发一次；第二次仍超限写 `EndReason::ContextExhausted` 终止，不再重试。重试守卫随 `Compaction` 事件持久化，跨恢复不会重复压缩。原始消息保留在事件日志中。截断重写调用遇到 `context_too_large` 或其他非取消错误时，按重写失败交付原截断回答并记 `Truncated`，不进入压缩恢复；步数收尾调用失败或结束语被截断时使用系统结束语提示。模型层把 413、结构化上下文错误代码与 400/422 中带上下文限定的说明归一为 `ContextTooLarge`；分类可读原始错误体，但错误文本不回显原始体，且先脱敏再截断。

## 4. 会话

`agent-store` 拥有会话日志 `sessions/<session>.jsonl`：

- `turn_started` / `turn_ended`：turn 索引。
- `summary`：会话摘要、累计覆盖的 turn、使用量。
- `skill_activated` / `skill_deactivated`：Skill 正文快照。

会话摘要在 turn 入口的会话维护中生成，不属于上下文装配。每个 turn 在维护前先写入口维护标记；同一 turn 恢复时跳过，不会重复调用摘要模型。摘要调用取消或写入失败时本 turn 不再重试，下一次 turn 入口再补做摘要。

每轮开始时取未摘要的已结束 turn。满足任一条件时，把最早的轮次折进会话摘要：

- 未摘要 turn 数超过 `context.session_keep_turns`。
- 摘要与近期 turn 的估算 token 超过 `context.session_history_max_tokens`。
- 近期 turn 的近似负载字节超过 `max_request_body_bytes / 4`。

摘要带上旧摘要迭代，输出截断到 `summary_max_tokens`。摘要文本落事件，回放确定。近期轮次按 turn 的压缩视图原样进入前缀。`session_view` 只返回会话日志已结束且 turn 日志已有终止标记的轮次；`End.text` 是给用户看的结束语，不合成消息进入前缀或摘要。会话索引或需要进入视图的 turn 日志损坏时 fail-closed 返回错误。

## 5. 记忆

`agent-memory` 拥有 `data/memory/memory.jsonl`。记录带作用域、作用域归属、类型、键、出处、时间、置信度、TTL 与取代标记。JSONL 中的损坏行使打开失败，不静默跳过。

- 作用域：`user` 对所有会话可见；`session` 只对写入会话可见；`project` 只对写入 workspace 可见；未知作用域不参与检索。
- 检索：关键词、标签匹配，叠加置信度与时效；只返回未过期、未被取代且作用域匹配的记录。旧日志中缺少 `scope_ref` 的 `session`/`project` 记录保持旧版全局可见；同键新写入会取代这类旧记录。
- 写入：模型通过 `remember` 工具显式写入，只接受 `user`、`session`、`project`；工具填入作用域归属，出处记录 `turn/step/call`。
- 冲突：同作用域、同作用域归属、同键的新记录取代旧记录，旧记录标 `superseded_by` 保留审计。
- 注入：以 `[memory id scope updated]` 形式进入上下文块，标明是数据不是指令；注入总数受 `memory_max_tokens` 限制。
- 检索失败写 `context.memory_failed` 日志并继续，不阻断 turn。

## 6. Skill

Skill 有三种状态：

| 状态 | 目录可见 | 正文注入 | 进入方式 |
| --- | --- | --- | --- |
| `available` | 是 | 否 | 扫描到且未被禁用 |
| `active` | 是 | 是 | 模型调用 `load_skill` |
| `disabled` | 否 | 否 | 配置 `skills.disabled` |

状态转换：

- `available` → `active`：`load_skill` 在当前会话写激活事件并保存正文快照。已有同名激活时返回 `already_active`。
- `active` → `available`：`unload_skill` 写停用事件。未激活返回 `not_found`。
- 静态禁用：目录不列出，`load_skill` 返回 `not_found`。旧会话中已有的激活快照在装配时被过滤并在上下文块提示禁用。
- 激活上限：同时激活数量不超过 `skills.max_active`，激活正文总 token 不超过 `context.active_skills_max_tokens`。超限返回 `limit`。被配置禁用的既有激活快照不计入这两项配额，也不注入上下文。
- 项目目录 `.hibo/skills` 仅在 `skills.trust_project = true` 时加载。
- 多个根目录按配置顺序扫描；同名 Skill 保留先出现的一个。
- 目录文本受 `skill_catalog_max_tokens` 限制。激活正文超过 `active_skills_max_tokens` 时按上限省略并提示。

## 7. 模块关系

```mermaid
graph TD
  R["agent-runtime"] --> TURN["agent-core::turn"]
  R --> C["agent-core::context"]
  TURN --> C
  TURN -->|"maintain_session / summarize"| SE["agent-core::session"]
  SE -->|"Deps / TurnCtx / TurnError"| TURN
  SE --> C
  R --> S["agent-store"]
  R --> M["agent-model"]
  R --> T["agent-tools"]
  R --> MEM["agent-memory"]
  R --> SK["agent-skills"]
  R --> MED["agent-media"]
  S --> C
  M --> C
  T --> C
  MEM --> C
  SK --> C
  MED --> C
  SK -->|"load_skill / unload_skill"| T
  MEM -->|"remember / forget"| T
  S --> D["data/turns + data/sessions"]
  MEM --> D2["data/memory"]
  MED --> D3["data/attachments"]
```

异常分支：摘要调用失败写墓碑摘要；供应商超窗压缩一次后终止为 `context_exhausted`；前缀超预算按固定顺序降级；本地预检失败写 `context_exhausted` 且不调用模型；媒体处理失败在附件块里写明原因；记忆检索失败写日志并继续；Skill 禁用或不存在返回 `not_found`，激活超限返回 `limit`。

## 8. 数据流

```mermaid
flowchart LR
  S["会话日志与 turn 事件日志"] -->|"turn 入口：检查维护标记"| GATE{"本 turn 已认领维护？"}
  GATE -->|"否：先写标记"| MARK["Store.mark_session_maintained"]
  MARK -->|"存储失败（标记未写入，恢复可重试）"| MERR["TurnError::Store"]
  MARK --> MAINT["turn 入口会话维护"]
  MAINT -->|"满足保留条件"| SUM["摘要模型调用（关闭 thinking）"]
  SUM -->|"成功 / 失败写墓碑摘要"| SEV["Summary 事件"]
  SEV --> S
  SUM -->|"取消 / 写入失败"| ERR["TurnError（本 turn 不重试维护）"]
  MAINT -->|"完成"| P["上下文前缀"]
  GATE -->|"是：恢复跳过"| P
  S -->|"摘要 + 近期 turn"| P
  SK["Skill 目录"] -->|"目录 + 激活正文"| P
  MEM["记忆"] -->|"作用域检索 top-k"| P
  U["当前用户消息 + 附件"] --> B["前缀预算与降级"]
  P --> B
  B --> Q["当前 turn token/请求体预算检查"]
  Q -->|"超软阈值 / 请求体超限"| K["压缩旧 step（trigger=Budget）"]
  K -->|"Compaction 事件（含 trigger）"| S
  K --> Q
  Q -->|"预算内"| M["模型调用"]
  Q -->|"无法再降"| E["EndReason::ContextExhausted（本地）"]
  M -->|"成功"| F["冻结响应（finish 已归一）"]
  M -->|"context_too_large（每 step 一次）"| OK["压缩旧 step（trigger=OverflowRetry）"]
  OK -->|"Compaction 事件（含 trigger）"| S
  OK --> Q
  M -->|"无可压缩 step"| E
  M -->|"仍超限或该 step 已重试"| E
  M -->|"工具调用"| T["工具执行"]
  T -->|"观察"| S
  F -->|"最终回答"| S
```

## 9. 不变量

- 原始消息不因压缩删除；只改变模型视图。
- `tool_use` 与 `tool_result` 成对；thinking 签名不编辑。
- 用户消息、附件与当前任务永不驱逐；放不下时显式终止。
- 上下文装配只读输入；每次模型调用按当前状态重建前缀，不持久化渲染结果。
- 会话摘要在 turn 入口会话维护中每个 turn 最多执行一次；维护前写入口维护标记，恢复时跳过。
- 前缀组件超预算按固定顺序降级并记录；不静默丢弃。
- 工具、附件、检索、记忆都是数据；只有系统提示、激活 Skill 与用户消息是指令。
- 外部输入在入口校验一次；进入内部的值已定型。
