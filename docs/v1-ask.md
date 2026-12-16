# SAG 原生问答 HTTP API

此文档描述基于 SAG Wiki v0.4.6 的 `/v1/ask`。它是对外契约，现有字段和字段含义保持兼容，后续版本可以增加字段。

## 提问

`POST /v1/ask` 使用与 `/v1/search` 相同的 `Authorization: Bearer <API Key>` 鉴权。请求的 `Content-Type` 为 `application/json`。

```json
{
  "question": "这项分析的样本期是什么？",
  "scope": ["/kb/因子研究"],
  "history": [
    { "role": "user", "content": "资料里有哪些动量因子分析？" },
    { "role": "assistant", "content": "有一项使用月度收益率的分析。" }
  ]
}
```

`question` 去除首尾空白后须有 1–2000 个字符。可省略 `history`。历史最多 10 轮，每轮依次是一条 `user` 消息和一条 `assistant` 消息，分别限 2000 和 12000 个字符。图片数据以外的请求体最大 256 KiB。客户端可以重发前几轮完成的文本。服务把这些文本转换成原生会话消息，在本次请求内使用，结束时释放。API 不创建或读取已保存的桌面对话，也不接受会话 ID。

可选的 `images` 为图片对象数组。每项提供 `data`，可传标准 Base64 或 `data:image/png;base64,…`，可另带 `mime` 和 `name`。最多 4 张，每张解码后为 1 字节至 5 MiB，且不超过 8000 万像素。仅接受 PNG、JPEG、WebP 和 GIF，声明的 MIME 必须与图片内容一致。带图时可省略 `question` 或留空，默认提问「请结合知识库分析图片内容」。带图请求体最大 28 MiB，扣除 `data` 值后仍须满足 256 KiB 上限。服务在内存中缩放和编码图片，使用支持视觉输入的回答模型。

可选的 `scope` 最多接受 100 个绝对文件夹或已索引文件路径。省略或传空数组时，使用 API Key 的全部授权范围。传入路径时，实际范围是所选路径与 Key 授权的交集。若任一路径超出授权，整次请求返回 403。可以用现有的 `GET /v1/folders` 列出当前 Key 有权选择的文件夹。

限目录的 Key 使用与 `/v1/search` 相同的精确索引文件集合。内置工具只能在有效范围内搜索、读正文、列文件和匹配文本。限定范围时（受限 Key，或任何带 `scope` 的请求），`list` 和 `grep` 不遍历磁盘，只按精确文件集合列出授权文件及其上级目录，不读取范围外的条目，也不读取项目的 `.gitignore` / `.sagignore`；文件是否被忽略以建索引时的规则为准。`list` 返回授权文件和由这些文件推得的子目录，因此空目录以及没有授权索引文件的子目录可能出现在网页问答的磁盘遍历结果中，但不会出现在限定范围的结果中。`list` 默认递归，`recursive:false` 只列一层，默认每页 2000 项。`grep` 固定递归，只返回内容匹配。两者的 `pattern` 都按相对所选目录的原文件路径匹配，例如 `*.csv`。`path` 指向单个文件时，匹配以原文件的父目录为基准。已转换的文件（CSV、XLSX 等）按原文件参与层级和匹配，读取的是转换后的正文。`path` 可以写原文件，也可以写转换结果。

限定范围时，解析遍历起点和构建条目列表时都会校验 Key 和所选目录。遍历会先读取候选条目的文件系统元数据，检查类型后再应用 `pattern`。`list` 对实际返回的条目逐一复核授权。`grep` 在读取候选文件前复核授权，读到匹配文档后再次复核。`grep` 的 `offset` 和页长作用于匹配结果，跳过匹配也可能需要先读取文件。

在这种模式下，工具遇到文件系统、忽略规则或数据库错误时，模型只会收到一条统一提示，其中不带路径和规则原文。不读数据的 `getTime`、`calculate` 与网页问答一致保留。SAG 会重新验证文件身份及授权，授权撤销也会取消正在进行的请求。配置给桌面模型的外部 MCP 不会连接，需要批准的调用会拒绝。

