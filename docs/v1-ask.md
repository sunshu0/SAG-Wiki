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

`question` 去除首尾空白后须有 1–2000 个字符。可省略 `history`。历史最多 10 轮，每轮依次是一条 `user` 消息和一条 `assistant` 消息，分别限 2000 和 12000 个字符。请求体最大 256 KiB。客户端可以重发前几轮完成的文本。服务把这些文本转换成原生会话消息，在本次请求内使用，结束时释放。API 不创建或读取已保存的桌面对话，也不接受会话 ID。

可选的 `scope` 最多接受 100 个绝对文件夹或已索引文件路径。省略或传空数组时，使用 API Key 的全部授权范围。传入路径时，实际范围是所选路径与 Key 授权的交集。若任一路径超出授权，整次请求返回 403。可以用现有的 `GET /v1/folders` 列出当前 Key 有权选择的文件夹。

限目录的 Key 使用与 `/v1/search` 相同的精确索引文件集合。内置工具只能在有效范围内搜索、读正文、列文件和匹配文本。SAG 会重新验证文件身份及授权，授权撤销也会取消正在进行的请求。配置给桌面模型的外部 MCP 不会连接，需要批准的调用会拒绝。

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

错误返回 `{"request_id":"…","error":{"code":"…","message":"…"}}`。无效或缺少 Key 返回 401，授权范围失效返回 403，未配置回答模型返回 409，问答失败返回 502，整体超时返回 504。客户端断开会取消问答。

`GET /v1/ask` 是使用同一 API Key 鉴权的探测接口。返回 `{"sag_version":"…"}`。它检查路由、Key 及其范围，调用时不执行问答或访问模型。

现有的 `GET /v1/status` 同时返回 `sag_version` 和原有的 `version`，两者与问答接口报告的版本一致。

## 配置

- 使用 `sag service serve --data-dir <数据目录>` 运行。API 是否启用、监听地址与端口、Key 和目录范围仍由 SAG 的本地管理功能配置。回答模型、用于深度检索的 Jev、内置工具开关沿用该数据目录的 SAG 配置。
- 进程环境变量 `SAG_ASK_TIMEOUT_SECS` 控制问答总时限，默认 120 秒，有效范围 1–3600 秒。时限包含接收请求体、等待并发名额和执行问答。
- Powerfully 使用 `QA_BACKEND=sag-native` 时，将后端问答地址配置为提供本接口的 SAG 服务根地址，使用相应的 API Key。地址可指向本机或另一台机器。Powerfully 后端接收的可选 `scope` 原样转发。设置 `QA_BACKEND=legacy` 恢复已有检索加 DeepSeek 路径。

## 合入新版 SAG

1. 在新版标签上开分支，移植本提交。核对 `core/src/http_api/ask.rs` 的对外契约及 `http_api.rs` 中的 GET、POST 接线。沿用新版搜索 API 的 Key 鉴权、范围和取消信号。
2. 核对 `core/src/service.rs` 的 `RunQuery` 接线。确认 API 仍走原生问答，使用临时历史、无外部 MCP、自动拒绝审批。确认普通网页与桌面 RPC 仍使用默认执行选项。无需改原生 agent 循环。
3. 核对 `core/src/sag_mcp.rs` 中各个原生工具的授权入口和模型输入检查。新增能够读取知识库的工具前先接入相同权限检查。现有独立 CLI 和搜索工具构造点继续使用默认工具选项。
4. 执行 `cargo test --manifest-path core/Cargo.toml --locked` 和 `cargo build --manifest-path cli/Cargo.toml --locked`。用本地假模型检查带引用的回答、无 Key、受限工具、历史、审批、超时和断连。用 Powerfully 的 `npm run test:api` 验证客户端映射、健康检查与旧版开关。
