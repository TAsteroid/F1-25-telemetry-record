# CLI Agent 适配指南（AI / 开发者通用）

> **这份文档的用途**：本模组内置了统一的 **多 CLI Agent 桥接框架**（当前已内置支持 `Antigravity CLI (agy)`、`Claude Code CLI (claude)`、`OpenAI Codex CLI (codex)`、`Gemini CLI (gemini)`）。  
> 如果你想接入其他支持 **MCP（Streamable HTTP）** 与 **无头（headless / non-interactive）调用** 的 AI CLI（例如 OpenCode、Qwen Code、Goose、Cursor CLI、GitHub Copilot CLI 等），**可以直接把本文件和仓库一起交给任意 AI 编程助手**，让它严格按本文档完成适配并通过全部自动化测试。

---

## 0. 直接丢给 AI 的开箱即用提示词模板

将下面这段话复制给你的 AI 助手（把 `<>` 里的内容替换成你要适配的 CLI）：

```text
请先完整阅读本仓库的 docs/cli-adapter-guide.md，然后严格按照其中的架构约定、逐文件修改清单、强制约束和验收命令，为本仓库新增对 <目标 CLI 名称，如 OpenCode CLI (`opencode`)> 的 CLI Agent 适配。

目标 CLI 参考信息（如有不确定的请先查官方文档或运行 `<cli> --help` 验证，不要凭空编造参数）：
- 可执行文件名：<如 opencode>
- 无头非交互调用命令与 JSON 输出参数：<如 opencode run --format json>
- 跨轮会话续接参数：<如 --session <id> 或 --resume <id>>
- Streamable HTTP MCP 配置文件路径与格式：<如 ~/.config/opencode/opencode.json>
- 最小作用域 MCP 工具放行方式：<如权限字段 / CLI 参数 / trust 标志>

完成后请运行 docs/cli-adapter-guide.md 中列出的全部 fmt / clippy / test 命令确认全部通过，并总结修改的文件与测试结果。
```

---

## 1. 适配前必须确认的 7 项信息（AI 执行前必查）

在改代码之前，先通过目标 CLI 的官方文档或本机 `<cli> --help` / `<cli> mcp --help` 确认以下 7 项事实（**严禁猜测不存在的 CLI 参数**）：

| # | 确认项 | 示例（以 Claude Code 为例） | 说明 |
| --- | --- | --- | --- |
| 1 | **可执行文件名 & 常见安装路径** | `claude` / `claude.exe` / `claude.cmd`；`%APPDATA%\npm\`、`%USERPROFILE%\.local\bin\`、`~/.local/bin/` | Windows 用户常通过 npm、scoop、官方安装器或 cargo 安装 |
| 2 | **版本探测命令** | `claude --version` | 用于 UI 的 **Detect CLI & Fetch Models** 按钮验证可执行性 |
| 3 | **无头非交互单轮调用方式** | `claude -p --output-format json`（Prompt 从 `stdin` 读取） | **强烈优先走 `stdin` 传 Prompt**，避免 Windows 命令行长度限制与中文转义问题 |
| 4 | **结构化输出格式（JSON / JSONL）** | 单行 JSON：`{"type":"result","is_error":false,"session_id":"...","result":"..."}` | 需要从中提取 `conversation_id`（会话 ID）和 `response_text`（文本回复，供未调用 `reply_to_radio` 时的降级播报） |
| 5 | **跨轮次会话续接参数** | 传 `--resume <session_id>`；赛后复盘命令 `claude --resume <id>` | 保证一整场 F1 比赛共用同一个上下文会话 |
| 6 | **Streamable HTTP MCP 配置方式** | CLI 命令 `claude mcp add --transport http --scope user <name> <url>` + 配置文件 `~/.claude.json` | 模组本地 MCP 地址固定为 `http://127.0.0.1:<mcp_http_port>/mcp`（默认 `20779`） |
| 7 | **最小作用域 MCP 工具免确认授权** | `~/.claude/settings.json` 中 `permissions.allow` 写入 `mcp__<server_name>__*`；CLI 参数 `--allowedTools`；全放行开关 `--dangerously-skip-permissions` | 赛中无人值守调用 MCP 时不能卡在交互式审批弹窗，且默认只放行本模组 MCP 工具 |

