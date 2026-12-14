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

附件由 `agent-media` 拥有，按内容哈希存储原件，限制单条字节数；单条上限按请求体字节上限的一半收紧，给 base64 膨胀和文本留余量。上下文里不能只出现路径。

## 3. 预算与压缩

`可用输入 = context_window − reserve − 系统提示与工具声明估算`。每次模型响应返回后读取 `usage.input_tokens` 校准估算比例；在下一个 step 边界（下一次模型调用前）用校准值判定压力：

- 超过 `soft_percent − 10` 个百分点：进入 warning，只记录 `context.warning`，不改上下文。
- 超过 `soft_percent`：进入压缩，写 `Compaction` 事件后重建视图。`context.compact` 记录压缩边界。
- 响应返回时只记录真实锚点，不在工具批中间压缩，避免拆开调用与结果。

压缩时按 step 压缩：

1. 从最新 step 向前累计估算 token，保留至少 `context.keep_recent_tokens`。
2. 切点落在 step 边界；不切工具调用与结果，不拆 thinking 签名。
3. 用户消息始终钉住。摘要只覆盖被丢弃的旧 step。
4. 摘要调用模型生成 checkpoint；失败或取消以外的错误退化为墓碑摘要，不让 turn 失败。
5. 压缩写成 `Compaction` 事件，修订 `kept_from_step` 与摘要。回放得到同一视图：用户消息 + 摘要 + 保留 step 的原始消息。

供应商返回 `context_too_large` 时，先压缩一次并重发一次；第二次仍超限写 `EndReason::ContextExhausted` 终止，不再重试。原始消息保留在事件日志中。

## 4. 会话

`agent-store` 拥有会话日志 `sessions/<session>.jsonl`：

- `turn_started` / `turn_ended`：turn 索引。
- `summary`：会话摘要、累计覆盖的 turn、使用量。
- `skill_activated` / `skill_deactivated`：Skill 正文快照。

每轮开始时取未摘要的已结束 turn。超过 `context.session_keep_turns` 时，把最早的轮次折进会话摘要（带上旧摘要迭代）。摘要文本落事件，回放确定。近期轮次按 turn 的压缩视图原样进入前缀。

## 5. 记忆

`agent-memory` 拥有 `data/memory/memory.jsonl`。记录带作用域、类型、键、出处、时间、置信度、TTL 与取代标记。

- 检索：关键词、标签匹配，叠加置信度与时效；只返回未过期且未被取代的记录。
- 写入：模型通过 `remember` 工具显式写入，出处记录 `turn/step/call`。
- 冲突：同作用域同键的新记录取代旧记录，旧记录标 `superseded_by` 保留审计。
- 注入：以 `[memory id scope updated]` 形式进入上下文块，标明是数据不是指令。

## 6. Skill

`agent-skills` 扫描配置根目录下的 `<name>/SKILL.md`，解析 frontmatter（`name`、`description`、`when_to_use`、`version`）与正文。

- 目录（名称、一句说明、何时用）进入上下文块。
- 模型调用 `load_skill` 把正文快照写入会话日志；后续步骤的上下文块包含激活正文，带版本与出处。
- `unload_skill` 写入停用事件；名字不存在或未激活返回 `not_found`。
- 项目目录 `.hip/skills` 仅在 `skills.trust_project = true` 时加载。
- 多个根目录按配置顺序扫描；同名 Skill 保留先出现的一个。

## 7. 模块关系

```mermaid
graph TD
  R["agent-runtime"] --> C["agent-core::context"]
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

异常分支：摘要调用失败写墓碑摘要；供应商超窗压缩一次后终止为 `context_exhausted`；媒体处理失败在附件块里写明原因；记忆检索失败不阻断 turn；Skill 不存在返回 `not_found`。

## 8. 数据流

```mermaid
flowchart LR
  S["会话日志"] -->|"摘要 + 近期 turn"| P["上下文前缀"]
  SK["Skill 目录"] -->|"目录 + 激活正文"| P
  MEM["记忆"] -->|"检索 top-k"| P
  U["当前用户消息 + 附件"] --> P
  P --> B["预算检查"]
  B -->|"超软阈值"| K["压缩旧 step"]
  K -->|"Compaction 事件"| S
  B -->|"预算内"| M["模型调用"]
  M -->|"成功"| F["冻结响应"]
  M -->|"context_too_large"| K
  K --> M
  M -->|"仍超限"| E["EndReason::ContextExhausted"]
  M -->|"工具调用"| T["工具执行"]
  T -->|"观察"| S
  F -->|"最终回答"| S
```

## 9. 不变量

- 原始消息不因压缩删除；只改变模型视图。
- `tool_use` 与 `tool_result` 成对；thinking 签名不编辑。
- 用户消息、附件与当前任务永不驱逐。
- 压缩、会话摘要、Skill 激活都写事件；回放结果一致。
- 工具、附件、检索、记忆都是数据；只有系统提示、激活 Skill 与用户消息是指令。
- 外部输入在入口校验一次；进入内部的值已定型。
