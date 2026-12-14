# SAG Wiki 底座补丁清单

官方 v1.0.1 的基准为 `dc2afe3`。收口前的 Powerfully 底座为 `dbdb012`，包含 HTTP 问答、SSE、文档分页、请求级工具范围与视觉 MCP，以及 `[M-1]` 图表快照修复。用 `git diff dc2afe3..dbdb012 --stat` 查看迁移前的完整清单。同步后用 `git diff --stat <上游提交> -- core/src core/Cargo.toml` 查看差异。

## Cargo feature

`sag-core` 默认启用 `pf-extensions`。`cli/Cargo.toml` 沿用默认值，桌面包使用该 CLI 构建的服务。关闭后，`GET /v1/ask`、`POST /v1/ask` 和 `POST /v1/file` 不再注册，`GET /v1/status` 只保留上游的 `version` 字段作为版本标识。对于自行维护的下游 crate，可在 `sag-core` 的依赖声明中设 `default-features = false`。给 CLI 自身传 `--no-default-features` 不会改变该依赖的声明。

## 扩展源码

- `core/src/pf_extensions/ask.rs`、`ask/options.rs` 处理问答探测、请求解析、SSE、并发与研究限额、自带模型密钥、对外字段清洗。`deep` 的默认时限为 420 秒。
- `core/src/pf_extensions/query.rs` 为共享问答流程提供模型和推理设置、API 专用客户端、保密提示词及错误清洗。
- `core/src/pf_extensions/file.rs` 按 Key 范围读取已索引文件，沿用文件身份复核、行数和字节上限、编码与行尾处理。
- `core/src/pf_extensions/scope.rs` 构建精确索引文件集合，负责工具调用和引用校验、路径更替复查与诊断清洗。
- `core/src/pf_extensions/vision.rs` 组合模型工具选择和部署白名单，对受限读图使用携带范围的 stdio 子进程，并由 API 请求时限控制该工具的等待时间。

## 上游文件中的挂钩

下表用 Rust 符号定位。同步时先保留上游实现，再把每个挂钩接到相同的业务节点。

| 文件 | 挂钩点 | 原因与同步时的处理 |
| --- | --- | --- |
| `core/Cargo.toml` | `[features]`、`[dev-dependencies]` | 保留默认的 `pf-extensions` 及现有 feature。测试依赖的 Tokio `test-util` 支持 SSE 虚拟时钟用例。 |
| `core/src/lib.rs` | `mod pf_extensions` | 用 feature 属性装载扩展模块。 |
| `core/src/http_api.rs` | `ApiService::new`、`ask_slots`、`handle_http`、`dispatch`、`search_with_store` | 为问答初始化并发槽。在原有鉴权和取消上下文内分发 `POST /v1/ask`，保留 SSE 所需的 Key、API 停止和断连令牌。`dispatch` 注册扩展的探测和分页路由及方法检查，并通过扩展添加 `sag_version`。原有搜索构造 `SagTools` 时令 `api_scope` 为 `None`。 |
| `core/src/http_api.rs` | `KeyScope` 重导出、`HttpResponse`、`response`、`ApiError` | 扩展复用 HTTP 状态码、统一 JSON 响应和 Key 范围。可见性限于 crate。 |
| `core/src/http_api/access.rs` | `KeyScope`、`DirectoryGrant`、`validate`、`resolve`、`search_scope`、`check_document` | 扩展复用现有授权检查。同步时保持上游对失效授权、跨目录和符号链接的限制。 |
| `core/src/service.rs` | `Service::run_api_query`、`Op::RunQuery`、`run_query`、`execute_query` | API 入口复用上游查询。用执行上下文区分 API 与交互请求。模型、BYOK、限额和视觉策略调用扩展助手。同步时保留 API 的临时历史、私有进度、拒绝工具审批、跳过会话保存和大型工具结果落盘。`[M-1]` 要求 `api.is_none()` 时才运行 `attach_answer_figures`，当前由 `interactive` 表达。 |
| `core/src/agent.rs` | `DEFAULT_SYSTEM_PROMPT`、`AgentOptions`、`answer` | 保密提示复用上游默认提示。API 显式禁用工具时，工具定义、工具结果读取入口及模型返回的工具调用均被拦截。请求给出输出上限时才加 `max_tokens`，Responses 适配器会映射该字段。保留禁用工具的回归测试。 |
| `core/src/models.rs` | `reasoning_efforts`、`supports_reasoning_effort` | 复用模型能力表及 Responses 协议检测来校验请求级思考强度。将兼容性判定与上游能力表一并同步。 |
| `core/src/sag_mcp.rs` | `SagTools`、`selected_paths`、`visit`、`list`、`read`、`grep`、`execute_with_scope`、`call_tool` | API 的遍历和读路径委托给 `scope.rs`。在列出条目、读取原文及转换结果、发送给评分模型、返回查询结果之前保留范围检查。HTTP 问答绕过原生 grep 预读与共享 JEV 缓存，工具错误经过清洗。同步时把挂钩放在对应 I/O 前，并保留原生调用路径。 |
| `core/src/mcp.rs` | `connect`、`McpSession::open_with_proxy`、`open_session`、`call`、`test` | 按 feature 接入请求级 stdio 环境、Windows 无可见控制台及视觉调用的请求截止时间。保留上游六参数 `open_with_proxy`，同步时让原生调用继续使用普通凭据环境与工具超时。Windows 测试的 `python_command` 会跳过无法运行的 Python shim。 |
| `core/src/cli_service.rs`、`core/src/http_api/mcp.rs` | `SagTools` 构造点 | 原生 CLI 和原有 HTTP MCP 请求显式使用 `api_scope: None`。同步新增构造点时按调用来源设置范围。 |
| `core/src/http_api/tests.rs` | `ask_tests`、`authentication_keys_private_storage_and_stop_restore`、`powerfully_routes_are_absent_without_default_features` | 从扩展目录挂载问答集成测试以复用 API fixture。核对两个构建的版本字段与关闭 feature 后的已鉴权 404。 |
| `tests/mock_mcp.py` | `--vision` | 为扩展测试返回模拟的视觉工具和范围。 |

## 离线验证

在 SAG Wiki 仓库根目录运行。Windows 可在 PowerShell 中设置 `$env:CARGO_PROFILE_TEST_DEBUG = '0'`，减少测试链接的调试信息。

```powershell
cargo check --offline --locked --manifest-path core/Cargo.toml -p sag-core --no-default-features
cargo test --offline --locked --manifest-path core/Cargo.toml -p sag-core --no-default-features --lib -- http_api:: --test-threads 4
cargo test --offline --locked --manifest-path core/Cargo.toml -p sag-core --lib -- http_api:: pf_extensions:: agent:: service:: service_tests:: mcp:: sag_mcp:: --test-threads 4
cargo build --offline --locked --release --manifest-path cli/Cargo.toml --bin sag -j 2
./cli/target/release/sag.exe --version
```

对于 v1.0.1，版本命令应输出 `sag 1.0.1`。默认测试正常运行问答、SSE、分页、范围与视觉用例，关闭 feature 的 HTTP 测试核对原有 API 和扩展路由的 404。文档站的中文及英文 API 页面都记录了 feature 的影响。