> **如果目标 CLI 不支持 Streamable HTTP MCP，只支持 Stdio MCP**：本模组也内置 `--mcp` Stdio 模式（见 `src/exporter.rs` 的 `stdio_example`），可把该 CLI 的 MCP 配置段指向当前二进制的 `["--mcp", "--api-url", "http://127.0.0.1:<port>", "--export-dir", "<dir>"]`。

---

## 2. 架构总览：为什么只需改动 3 个核心源码文件

本仓库的 CLI 适配层是数据驱动的：

- **UI 自动渲染（通常无需改动 `src/swofty_ui.rs`）**：Settings 页的 CLI 下拉选择框直接遍历 `CliProvider::ALL`，自动生成选项、自动切换默认可执行文件名、自动展示 `mcp_config_hint()`、自动驱动 **Detect CLI & Fetch Models** 与 **Auto-Register MCP & Permissions** 按钮，赛后也会自动显示 `resume_command_hint()`。
- **共享全部 9 个 MCP 工具与电台/MFD/自动策略链路**：新增的 CLI 自动拥有全部 9 个 MCP 工具（`get_telemetry_summary`、`get_hotlap_csv`、`list_recorded_laps`、`select_hotlap`、`propose_setup_change`、`execute_mfd_command`、`get_command_status`、`get_radio_requests`、`reply_to_radio`）。
- **降级自动电台播报**：如果某次调用里 CLI 没有主动调用 `reply_to_radio` 而只是在 stdout 返回了纯文本，[`src/agy_cli.rs`](../src/agy_cli.rs) 的工作线程会自动把 `response_text` 经 `submit_external_radio_reply()` 合成 TTS 播回 F1 25 车队电台。
- **两种运行模式**：
  - `CliProvider::Antigravity` 使用常驻 `stream-json` 双向管道进程；
  - **所有其他 CLI（Claude Code / Codex / Gemini CLI 及你新增的 CLI）** 默认统一走 `execute_headless_cli_turn()`（每轮无头启动 + 通过 `headless_session_id` 自动续接同一场赛事的上下文，无需改动主工作循环，除非目标 CLI 也像 `agy` 一样必须常驻进程）。

因此，新增一个 CLI 只需要修改以下 **4 个文件**：
1. [`src/config.rs`](../src/config.rs) — 注册枚举变体与元数据
2. [`src/agy_cli.rs`](../src/agy_cli.rs) — 路径探测、模型列表、无头调用、输出解析、MCP 状态检查与一键注册
3. [`src/exporter.rs`](../src/exporter.rs) — 在 `mcp_config.example.json` 中补充该 CLI 的手动配置示例
4. [`tests/integration_tests.rs`](../tests/integration_tests.rs) — 补充解析器、非破坏性 MCP 注册合并、Mock CLI 双轮会话续接测试

---

## 3. 逐文件修改清单（Step-by-Step）

### Step 1：[`src/config.rs`](../src/config.rs) — 扩展 `CliProvider`

在 `pub enum CliProvider` 中添加新变体（使用 `snake_case` 序列化），并更新 `impl CliProvider` 中的 **全部 8 处**（Rust 编译器会强制穷举检查）：

1. `pub enum CliProvider`：新增变体，例如 `MyCli`。
2. `pub const ALL: [CliProvider; N]`：**记得同步更新数组长度 `N`**，将 `Self::MyCli` 加入数组。
3. `as_str(&self)`：返回稳定的 `snake_case` 字符串（如 `"my_cli"`），须与 `#[serde(rename_all = "snake_case")]` 一致。
4. `label(&self)`：返回 Settings 下拉框显示名（如 `"My CLI (mycli)"`）。
5. `responder_tag(&self)`：返回电台历史记录里的回复者标签（如 `"my-cli"`）。
6. `default_executable(&self)`：返回默认命令名（如 `"mycli"`）。
7. `resume_command_hint(&self, session_id: &str)`：返回赛后手动接管对话的终端命令（如 `format!("mycli --resume {session_id}")`）。
8. `mcp_config_hint(&self)`：返回用户配置文件路径提示（如 `"~/.config/mycli/settings.json"`），用于在 UI 提示用户一键注册会修改哪些文件。
9. `from_str_opt(s: &str)`：映射 `"my_cli" => Some(Self::MyCli)`。

