# F1 25 AI Engineer Telemetry (Swofty Launcher Addon)

一个由 **Swofty Launcher** 原生管理的 F1 25（同时兼容 **2025 原版** 与 **2026 Season Pack**，以及 Swofty 自定义赛道 200 号包）遥测导出与 **AI 车辆工程师 MCP 服务** 模组。

自动将 F1 25 原始 60Hz UDP 遥测流清洗、对齐并降采样，导出最适合 AI 车辆工程师分析的 **`summary.json`** 与 **`hotlap.csv`**，同时内置零依赖 **MCP Server（Streamable HTTP + `--mcp` Stdio 双模式）** 与 **AI 调校指令桥接队列**。

---

## 核心特性

- **Swofty Launcher 原生托管**：在 Addons 页面一键安装/启停，随启动器自动后台监听 UDP，侧边栏自带 **AI Engineer** 实时面板（`Live` / `Laps & Hotlap` / `AI Commands` / `Settings`）。不修改 `F1_25.exe`、不影响存档、不随游戏小更新失效。
- **双协议自动兼容**：无缝解析 F1 25（`2025` 格式，22 车）与 2026 Season Pack（`2026` 格式，24 车、量化 `int16` G 值），自动识别 Swofty 自定义赛道名。
- **四类核心遥测全覆盖**：
  1. **环境与当前调校**（进站/换胎/调校变动及天气/安全车变化时自动刷新）：赛道、实时天气、赛道/空气温度、**未来天气预报（`weather_forecast`，含未来分钟偏移、降雨概率 `rain_percentage`、温变趋势及预报准确度）**、安全车/虚拟安全车状态、游戏预测进站窗口，以及完整 `PacketCarSetupData` 整包。
  2. **轮胎与底盘诊断**：四轮表温/胎芯温、刹车温度、`wheelSlipRatio`、`wheelSlipAngle`、`suspensionPosition`、`frontAeroHeight`、`rearAeroHeight`（所有四轮字段显式展开为 `rl/rr/fl/fr`）。
  3. **车手输入与弯道动态**（按 `lapDistance` 对齐，支持闪回自动裁剪）：`speed`、`throttle`、`brake`、`steer`、`gear`、`drs`、`gForceLateral`、`gForceLongitudinal`、单圈时间与分段成绩。
  4. **正赛策略、排名、前后车距与队友差距（v0.3.3 按圈快照 + 电台现算）**：
     - 过终点线自动结算 S1/S2/自动推导 S3、四轮磨损与单圈磨损增量、全帧最高/平均胎芯温、轮胎配方与胎龄、剩余油量/油量圈数、ERS 电量与部署模式，以及每圈排名与车距演化；
     - **低开销排名、前后两位与队友时间差（`race_position`）**：**平时每圈过线才算一次**（圈中 60Hz 帧完全跳过其他 21/23 车解析与排序，仅原位缓存最新 1.3KB 原始包，几乎零开销），**当你通过游戏电台呼叫 AI 工程师（或 AI 主动调用 MCP `get_telemetry_summary`）时立即基于最新一帧现算一次**，兼顾零性能损耗与电台沟通毫秒级精准车距；包含当前名次、与领跑者差距、**前两位（P-1 / P-2）与后两位（P+1 / P+2）**，以及**队友（`teammate`）** 的带符号时间差、车手名、轮胎配方/胎龄、进站状态与罚时。
- **可配置降采样 & 自定义存储目录**：
  - 默认 **5Hz**（约 400–450 行/圈），可在 Settings 中切换 `5hz` / `10hz` / `distance_12m` / `distance_15m`。
  - 支持在 Settings 中通过 **Windows 原生文件夹选择弹窗** 自定义存储路径。
- **游戏内电台直接说话 + MFD 一键呼叫 + 实时 MFD/进站指令执行（v0.2.0 / v0.2.1）**：
  - 随模组附带原生 C++ 引擎插件 `native/ai_engineer_radio.dll`（仅限**单人离线模式**，联机请切回原版 Profile）：
  - **接管原版电台通话键（`swofty::voice`）**：按方向盘/手柄的 F1 25 原生 Talk 键即可直接开口说中/英文提问（原版指令如 `Box this lap` 依然照常生效）；
  - **比赛 MFD 快捷页（`AI ENGINEER`）**：无麦克风时可直接在 MFD 按右键触发 `AI SETUP DIAG` / `AI PIT & WEATHER` / `AI PACE & ERS`；
  - **实时 MFD 与进站策略自动执行（Antigravity CLI / MCP / DeepSeek 通用）**：
    - **赛道实时 MFD**：刹车平衡（`brake_bias_pct`）、开油/收油差速器（`diff_on/off_throttle_pct`）、燃油模式（`target_fuel_mix`），在游戏主线程即时写入生效；
    - **下一次进站设置**：轮胎配方切换（全雨胎 `Wet` / 半雨胎 `Inter` / 软 / 中 / 硬胎）、前翼角度调整（`next_front_wing_action: up/down/balance`）、本圈进站（`Box`）、策略弹窗确认/保持（`confirm/keep`），通过语音指令队列结合 `speech.line.end` 防冲突顺次下发；
    - **下一次进站胎压**：`next_tyre_pressure_psi` 通过 Swofty Core `queue_setup_step` 自动挂入下一次进站换胎队列，并在 **AI Commands** 与 MCP `get_command_status` 中回传逐项执行日志。
  - **工程师语音播回游戏电台（`swofty::radio`）**：AI 回复自动经 Windows SAPI（离线免 Key）或云端 TTS 合成 16-bit PCM WAV 播回游戏电台。