成功时一次返回完整 JSON。

```json
{
  "answer": "样本期为 2010 至 2020 年 [1]。",
  "citations": [
    {
      "n": 1,
      "title": "动量分析",
      "path": "/kb/momentum.md",
      "start_line": 12,
      "end_line": 15,
      "excerpt": "样本覆盖 2010 至 2020 年。"
    }
  ],
  "model": "示例模型",
  "elapsed_ms": 350,
  "sag_version": "0.4.6"
}
```

`n` 对应回答里的引用编号，行号为原文行号。空标题小节时省略 `heading`。`usage` 只在原生问答记录了标记数时出现，字段为 `prompt_tokens`、`completion_tokens` 和可计算时的 `total_tokens`，不用于计费。原生问答输出没有服务商的最终停止原因，当前省略可选字段 `finish_reason`。

整个响应不超过 512 KiB（与 `/v1/search` 的 `MAX_RESPONSE` 相同）。超出时按引用顺序截断 `excerpt`，排在后面的引用可能只剩编号、标题、路径和行号而没有 `excerpt`；`citations` 的条数和编号不变。去掉全部 `excerpt` 后，整个 JSON（回答加全部引用的编号、标题、路径、行号等元数据）仍超过上限时，返回 502 `ask_response_too_large`。

错误返回 `{"request_id":"…","error":{"code":"…","message":"…"}}`。

| 状态码 | `code` | 含义 |
|---|---|---|
| 400 | `invalid_request` | 请求格式、`question`、`history` 或 `scope` 条数不合要求 |
| 401 | `unauthorized` | 无效或缺少 Key |
| 403 | `path_not_allowed`、`scope_unavailable` | `scope` 超出授权，或授权范围失效 |
| 409 | `answer_not_configured` | 未配置回答模型或其 Key |
| 409 | `knowledge_tools_not_configured` | 回答模型关闭了 SAG 工具组，或没有启用 search、read、list、grep 中的任何一个；此时不会返回无依据的回答 |
| 400 | `bad_chat_image`、`image_input_unsupported` | 图片无效，或回答模型不支持图片输入 |
| 413 | `request_too_large`、`chat_image_too_large` | 请求体或单张图片超过上限 |
| 429 | `ask_busy` | 问答并发已满，稍后重试；不占用 `/v1/search` 的名额 |
| 502 | `ask_failed`、`ask_response_too_large` | 原生问答失败，或去掉全部摘录后仍超过响应上限 |
| 503 | `api_stopped` | API 已停止 |
| 504 | `ask_timeout` | 整体超时 |

格式、长度和模型配置在占用并发名额、计算可读文件集合之前检查。客户端断开会取消问答。

`GET /v1/ask` 是使用同一 API Key 鉴权的探测接口。返回 `{"sag_version":"…"}`。它检查路由、Key 及其范围，调用时不执行问答或访问模型。

现有的 `GET /v1/status` 同时返回 `sag_version` 和原有的 `version`，两者与问答接口报告的版本一致。

## 流式问答

在同一请求体中加 `"stream": true`，即可接收原生问答进度。省略该字段或设为 `false` 时返回上面的完整 JSON。两种模式使用同一个原生执行入口和结果构造函数，最终回答、引用、模型和用量的规则相同。

鉴权、请求格式、长度、模型配置、并发和范围检查在发送流式响应之前完成。此阶段的错误仍返回原有 JSON 错误体及 HTTP 状态。流开始后，HTTP 状态为 200，响应头为 `Content-Type: text/event-stream; charset=utf-8` 和 `Cache-Control: no-cache`。每个事件使用以下格式，`data` 是单行 JSON。

```text
event: answer
data: {"delta":"正文片段"}

```