---

### Step 2：[`src/agy_cli.rs`](../src/agy_cli.rs) — 实现 7 处适配器逻辑

在 [`src/agy_cli.rs`](../src/agy_cli.rs) 中搜索 `CliProvider::` 即可定位所有需要补分支的位置，共 7 处：

#### 2.1 无头调用参数构造：`execute_headless_cli_turn()`
在 `match spec.provider` 中新增分支，参考现有实现组装 `cmd` 参数：
- 传入非交互模式与结构化输出标志（JSON / JSONL）。
- 若 `let Some(sid) = session_id`，追加会话续接参数（如 `--resume sid`）。
- 若 `!spec.model.is_empty()`，追加模型参数（如 `--model &spec.model`）。
- 若目标 CLI 支持推理强度且 `!spec.effort.is_empty()`，追加对应参数（不支持则忽略，不要传非法 flag）。
- 权限策略：
  - 当 `spec.skip_permissions == true` 时传目标 CLI 的全放行参数（如有）；
  - 否则优先传最小作用域工具放行参数（仅放行 `spec.mcp_server_name` 对应的 MCP 工具），或在配置文件中放行。
- **Prompt 传递**：统一复用 `spawn_with_stdin_timeout(cmd, prompt, turn_timeout, spec.provider.label())`（它会自动设置 Windows `CREATE_NO_WINDOW` 防黑框、通过 `stdin` 写入 Prompt、并在超时后杀掉子进程防止卡死）。
  - *注意*：如果目标 CLI 不支持从 `stdin` 读 Prompt、只能通过 `-p <prompt>` 传参，请单独确认最大长度或改用临时文件/参数传递，但务必保留 `CREATE_NO_WINDOW` 与超时回收机制。

#### 2.2 输出解析函数：`parse_<my_cli>_output(stdout: &str) -> Result<AgyTurnResult, String>`
在 `execute_headless_cli_turn()` 的输出解析 `match spec.provider` 中接入新的解析函数，并导出为 `pub fn` 以便集成测试直接单元测试：
- 参考 `parse_claude_json_output`（单 JSON 对象）、`parse_codex_jsonl_output`（多行 JSONL 事件流）、`parse_gemini_json_output`（JSON 对象，容忍前置日志行）。
- 必须处理：
  - 提取 `conversation_id: Option<String>`（会话/线程 ID，用于下一轮 `--resume`）；
  - 提取 `response_text: String`（最终助手回复文本）；
  - 识别 CLI 返回的 `is_error` / `error` 对象并返回 `Err(message)`；
  - 容忍 CLI 在 JSON 前后打印的普通诊断日志行（扫描有效 JSON 行/尾部 JSON 块，不要直接因为首行有 warning 就解析失败）。

#### 2.3 本地可执行文件探测：`detect_cli_binary()`
在 `match provider` 中新增分支：
- `#[cfg(windows)]`：`names` 包含 `["<exe>.exe", "<exe>.cmd", "<exe>.bat", "<exe>"]`；`extras` 覆盖 `%APPDATA%\npm\`、`%LOCALAPPDATA%\Programs\`、`%USERPROFILE%\.local\bin\`、`%USERPROFILE%\.cargo\bin\` 等该 CLI 常见安装路径。
- `#[cfg(not(windows))]`：`names` 为 `["<exe>"]`；`extras` 覆盖 `$HOME/.local/bin/`、`/usr/local/bin/`、`/opt/homebrew/bin/` 等路径。

