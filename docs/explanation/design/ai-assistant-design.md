# AI 助手总体设计：协议层、Agent 循环与安全边界

> description: AI 助手的手写协议层、前端 Agent 循环、权限四道闸与压幻觉五道防线的整体设计
>
> created: 2026-12-03 14:05:00
>
> updated: 2026-12-03 14:05:00
>
> author:

---

## 1. 总览

Rhost 的 AI 助手**不依赖任何 Agent 框架或 LLM SDK**：后端只用 `reqwest` 发 HTTP、手写 JSON 与 SSE 解析，前端用 Vue 状态机驱动工具循环。整个助手可以概括为一句话：

> **后端是"无脑"的协议管道，前端是"有脑"的 Agent 循环。**

```
┌──────────────────────��───────────────────────────────────┐
│ 前端 AiChatPanel.vue（Agent 大脑）                        │
│  · 上下文装配（规则→技能→记忆→摘要）                      │
│  · 工具提案裁决（权限档 / 高危规则 / 豁免表）              │
│  · 工具循环推进（pumpProposals / settleProposalRound）    │
│  · 计划步骤状态机、渲染、持久化                          │
└───────────┬──────────────────────────────────────────────┘
            │ Tauri invoke / app.emit 事件
┌───────────▼──────────────────────────────────────────────┐
│ 后端 ai.rs（协议管道，无状态机）                          │
│  · 构造请求体、发请求、解析 SSE                           │
│  · 工具提案原样透传（不执行、不裁决）                     │
│  · 工具执行：参数校验 → SSH exec 命令 → 截断回传          │
└───────────┬──────────────────────────────────────────────┘
            │ reqwest
┌───────────▼──────────────────────────────────────────────┐
│ OpenAI 兼容 chat/completions  或  Anthropic 原生 /v1/messages │
└──────────────────────────────────────────────────────────┘
```

设计取舍：**协议刻意不引 SDK**，把"控制权"留在自己手里——授权、审计、隐私边界都能精确实现；代价是每接一种新协议/新模型特性都要手写翻译层（Anthropic 支持即是一例）。

## 2. 依赖清单

| 层 | 依赖 | 用途 |
|---|---|---|
| 后端 | `reqwest`（rustls，带 `json` + `stream`） | 唯一相关的 HTTP 客户端 |
| 后端 | `serde` / `serde_json` | 请求体与响应体 |
| 后端 | `tokio` / `tokio-util` | 异步运行时、取消令牌 |
| 前端 | `vue` / `markdown-it` / `highlight.js` | 渲染 |

**没有** `async-openai`、`openai`、`anthropic`、`langchain`、`rig`、`genai`、Vercel AI SDK 之类。

## 3. 协议层

### 3.1 两种上游协议

| 协议 | 端点 | 鉴权 | 消息形状 |
|---|---|---|---|
| OpenAI 兼容（默认） | `{base}/chat/completions` | `Authorization: Bearer` | `messages[]` + `tools` + `tool_choice` |
| Anthropic 原生 | `{base}/v1/messages` | `x-api-key` + `anthropic-version: 2023-06-01` | `system` 顶层参数 + `messages[]` 内容块 |

内部消息模型**统一为 OpenAI 形状**（`system`/`user`/`assistant`/`tool` + `tool_calls`），Anthropic 协议由 `src-tauri/src/ai/anthropic.rs` 翻译：

- `system`/`developer` → 顶层 `system` 参数（多条合并）
- `assistant.tool_calls` → `tool_use` 内容块
- `role:"tool"` → `user` 消息里的 `tool_result` 块（连续多个合并进同一条 user 消息）
- OpenAI `image_url` → Anthropic `image` 块（data URL 转 base64 source，http URL 转 url source）
- 工具定义 `parameters` → `input_schema`；`tool_choice` → `{"type":"tool","name":X}`
- SSE 事件：`content_block_start`（tool_use 建槽）、`content_block_delta`（`text_delta`/`thinking_delta`/`input_json_delta`）、`message_delta.stop_reason`

两条路径产出的前端事件语义**完全一致**，前端对协议无感知。

### 3.2 流式事件契约

后端 `app.emit` 广播，前端按 `scope` 过滤：

| 事件 | 载荷 | 含义 |
|---|---|---|
| `ai-token` | `{scope, kind:"content"\|"reasoning", delta}` | 增量 token |
| `ai-tool-calls` | `{scope, calls:[{id,name,arguments}]}` | 工具提案（**后端不执行**） |
| `ai-done` | `{scope, reason:"completed"\|"stopped"}` | 正常结束 / 用户中止 |
| `ai-error` | `{scope, message}` | 流式阶段错误 |

### 3.3 非流式路径

滚动摘要（`ai_summarize`）与记忆提取（`ai_extract_memories`）走 `chat_non_stream`：system 指令 + 消息，180s 超时，取首个 choice 的 `message.content`（Anthropic 路径取 `content[].text` 拼接）。

### 3.4 探活

`ai_test_connection` 请求 `GET {base}/models`（Anthropic 为 `/v1/models`），返回延迟、状态码、模型数量与前 20 个模型 id。

