---
status: active
---

# 协议适配器与 features

> 所属领域：[模型接入](README.md)

## 协议适配器

### 端点与认证

| 协议 | `protocol` 取值 | 请求 | 默认认证 |
| --- | --- | --- | --- |
| Chat Completions | `chat-completions` | `POST {base_url}/chat/completions`，`stream: true` | `bearer` |
| Responses | `responses` | `POST {base_url}/responses`，`stream: true` | `bearer` |
| Anthropic Messages | `anthropic-messages` | `POST {base_url}/v1/messages`，`stream: true`，带 `anthropic-version` | `x-api-key` |
| Google generateContent | `generate-content` | `POST {base_url}/models/{model}:streamGenerateContent?alt=sse` | `x-goog-api-key` |
| Google Interactions | `interactions` | `POST {base_url}/interactions`，`stream: true` | `x-goog-api-key` |

认证方式：

| `auth` | 请求头 |
| --- | --- |
| `bearer` | `Authorization: Bearer <key>` |
| `x-api-key` | `x-api-key: <key>` |
| `x-goog-api-key` | `x-goog-api-key: <key>` |
| `oauth:chatgpt` | `Authorization: Bearer <access token>`，见 [Sign in with ChatGPT](credentials.md#sign-in-with-chatgpt) |
| `oauth:vertex` | `Authorization: Bearer <access token>`；`auth.json` 中 `vertex` 配置了 `quota_project` 时附加 `x-goog-user-project: <quota_project>`，见 [Vertex AI OAuth](credentials.md#vertex-ai-oauth) |
| `none` | 不带认证头，用于本地服务 |

请求头只有认证头、协议或 provider 要求的头（`anthropic-version`、配置 `quota_project` 时的 `x-goog-user-project`）与三个通用头：`User-Agent: lattice/<版本> (linux <内核版本>; <架构>)`、`Accept: text/event-stream, application/json`，以及取 SessionId 的 `x-client-request-id`（provider 由此可知哪些请求属于同一会话）。认证头与请求路径由 `protocol`、`auth` 与 provider 配置决定。

传输：建连与读空闲各 30 秒，不设单独的请求总时限，流由 Turn deadline 约束。每个 Turn 第一次请求时解析、校验并固定目标地址，Turn 内复用连接；连接或传输错误后重新解析。

### 适配器的职责

- **请求。** 把当前路径上的对话、系统提示、工具定义和推理档位按协议与 features 通过一次序列化写出整包请求体，计长与实际写出共用同一套协议序列化器，请求字节以 `Content-Type: application/json` 发送；工具名原样发送，generateContent 的工具 schema 放在 `parametersJsonSchema`，Chat Completions 总是发送 `stream_options: {"include_usage": true}`。不发送采样参数（`temperature`、`top_p` 等），由服务端按模型默认值处理。投影规则与回放材料的处理由[会话合同的回放与跨 provider 投影](../session/conversation.md#回放与跨-provider-投影)维护。
- **用户消息与图片线格式。** 不含图片的用户消息保持单文本格式（Messages 空文本写作 `"(empty message)"`）。用户消息含 `Image` 时，投影先经 `validate_image_placement` 校验，再按 `parts` 顺序输出内容数组，对象键按字典序排列，`<mime>` 取 `ImageMediaType::mime_type()`，`<b64>` 为标准带填充无换行 base64：

  | 协议 | 消息外层 | 文本块 | 图片块 |
  | --- | --- | --- | --- |
  | `chat-completions` | `{"content":[...],"role":"user"}` | `{"text":"...","type":"text"}` | `{"image_url":{"url":"data:<mime>;base64,<b64>"},"type":"image_url"}` |
  | `responses` | `{"content":[...],"role":"user"}` | `{"text":"...","type":"input_text"}` | `{"detail":"auto","image_url":"data:<mime>;base64,<b64>","type":"input_image"}` |
  | `anthropic-messages` | `{"content":[...],"role":"user"}` | `{"text":"...","type":"text"}` | `{"source":{"data":"<b64>","media_type":"<mime>","type":"base64"},"type":"image"}` |
  | `generate-content` | `{"parts":[...],"role":"user"}` | `{"text":"..."}` | `{"inlineData":{"data":"<b64>","mimeType":"<mime>"}}` |
  | `interactions` | `{"content":[...],"type":"user_input"}` | `{"text":"...","type":"text"}` | `{"data":"<b64>","mime_type":"<mime>","type":"image"}` |
- **流式事件。** 把线上事件翻译为正文、reasoning 与工具调用的部件增量，交给 #312 的累积器组装完整回复。解析端对无歧义的厂商差异直接兼容，例如 `reasoning_content` 与 `reasoning` 两种字段都读取，Mistral 的 `content` 为分块数组时读取其中的 `thinking` 块。不认识的内容块或增量类型按不可重试的协议错误停止这次尝试，不静默丢弃；诊断只写协议、位置与类型名。
- **推理文字。** 仅在模型元数据明确 `reasoning = true` 时请求：Interactions 写 `generation_config.thinking_summaries: "auto"`；generateContent 在推理未关闭时写 `generationConfig.thinkingConfig.includeThoughts: true`，`thinkingBudget: 0` 和 toggle 关闭均不写。这两项与是否选档位无关，分别与现有 generation_config、thinkingConfig 字段合并。Messages 在同一元数据条件且 thinking 为 adaptive 时写 `display: "summarized"`，budget 和 disabled 不写；不选档位时不发 `thinking`，具体写法与原因见[档位映射](reasoning.md#档位映射)。`false` 或没有该标志时均不请求推理文字，所选档位照常发送。
- **结束原因。** 适配器把协议终态原因归一为 [FinishReason](../../reference/glossary.md)，包含 `kind: FinishReasonKind` 与 `raw: String`。`kind` 的 8 个序列化值为 `stop`、`tool_calls`、`length`、`context_window_exceeded`、`content_filter`、`refusal`、`incomplete`、`other`；类型与 `MAX_FINISH_REASON_RAW_BYTES = 64` 由 `lattice-conversation` 定义。

  | 协议 | `raw` 来源 | `kind` 映射 |
  | --- | --- | --- |
  | Chat Completions | `finish_reason` | `stop` → `stop`；`tool_calls`、`function_call` → `tool_calls`；`length` → `length`；`content_filter` → `content_filter`；其余 → `other` |
  | Responses | `response.completed` 取 `completed`；`response.incomplete` 取 `incomplete_details.reason` | `completed` 含 `function_call` item 时 → `tool_calls`，否则 → `stop`；`max_output_tokens` → `length`；`content_filter` → `content_filter`；其他 incomplete 原因按下文的错误路径处理 |
  | Anthropic Messages | `stop_reason` | `end_turn`、`stop_sequence` → `stop`；`tool_use` → `tool_calls`；`max_tokens` → `length`；`model_context_window_exceeded` → `context_window_exceeded`；`refusal` → `refusal`；其余 → `other` |
  | Google generateContent | 第一个 candidate 的 `finishReason` | 大小写不敏感匹配：`STOP` 含工具调用时 → `tool_calls`，否则 → `stop`；`MAX_TOKENS` → `length`；`SAFETY`、`RECITATION`、`BLOCKLIST`、`PROHIBITED_CONTENT`、`SPII`、`IMAGE_SAFETY`、`IMAGE_PROHIBITED_CONTENT`、`IMAGE_RECITATION` → `content_filter`；其余 → `other` |
  | Google Interactions | `interaction.completed` 的 `status` | 仅 `completed` → `stop`、`requires_action` → `tool_calls`、`incomplete` → `incomplete` 按完成处理；其他 status 按错误停止 |

  `raw` 只取结束原因字段本身，不含 `finishMessage`、`stop_details` 等附加说明。构造时把控制字符和空白折成单个 ASCII 空格并去首尾空格；字段存在但折叠后为空串时归一为 `Other("")`。超过 64 字节时按 UTF-8 字符边界截断到不超过 64 字节并去尾空格，同时把 `kind` 降级为 `other`，回复照常保存。反序列化严格核验规范形态。

  发送层 `client.rs` 在结束原因越过适配边界前经脱敏器（见[文本脱敏与诊断规整](../sanitization.md)）对 `raw` 脱敏，再按同一规则规范化。流完整结束记录 `DEBUG "provider stream completed"`，携带 `finish_reason_kind` 与脱敏后的 `finish_reason_raw`。流未收到协议终态结束原因事件即结束时（例如 Chat Completions 未收到非空 `finish_reason`、Messages 未收到 `stop_reason`、generateContent 未收到 `finishReason`），按 `UnexpectedEof` 等错误中断，不产生完整回复，`report.finish_reason` 为 `None`；终态记录 `DEBUG "provider stream ended without finish_reason"`（`finish_reason = None`）。已收到终态字段但规范化为空串的完成流仍记 completed 日志，与未收到终态事件分开。持久保存与异常结束后的结局见[关闭 Step 与 Turn](../session/steps.md#关闭-step-与-turn)。
- **Responses 的不完整回复。** `response.incomplete` 先更新用量；原因是 `max_output_tokens` 或 `content_filter` 时按完成处理，分别按上表记录 `length` 或 `content_filter` 类别，关闭仍打开的 item 并保存回复，允许缺少 `output_item.done`。半截工具参数仍由累积器的批次校验拒绝，不执行工具；完整调用沿用 Chat Completions 在 `length` 下的处理。其他或未知原因按 provider 错误停止，不保存回复。
- **Interactions 的不完整回复。** `interaction.completed` 的 `status = incomplete` 按完成处理，先更新用量，关闭仍打开的 step 并保存回复，按上表记录 `incomplete` 类别。协议没有给出具体原因，不将它推断为 `length`；半截工具参数仍由累积器的批次校验拒绝，不执行工具。`failed`、`cancelled`、`requires_continuation` 继续按 provider 错误停止，不保存回复。
- **prompt 拦截。** generateContent 只有 `promptFeedback.blockReason`、没有 candidates 时，按不可重试的 provider 错误停止这次尝试，诊断保留 `blockReason` 原文。
- **用量。** 按[用量换算](usage.md#用量换算)得出统一口径。
- **不使用服务端会话状态。** Responses 与 Interactions 固定发送 `store: false`，每次发送完整历史，不发送 `previous_response_id`、`previous_interaction_id`，不使用后台执行。

只有 Anthropic Messages 要求发送输出上限：`max_tokens` 直接取模型元数据的输出上限，缺失或为 0 时使用 32,768。其他协议不发送输出上限（例如 Responses 的 `max_output_tokens`），由服务端按模型默认值处理。

服务端对提示与 `max_tokens` 之和超出上下文窗口的处理依模型而异：Claude 4.5 以前返回 HTTP 400；第三方兼容端超窗时也可能直接返回 HTTP 400；Claude 4.5 及以后在提示本身可容纳时可接受请求，生成到窗口边界后以 `stop_reason = "model_context_window_exceeded"` 结束。该结束原因映射为 `FinishReasonKind::ContextWindowExceeded`，与 `length` 区分：`length` 是输出达到 `max_tokens`，继续生成或调高输出上限即可；`context_window_exceeded` 是上下文窗口已满，继续只会更长，需要压缩历史或开新会话。

### 发送前检查与大小限制

`ResolvedRequest::check_request`（供 `lattice-server` 准入前预检）与每次 `ResolvedRequest::stream_chat` 发送前共用同一检查入口，在不读取图片原始字节、不发起网络请求的前提下按顺序核对：

1. **请求目标与身份。** `ChatRequest.target` 与解析句柄的 `ModelTarget` 一致，且携带 `SessionId`（`client_request_id`）。
2. **模型输入能力。** 请求消息（含历史重放与当前轮输入）包含用户 `Image` 片段时：目标模型合并后的 `input` 为 `Some(list)` 且不含 `image` 的，以不可重试的 `LlmError::UnsupportedInput` 拒绝（属于配置类拒绝，消息只含中文说明：`模型 <model> 不支持图片输入；请改用支持图片的模型，或执行 lattice session context-op 移出/替换历史图片，或执行 lattice session rewind 退回不含图片的节点`）；`input` 为 `None`（元数据未知）时放行，由远端服务判定。
3. **本地请求体预算。** 构造目标协议 `RequestBody` 并经同源流式序列化器计算编码后的整包 JSON UTF-8 字节数，上限为 `MAX_MODEL_REQUEST_BYTES`（32 MiB，即 33,554,432 字节，含等于上限）。

本地请求体预算与远端 `HTTP 413` 独立判定，两者均不可重试：

| 情形 | 判定位置与条件 | 性质与依据 | 错误分类与面向用户的说明 |
| --- | --- | --- | --- |
| 超过本地请求体预算 | 发送前检查（`ResolvedRequest::check_request` 与每次 `stream_chat`）算出编码后 HTTP 请求体 `> MAX_MODEL_REQUEST_BYTES`（32 MiB，即 33,554,432 字节） | LATTICE 后台单次模型 HTTP 请求体的本地内存预算，五种协议统一适用，不代表远端服务的协议上限 | 不读取图片、不发出 HTTP 请求，返回不可重试的 `LlmError::RequestBudgetExceeded`（协调层在准入前映射为 `BadRequest` 并保留该说明，步骤执行中作为不可重试尝试错误结束）；说明“编码后的模型请求超过 LATTICE 本地请求体预算（32 MiB），请减少图片，或执行 lattice session context-op 精简历史内容与图片、lattice session rewind 退回较早节点或新建会话” |
| 目标服务拒绝请求大小 | 本地预算内放行发出后，远端返回 `HTTP 413` | 具体目标服务或网关的载荷上限（如 Gemini inline 20 MB 限制） | `transport::status_error` 固定标为不可重试（`retryable = false`、`retry_after = None`，忽略 `x-should-retry` 与 `Retry-After`，不附等待提示），在 256 字符单行上限内保留远端脱敏摘要并附说明：“目标服务拒绝了本次请求大小（HTTP 413），请减少图片，或执行 lattice session context-op 精简历史内容与图片、lattice session rewind 退回较早节点或新建会话” |

### 回放来源

每次尝试记录来源 `(protocol, provider id)`。reasoning、签名、加密 reasoning 与逐片段回放状态只在协议和 provider `id` 都相同时回放；任一不同时去除这些材料。来源不含 endpoint：同一 provider `id` 在 `providers.toml` 中改了 `base_url` 之后仍回放此前的签名，新 endpoint 可能拒绝这些签名；要换 endpoint 时使用新的 provider `id`。

provider call ID 在工具调用与工具结果两侧原样保留，切换协议或 provider 都不去除。对话历史中的工具调用缺少 call ID 时省略对应字段，不合成 ID，也不在本地判断目标协议是否接受，由目标 API 返回错误。所有协议的服务端工具调用响应都必须带 call ID；Chat Completions 流式调用以首次出现的增量为准，后续增量可省略 ID。缺少 ID 时当轮以不可重试的 malformed 错误停止，不保存回复、不执行工具。跨来源投影保留中立语义，切回原来源时使用树中保存的原消息。

Responses 仅在模型元数据明确 `reasoning = true` 时带 `include: ["reasoning.encrypted_content"]`，使 `store: false` 时取得可回放的加密 reasoning；`false` 或没有该标志时不发送，是否选择档位及档位为 `off` 都不改变 include 的条件。Responses 回放时省略没有最终 `encrypted_content` 的 reasoning item，以及末尾没有后续 item 的 reasoning item；其文字仍以 Reasoning 语义保存。

Anthropic Messages 的 `redacted_thinking` 以空 Reasoning 片段及带 `redacted:` 标记的回放状态保存 `data`，只有 Messages codec 解释该标记；普通 thinking（包括空文本）的 signature 保持原编码。同完整来源时恢复原块、data 与顺序，跨来源时移除整个 Reasoning 片段，不产生空 Text。标记计入单片段 64 KiB 与尝试总量限制，data 不进入正文或 reasoning 显示增量。

## features

feature 由协议适配器的代码定义，配置只能在已有取值中选择。下表是已定义的全部 feature；新的厂商差异先在适配器中增加取值并测试，再在内置表或 `providers.toml` 中启用。

### Chat Completions

| feature | 取值 | 默认 | 作用 |
| --- | --- | --- | --- |
| `effort_param` | `reasoning-effort`、`reasoning-object` | `reasoning-effort` | 推理档位写作顶层 `reasoning_effort: "<档位>"`，或 OpenRouter 的 `reasoning: {"effort": "<档位>"}`；`off` 写作 `"none"` |
| `thinking_toggle` | `none`、`thinking-type`、`enable-thinking` | `none` | 关闭与开启推理的写法：`none` 时来自 toggle 项的 `off` 与 `high` 不可用；`thinking-type` 写 `thinking: {"type": "enabled" \| "disabled"}`；`enable-thinking` 写 `enable_thinking: true \| false` |
| `thinking_budget` | `none`、`thinking-budget`、`reasoning-max-tokens` | `none` | 按 token 数限制推理的写法：顶层 `thinking_budget: N`，或 OpenRouter 的 `reasoning: {"max_tokens": N}` |
| `reasoning_replay` | `none`、`reasoning-content`、`content-chunks` | `none` | 同来源回放时，助手消息中的 reasoning 怎样发回：不发；写作 `reasoning_content` 字段（内置表中需要它的厂商启用 `reasoning-content`）；写作 Mistral 的 `content` 分块（`thinking` 块在前） |
| `cache_markers` | 布尔 | `false` | 在系统提示与最后一条消息的末尾文本内容块上加 `cache_control: {"type": "ephemeral"}`（最后一条为含图用户消息且末块为图片时不加，也不前移到较早的文本块），用于阿里云的显式缓存 |

推理参数各部分的组合见[档位映射](reasoning.md#档位映射)。

### Responses

Responses 没有 feature。推理摘要请求由模型元数据决定，见[档位映射](reasoning.md#档位映射)。

适配器只发送 SIWC 也接受的字段（见[适配器的职责](#适配器的职责)），所以 `chatgpt` 不需要额外的 feature。

SIWC 的 `response.completed` 终态可能携带 `output: []`；此时解码器使用流中已通过 `response.output_item.done` 完成的 item，任一 item 未结束仍报错。非空 `output` 继续与流中的 item 交叉校验，缺少 `output` 仍报错。`response.incomplete` 的空 `output` 按[不完整回复](#适配器的职责)规则关闭仍打开的 item。

### Anthropic Messages

| feature | 取值 | 默认 | 作用 |
| --- | --- | --- | --- |
| `cache` | `automatic`、`none` | `automatic` | `automatic`：系统提示最后一块加显式断点，请求顶层加 `cache_control: {"type": "ephemeral"}` 由服务端放置对话末尾的断点；`none`：不发送缓存字段 |

`cache` 只在 Messages 上合法，支持 provider 级配置与 model 级覆盖。adaptive 的推理文字请求由模型元数据决定，见[档位映射](reasoning.md#档位映射)。

### Google generateContent 与 Interactions

这两种协议没有 feature。