#### 2.4 模型预设列表：`curated_cli_models()` 与 `probe_cli_and_models()`
- 如果目标 CLI **支持动态列出模型命令**（如 `agy models`）：在 `probe_cli_and_models()` 中运行该命令（**必须加 `#[cfg(windows)] cmd.creation_flags(0x0800_0000);` 与 `Stdio::null()`**）并解析输出，失败时可回退或返回清晰报错。
- 如果目标 CLI **没有列出模型子命令**（如 Claude Code / Codex / Gemini CLI）：在 `curated_cli_models()` 中返回 3–4 个按**低延迟（赛中电台优先）→ 均衡 → 深度分析**排序的常用模型 ID，并在 `probe_cli_and_models()` 中复用 `curated_cli_models(provider)`。
  - 注意：UI 中永远会自动保留 `CLI Default` 空选项，允许用户使用 CLI 自身默认模型，也允许通过配置使用自定义模型名。

#### 2.5 MCP 状态检测：`check_cli_mcp_status_in_home()`
在 `match provider` 中新增分支，读取 `home_dir` 下的目标 CLI 配置文件（**绝对不要硬编码真实 `~/` 路径，必须基于参数 `home_dir: &Path`**，这样才能通过临时目录隔离测试）：
- 将检查的配置文件路径 push 进 `config_files`；
- 解析已注册的 `server_name` 对应 URL 写入 `registered_url`（JSON 可复用 `read_json_object_or_empty` + `extract_mcp_url_from_entry`）；
- 检查是否已配置最小作用域免确认权限，写入 `permissions_allowed`（若该 CLI 无独立权限配置，仅在 `registered_url.is_some()` 时置为 `true`）。

#### 2.6 一键注册 MCP 命令：`try_run_cli_mcp_add()`
在 `match provider` 中新增分支，调用该 CLI 官方的 `mcp add` 子命令（如无 `mcp add` 子命令，直接返回 `Ok(())` 跳过 Step 1，由 Step 2 配置文件合并完成注册）。  
*注意*：`try_run_cli_mcp_add` 已经内置 `CREATE_NO_WINDOW` 和 `Stdio::null()`。

#### 2.7 非破坏性配置文件 & 权限合并：`register_cli_mcp_and_permissions_in_home()`
在 `match provider` 中新增分支：
- **核心原则：非破坏性局部合并 + 原子写入**。
  - JSON 文件：使用 `read_json_object_or_empty(&path)?`，只更新 `mcpServers[srv]`（或目标 CLI 对应的键）及对应的最小作用域权限条目（可复用 `ensure_permission_rule`），再用 `write_json_object_atomic(&path, &obj)?` 写入；**绝对不能丢失用户已有的 `theme`、其他 `mcpServers` 或其他 `permissions.allow` 规则**。
  - TOML / YAML 文件：参考 `upsert_codex_toml_mcp_server`，只精确更新/追加目标 `[mcp_servers.<name>]` 段，完整保留文件其余内容与注释。
  - **幂等性**：连续执行两次注册不能产生重复配置段或重复权限项；端口变化（如从 `20779` 改为 `20888`）后再次执行能正确更新 URL。

---

### Step 3：[`src/exporter.rs`](../src/exporter.rs) — 补充手动配置示例

在 `write_mcp_config_example()` 生成的 JSON 中增加 `"<my_cli>_cli_setup"` 字段，列出：
- `step_1_register_mcp_http`（或 stdio 配置）；
- 配置文件路径与最小作用域权限说明。

这样即使用户不想点一键注册，打开导出目录下的 `mcp_config.example.json` 也能直接复制配置。

---

### Step 4：[`tests/integration_tests.rs`](../tests/integration_tests.rs) — 补齐 4 类回归测试

1. **自动覆盖的既有测试（只需确认通过）**：
   - `conditional_settings_ui_cli_api_verification_and_local_tts_voices` 会自动遍历 `CliProvider::ALL`，验证全量 UI 渲染与 Swofty 44 图标白名单。
   - `test_cli_auto_register_mcp_and_permissions_all_providers` 会自动遍历 `CliProvider::ALL`，验证 `check_cli_mcp_status_in_home` 与 `register_cli_mcp_and_permissions_in_home` 的初次注册、幂等性、端口变更更新。