## 4. Agent 循环（前端）

### 4.1 一次对话的时序

```
用户提问
  ↓ 装配上下文（规则→技能→记忆→摘要→会话上下文，合并为单条 system）
后端 ai_chat_stream ──POST──► 模型
  ↓ SSE
ai-token ──► 前端增量渲染
ai-tool-calls ──► 前端裁决 + 执行
  ↓ 把结果拼成 role:"tool" 消息（每个 tool_call 都有回执）
continueToolRound() ──► 再发一轮 ──► 模型继续
  ↓ 直到模型不再要工具 / 达到轮次上限
ai-done ──► 本轮结束
```

### 4.2 关键状态与调度

| 组件 | 职责 |
|---|---|
| `pumpProposals()` | 调度器：把 `pending` 的写操作提案入队，弹出首项；无待裁决且 `awaitingContinue` 则推进轮次 |
| `settleProposalRound()` | 等本轮所有提案落定（`pending`/`autoRunning` 都清空）才推进；幂等（`awaitingContinue` 消费即清） |
| `autoRunning` | 竞态防护：执行中的提案不误入队（`ai-tool-calls` 与 `ai-done` 几乎同时到达） |
| `awaitingContinue` | 防止重复续跑 |
| `MAX_TOOL_ROUNDS = 6` | 单次用户输入最多 6 轮工具循环，超出终止并提示重新提问 |

### 4.3 上下文装配

- system 前缀按「**规则 → 技能 → 记忆 → 摘要 → 会话上下文**」顺序拼成**单条**（注意力靠后原则：越稳定、越全局的约定越靠前；合并为单条兼容多 system 支持不一的上游）
- 技能/规则：`app_config/ai/skills|rules/*.md`，逐条可禁用
- 记忆：`app_config/ai/memory/memory.json`，跨会话保留
- 摘要：长对话滚动压缩，超限覆盖点之前的内容以 system 摘要注入
- 多模态：OpenAI content parts 数组，图片为 data URL，文本文件内联为 `<file>` 块

## 5. 权限控制：四道闸

### 闸 1｜工具分类

| 类别 | 工具 | 授权 |
|---|---|---|
| 只读 | `read_file`、`list_directory`、`get_system_info` | **无条件自动执行**，不弹窗 |
| 写 | `propose_command`、`edit_file`、`write_file`、`sftp_upload_file`、`sftp_download_file` | 进裁决队列 |
| 判定 | `propose_plan`、`conclude_plan` | 计划状态机裁决 |

### 闸 2｜会话级权限档

`execPermission`：`manual`（写操作全弹窗）/ `risky` / `full`（写操作全自动）。

**每次新建会话回落 `manual`**——杜绝"上次开了 full 忘了关"。权限档随会话走，不落盘。

### 闸 3｜高危规则匹配（`frontend/src/lib/aiRisk.ts`）

两层规则：

- **内置正则集**（不可编辑，是安全底线）：`rm`、`mkfs`/`dd of=`、`shutdown`/`reboot`、`chmod -R 777`、重定向写 `/etc` 或 `/dev/sd*`、`curl|wget … | sh`、`git push --force`
- **自定义关键词**：用户补充，纯子串匹配（大小写敏感，与 shell 语义一致）

判定细节：

1. **剥引号内文本**——避免 `echo "rm"` 误报
2. **按 `;` `&` `|` 分段**取命令词
3. **跳过前缀词与变量赋值**——`sudo`/`doas`/`env`/`nohup`/`VAR=x` 不算命令词
4. 多行命令逐行匹配，任一行命中即整段高危

### 闸 4｜会话豁免表

用户点「本会话允许」后，同一命令文本后续免弹窗。**精确匹配命令文本，且只对 `propose_command` 生效**——文件编辑不进豁免表。

### 补充：代码块直接执行是另一条路径

代码块的「直接执行」用设置里的三态 `aiExecConfirmMode`（`never`/`always`/`risky`）判定，与提案路径共享同一个 `matchHighRisk` 原语。

## 6. 压幻觉：五道防线

### 6.1 每个 tool_call 必须有回执

OpenAI 协议要求每个 `tool_call` 都有应答。前端把每个提案（哪怕 `rejected`/`expired`）都补齐一条 `role:"tool"` 消息——违反会让模型上下文错乱。

### 6.2 拒绝时给"明确指令"而非沉默

被拒的计划提案回传：

```json
{ "accepted": false, "rejected": true,
  "note": "用户已拒绝本次规划提案。禁止再次调用 propose_plan，请直接使用可用工具完成任务，不要再提案。" }
```

直接压制模型"反复再提案"这个典型幻觉。

### 6.3 同轮互斥检测（判定 vs 动作）

一轮里同时出现 `propose_plan`/`conclude_plan` **和**写操作 → 判定为模型幻觉，**丢弃计划**（判定让位于实际动作，日志事件 `ai.plan.conflict_dropped`）。`conclude_plan` 与写操作/计划同轮 → 收敛作废。

### 6.4 计划流程用 `tool_choice` 强制