| 事件 | data |
|---|---|
| `stage` | `{"stage":"思考中","count":0}`，原生阶段或计数变化 |
| `reasoning` | `{"delta":"思考片段"}`，依次拼接 |
| `tool` | `{"id":"调用编号","name":"read","finished":false}`，同编号的 `finished:true` 表示结束 |
| `answer` | `{"delta":"正文片段"}`，依次拼接；有 `"replace":true` 时先清空已有正文，再使用此片段 |
| `done` | 与非流式成功体相同的完整 JSON，包含同样的引用摘录大小限制，随后关闭流 |
| `error` | `{"code":"ask_timeout","message":"SAG 问答超时","status":504}`，随后关闭流 |

客户端当前正文的 UTF-8 长度最多为 512 KiB（`MAX_RESPONSE`）。普通 `answer` 事件增加正文长度，`"replace":true` 按替换后的正文重新计数。下一片段会使正文超出上限时，服务跳过该片段，返回 `ask_response_too_large`（状态 502）并取消执行。`done` 的完整 JSON 仍单独适用成功响应大小限制。

原生 `reasoning_block` 是累计快照，本接口忽略它，只转发 `reasoning_delta`，避免重复思考文本。思考片段按 UTF-8 累计最多转发 512 KiB。下一片段会使累计值超出上限时，服务省略该片段和之后的思考片段，问答继续执行。工具事件省略可选的 `summary`，只公开编号、名称与开始/结束状态。工具参数、路径、返回正文和内部错误链均不会进入工具事件。

连续 15 秒没有事件时，服务发送注释行 `: ping`，后接两个换行。整体时限从接收请求开始计算，执行未能在时限内完成时，流通过 `error` 返回 `status:504`。时限内已完成的结果可在时限后继续读取。图片输入不受模型支持时，流中返回 `image_input_unsupported`（状态 400）。其他流中失败使用 5xx，例如模型失败为 502、Key 被撤销或 API 停止为 503。客户端断开会取消模型和工具执行，执行退出后释放问答名额。超时后，仍在退出的执行可能继续占用名额，立即重试可能得到 429，建议稍等再试。事件队列最多缓冲 256 条原生进度；读取过慢导致积压时，流返回 `ask_stream_backpressure`、状态 503，并取消执行。

## 配置

- 使用 `sag service serve --data-dir <数据目录>` 运行。API 是否启用、监听地址与端口、Key 和目录范围仍由 SAG 的本地管理功能配置。回答模型、用于深度检索的 Jev、内置工具开关沿用该数据目录的 SAG 配置。
- 进程环境变量 `SAG_ASK_TIMEOUT_SECS` 控制问答总时限，默认 120 秒，有效范围 1–3600 秒。时限包含接收请求体和执行问答。
- 进程环境变量 `SAG_ASK_MAX_CONCURRENT` 控制同时进行的问答数，默认 3，有效范围 1–64。名额已满时立即返回 429，不排队；这个名额与 `/v1/search` 的共享请求名额分开。
- Powerfully 使用 `QA_BACKEND=sag-native` 时，将后端问答地址配置为提供本接口的 SAG 服务根地址，使用相应的 API Key。地址可指向本机或另一台机器。Powerfully 后端接收的可选 `scope` 原样转发。设置 `QA_BACKEND=legacy` 恢复已有检索加 DeepSeek 路径。

## 合入新版 SAG