2. **在 `test_cli_auto_register_mcp_and_permissions_all_providers` 中补充非破坏性断言**：
   - 预先在 `fake_home` 下写入包含无关用户配置（如 `theme`、其他 `mcpServers`、其他权限项）的目标 CLI 配置文件；
   - 在遍历循环后，断言这些无关字段全部完好无损。
3. **在 `test_multi_cli_parsers_and_headless_bridge_session_resume` 中补充新解析器测试**：
   - 覆盖正常 JSON/JSONL 输出（正确提取 `conversation_id` 与 `response_text`）、错误响应（返回 `Err`）及带前置日志噪音的输出。
4. **（推荐）Mock CLI 端到端双轮会话续接测试**（`#[cfg(unix)]`）：
   - 参考同测试里的 `mock_claude.sh`，用临时 shell 脚本记录入参并返回带 `session_id` 的 JSON，调用 `AgyCliBridge::send_turn` 连续跑 2 轮，断言：
     - 第 1 轮参数正确且不带续接标志；
     - 第 2 轮自动携带第 1 轮返回的 `session_id`；
     - `agy_status.turns_completed == 2` 且 `responder == provider.responder_tag()`。

---

## 4. 强制约束与常见踩坑（AI 必须严格遵守）

1. **Windows 静默无黑框**：任何新 `Command::new(...)` 在 Windows 下都必须设置：
   ```rust
   #[cfg(windows)]
   {
       use std::os::windows::process::CommandExt;
       cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
   }
   ```
   并将不需要交互的 `stdin` 设为 `Stdio::null()`（或由 `spawn_with_stdin_timeout` 接管），否则游戏全屏驾驶时会弹出 CMD 窗口导致失焦切屏。
2. **严格保持 9 个 MCP 工具不变**：不要增删 `src/mcp.rs` 中的工具数量（集成测试会校验）。
3. **不新增第三方 Cargo 依赖**：保持 `Cargo.toml` 极简（仅 `chrono` / `serde` / `serde_json` / `ureq`），JSON 用 `serde_json`，TOML/文本配置用简单可靠的定点字符串/行处理。
4. **不要破坏已有用户配置文件**：绝不能直接整文件覆盖 `~/.claude.json`、`~/.gemini/settings.json`、`~/.codex/config.toml` 等用户配置文件；必须是先读再局部 merge 后原子写入。
5. **不硬编码代理注入**：遵循系统环境，不要擅自向子进程注入代理环境变量。
6. **Swofty UI 图标白名单**：若修改 `src/swofty_ui.rs`，只能使用 Swofty 支持的 44 个图标名（`tests/integration_tests.rs` 有全量检查）。
7. **不要修改 `handoff.md` / `todo.md` 以外的无关文档，且保持 `.gitignore` 规则不变**。
8. **Rust 2024 / Clippy 零警告**：代码必须通过 Linux 与 Windows 交叉目标的双重 `clippy -D warnings`（例如注意 `#[cfg(windows)]` 分支里不能出现未使用的变量或死代码）。

---

## 5. 验收检查清单（Definition of Done）

完成修改后，在仓库根目录依次执行以下命令，**必须全部 exit code 0**：

```bash
# 1. 代码格式检查
cargo fmt --check

# 2. Linux 全目标零警告 Lint
cargo clippy --all-targets -- -D warnings

# 3. Windows 交叉目标零警告 Lint（需已安装 rustup target add x86_64-pc-windows-gnu）
cargo clippy --target x86_64-pc-windows-gnu -- -D warnings

# 4. 全量单元与集成测试
cargo test
```

如果准备提交 PR 或打包测试版 `.swoftyaddon`：
- 本地打包验证（Linux + `mingw-w64`）：`./scripts/package.sh`
- 若需同步发版，记得同时更新 4 处版本号：`Cargo.toml`、`swofty.json`、`native/src/ai_engineer_radio.cpp`、`.github/workflows/release.yml`（再运行一次 `cargo test` 刷新 `Cargo.lock`）。