- **三模式自由切换：Antigravity CLI（`agy` 自动唤醒） / DeepSeek API / MCP Only（v0.3.0 新增）**：
  - 在 Swofty 侧边栏 **Settings → AI Race Engineer & Voice Radio** 中可随时切换模式：`Antigravity CLI (agy)` / `Both` / `DeepSeek API` / `MCP Only`；
  - **Antigravity CLI（`agy` 常驻热会话模式，推荐）**：后台常驻运行 `agy --input-format stream-json --output-format stream-json`（Windows 下静默无黑框），车内按电台说话后直接零冷启动唤醒 Antigravity，自动调 MCP 读遥测并改游戏内 MFD/进站设置，同时保留整场比赛上下文；赛后在终端运行页面显示的 `agy --conversation <id>` 即可无缝接管同一场对话继续复盘调车。只需先登录一次 `agy`，执行 `agy mcp add f1-25-ai-engineer http://127.0.0.1:20779/mcp` 并在 `~/.gemini/antigravity-cli/settings.json` 中放行 `mcp(f1-25-ai-engineer/*)` 即可；
  - **DeepSeek / OpenAI 兼容 API**：填入 DeepSeek API Key（支持 `deepseek-chat` / `deepseek-reasoner`），车内喊话后自动带遥测+天气预报+前后车距分析并语音回播，同时直接执行 MFD/进站动作并将车库调校推入 **AI Commands** Diff 队列；
  - **Antigravity / MCP**：提供 **9 个 MCP Tools**（含 `execute_mfd_command`、`get_radio_requests`、`reply_to_radio`、`propose_setup_change`）、4 个 Resources 与 `GET /api/v1/events` SSE 实时事件流，详见 [docs/ai-bridge-protocol.md](docs/ai-bridge-protocol.md)。
  - **多后端 STT**：默认 Windows 原生离线语音识别（免配置），也可切换为 OpenAI 兼容 STT API（如 SiliconFlow `FunAudioLLM/SenseVoiceSmall`、Groq Whisper）或本地 `whisper-cli.exe` 提升中文 F1 术语识别精度。

---

## Windows 安装与使用

### 1. 在 Swofty Launcher 安装 Addon
1. 打开 **Swofty Launcher** → 进入 **Addons** 页面。
2. 安装打包好的 `tasteroid.ai-engineer-telemetry.swoftyaddon` 并在当前**单人离线 Profile** 中开启它。
3. 在左侧边栏打开 **AI Engineer** 页面，确认状态胶囊显示 `LISTENING :20777` 与 `MCP :20779`。

### 2. 在 F1 25 开启原生 UDP 遥测与语音识别
进入 F1 25：
- `Settings` → `Telemetry Settings`：开启 `UDP Telemetry = On`、`UDP Broadcast Mode = Off`、`UDP IP Address = 127.0.0.1`、`UDP Port = 20777`、`UDP Send Rate = 60Hz`、`UDP Format = 2025`（或 `2026`）。
- 如需按方向盘电台键直接说话，确保游戏内语音识别（Speech Recognition）处于开启状态；在游戏主菜单 `ADDON SETTINGS` 中也可随时开关语音接管或电台播报。

### 3. 自定义导出目录、采样率、DeepSeek API 与语音后端
在 Swofty 侧边栏 **AI Engineer → Settings**：
- 点击 **Choose Folder…** 弹出 Windows 目录选择框即可更改存储根目录；
- **Hotlap Sampling Rate** 默认 `5 Hz`，可随时切换为 `10 Hz`、`Every 12 m` 或 `Every 15 m`；
- 在 **AI Race Engineer & Voice Radio** 卡片中配置模式（`Both` / `DeepSeek API` / `MCP Only`）、DeepSeek API Key 以及 STT/TTS 后端。

### 4. 在车内测试或连接 Antigravity
- **Swofty 面板快捷测试**：进入 **Radio & AI** 标签页，直接在文本框发一句测试呼叫，无需进游戏即可验证 DeepSeek 回复或 Antigravity MCP 拉取。
- **Antigravity MCP 直连**：打开导出目录自动生成的 `mcp_config.example.json`，将 `streamable_http_example`（`http://127.0.0.1:20779/mcp`）或 `stdio_example` 复制进 MCP 配置即可。

---

## 自行编译与打包

```bash
# 运行全部单元测试与端到端集成测试
cargo test

# 交叉编译 Windows (.exe) + Linux 并生成 .swoftyaddon 安装包
./scripts/package.sh
```
产物位于 `dist/tasteroid.ai-engineer-telemetry.swoftyaddon`。