强制规划轮下发 `tool_choice: {"type":"function","function":{"name":"propose_plan"}}`，服务端约束保证必然产出计划，不靠模型自觉。

### 6.5 "成功但无输出"显式信号

`write_file`/`edit_file` 成功时 stdout 为空。只回传空串会让模型误判"没生效"而重复执行，故回传：

```json
{ "success": true, "note": "工具执行成功，无标准输出" }
```

### 6.6 结果回传默认关闭

设置里「执行结果自动回传」默认**关闭**（零回传隐私边界）。关掉时模型看不到命令输出 → 无法基于事实推理 → 也就无法"幻觉出"一个不存在的执行结果。

## 7. 后端硬约束

前端裁决不是唯一防线，后端 `build_tool_command` 还有：

| 约束 | 说明 |
|---|---|
| 参数白名单 | 每个工具只认自己那几个参数 |
| shell 转义 | 路径一律 `shell_quote`；perl 替换侧转义 `\ $ @ /` |
| 关键文件黑名单 | `/etc/passwd`、`/etc/shadow`、`/etc/gshadow`、`/etc/sudoers`、`/etc/sudoers.d` 拒绝写入 |
| 自动备份 | 改文件前 `cp xxx xxx.bak.$(date +%s)` |
| 内容上限 | 单次编辑 64KB；只读输出 8KB 截断 |
| 独立 exec 通道 | AI 的命令走独立 SSH exec 通道，**不写进交互终端 PTY**——不污染命令行、不影响用户正在输入的内容 |
| 超时与取消 | exec 超时 10s；会话切换可 `ai_cancel_execs` 取消在飞任务 |

## 8. 凭据与隐私

- API Key **只存系统钥匙串**（`ai-api-key` account），前端保存时一次性提交；旧版明文 `settings.aiApiKey` 作为只读回退（兼容迁移前版本）
- 技能/规则/记忆文件内容会随对话发送给模型服务商——设置项的描述里已明示
- 终端内容不会以任何自动形式离开本机：只读工具是**模型主动发起**的 exec 查询，不是终端输出自动读取

## 9. IPC 命令清单

| 命令 | 作用 |
|---|---|
| `ai_chat_stream` | 发起一轮流式对话（带工具定义与 `tool_choice`） |
| `ai_stop_chat` | 中止指定 scope 的流式回复 |
| `ai_exec_tool` | 执行一个工具（参数 → SSH exec 命令 → 截断输出） |
| `ai_cancel_execs` | 取消某会话全部在飞 exec 任务 |
| `ai_test_connection` | 探活 + 列出模型 |
| `ai_set_api_key` / `ai_get_api_key` | 钥匙串里的 API Key 读写 |
| `ai_save_chat` / `ai_load_chat` / `ai_clear_chat` | 会话记录落盘（按 scope） |
| `ai_summarize` | 滚动摘要（非流式） |
| `ai_extract_memories` | 记忆提取（非流式） |
| `ai_list_prompt_assets` / `ai_reveal_prompt_dir` | 技能/规则清单与目录打开 |
| `ai_list_memories` / `ai_save_memories` / `ai_clear_memories` | 记忆管理 |

## 10. 内置工具定义

| 工具 | 参数 | 说明 |
|---|---|---|
| `read_file` | `path` | 读远程文件，≤8KB |
| `list_directory` | `path` | `ls -la` + 类型统计 |
| `get_system_info` | — | OS/内核/CPU/内存/磁盘/运行时间快照 |
| `edit_file` | `path` `old_text` `new_text` | 精确替换，先备份，≤64KB |
| `write_file` | `path` `content` | 全量覆盖，先备份，≤64KB |
| `sftp_upload_file` / `sftp_download_file` | — | 复用 SFTP 面板 IPC（进度可视化） |
| `propose_command` | `command` `reason` | 在终端执行命令（需授权） |
| `propose_plan` | — | 产出计划（规划轮强制下发） |
| `conclude_plan` | `outcome` `reason` | 判定剩余步骤无必要，提前收敛 |

## 11. 相关文档

| 主题 | 文档 |
|---|---|
| ReAct 循环（只读工具） | [ai-react-loop-design.md](./ai-react-loop-design.md) |
| 终端命令执行与授权 | [ai-terminal-exec-design.md](./ai-terminal-exec-design.md) |
| 技能 / 规则注入 | [ai-skills-rules-design.md](./ai-skills-rules-design.md) |
| 跨会话记忆 | [ai-memory-design.md](./ai-memory-design.md) |
| Plan-and-Act 编排 | [ai-plan-and-act-design.md](./ai-plan-and-act-design.md) |
| 规划触发机制 | [ai-plan-trigger-design.md](./ai-plan-trigger-design.md) |
| 计划提前收敛 | [ai-plan-early-convergence-design.md](./ai-plan-early-convergence-design.md) |
| 多模态输入 | [ai-multimodal-design.md](./ai-multimodal-design.md) |
| 用户侧使用指南 | [guides/ai-assistant.md](../../guides/ai-assistant.md) |