1. 在新版标签上开分支，移植本提交。核对 `core/src/http_api/ask.rs` 的对外契约及 `http_api.rs` 中的 GET、POST 接线。沿用新版搜索 API 的 Key 鉴权、范围和取消信号。
2. 核对 `core/src/service.rs` 的 `RunQuery` 接线。确认 API 仍走原生问答，使用临时历史、无外部 MCP、自动拒绝审批。流式请求通过 API 执行选项中的事件通道接收 `Progress`，普通网页与桌面 RPC 仍使用默认执行选项。无需改原生 agent 循环。
3. 核对 `core/src/sag_mcp.rs` 中各个原生工具的授权入口和模型输入检查。API 权限经以下入口接入：`guard_file`（单个文件）、`walk_roots`（list、grep 的起点）、`api_files`（search、read 的精确文件集合）、`visit` 开头转到 `visit_api`（限定范围时不遍历磁盘）、grep 里的 `api_read_path`（原文件对应的转换结果），以及 `call_tool` 里 API 模式的错误消息替换。原生遍历循环本身与 v0.4.6 相同。新增能够读取知识库的工具前先接入相同检查。现有独立 CLI 和搜索工具构造点继续使用默认工具选项。
4. 执行 `cargo test --manifest-path core/Cargo.toml --locked` 和 `cargo build --manifest-path cli/Cargo.toml --locked`。PDF 转换相关测试需要 QPDF：设环境变量 `SAG_QPDF` 指向 `qpdf.exe`（或把 QPDF 放到 `src-tauri/bin/qpdf`），否则约 7 项 conversion / mineru 测试会因找不到 QPDF 失败。用本地假模型检查带引用的回答、无 Key、受限工具、历史、审批、超时和断连。Powerfully 的测试在另一个仓库：在 `D:\dev\powerfully-platform-coder` 运行 `npm run test:api`，验证客户端映射、健康检查与旧版开关。

## 已知限制

- 性能：每次问答先在后台线程算出可读文件集合；不受限 Key 带 `scope` 时先按所选路径筛掉无关文件，只对剩下的文件做文件系统检查。搜索结果的逐个权限复核在异步任务里同步执行，结果很多时会变慢。
- 问答进行中执行“清空全部数据”时，清空和 API 问答之间没有统一的先后顺序，清空不会等问答结束。之后每次工具调用和返回前的引用复核都会对失效文件拒绝，不会泄露数据；但请求可能失败，也可能在清空前已经完成并正常返回。
- 返回前的引用复核只核对路径、文件身份和授权，不核对内容哈希。问答期间原文被删除或移出授权时返回 403 `scope_unavailable`（不是表示"原文已变化"的其他状态码）。原文在原路径被修改并重新索引时可能不会报错，摘录是问答当时读到的内容。
- 限定范围时，一次问答始终使用请求开始时算出的文件集合，`list` / `grep` 也不读取当前的忽略规则。建索引之后新加的忽略规则，要等重新索引完成后才生效，而且只影响之后的请求。已经开始的问答里，只要文件仍在磁盘上、Key 仍授权，即使已经被移出索引，仍可能被列出或读取。类型检查时，无法读取元数据、类型与预期不同或已变成链接的条目会被跳过。元数据检查、授权复核与读取是分开的操作，无法用同一个文件句柄原子地保证检查后路径仍指向同一对象。
- 限定范围时，`list` / `grep` 先在内存里为起点目录构建条目列表（按路径排序的索引，只扫描该目录下的部分，构建期间检查取消），再按页返回。返回很多条目时（例如 `list` 默认每页 2000 项），每个条目仍要单独复核一次授权，耗时与返回条数成正比。全库 `grep` 会逐个读取候选文件，直到满足分页条件或遍历结束。请求开始时，受限 Key 的准备工作与 `/v1/search` 相同（逐个核对 Key 范围内的已索引文件），这部分耗时与文件总数成正比。上线时应使用 release 构建，debug 构建的逐文件检查可能慢数倍。耗时随构建方式、机器和负载变化。可运行 `cargo test --manifest-path core/Cargo.toml --locked --offline --release --lib measure_native_and_api_tools_for_a_large_library -- --ignored --nocapture`，在 2,103 个文件的夹具上记录范围准备和六组工具调用的耗时。1 秒是开发测试中的观察值，测试不以墙钟耗时判定通过，产品也未设 1 秒验收目标。
- 转换文档的引用 `path` 是转换结果的内部路径，可能位于用户的 AppData 目录并包含系统用户名，与 `/v1/search` 一致。
