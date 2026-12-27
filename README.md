# F1 25 AI Engineer Telemetry (Swofty Launcher Addon)

一个由 **Swofty Launcher** 原生管理的 F1 25（同时兼容 **2025 原版** 与 **2026 Season Pack**，以及 Swofty 自定义赛道 200 号包）遥测导出与 **AI 车辆工程师 MCP 服务** 模组。

自动将 F1 25 原始 60Hz UDP 遥测流清洗、对齐并降采样，导出最适合 AI 车辆工程师分析的 **`summary.json`** 与 **`hotlap.csv`**，同时内置零依赖 **MCP Server（Streamable HTTP + `--mcp` Stdio 双模式）** 与 **AI 调校指令桥接队列**。

---

## 核心特性

- **Swofty Launcher 原生托管**：在 Addons 页面一键安装/启停，随启动器自动后台监听 UDP，侧边栏自带 **AI Engineer** 实时面板（`Live` / `Laps & Hotlap` / `AI Commands` / `Settings`）。不修改 `F1_25.exe`、不影响存档、不随游戏小更新失效。
- **双协议自动兼容**：无缝解析 F1 25（`2025` 格式，22 车）与 2026 Season Pack（`2026` 格式，24 车、量化 `int16` G 值），自动识别 Swofty 自定义赛道名。
- **四类核心遥测全覆盖**：
  1. **环境与当前调校**（进站/换胎/调校变动及天气/安全车变化时自动刷新）：赛道、实时天气、赛道/空气温度、**未来天气预报（`weather_forecast`，含未来分钟偏移、降雨概率 `rain_percentage`、温变趋势及预报准确度）**、安全车/虚拟安全车状态、游戏预测进站窗口，以及完整 `PacketCarSetupData` 整包。
  2. **轮胎与底盘诊断**：四轮表温/胎芯温、**实时动态热胎压（`pressure_psi` / `hotlap.csv` 中的 `tyre_psi_rl/rr/fl/fr`，兼容 2025 与 2026 不同字节偏移）**、刹车温度、`wheelSlipRatio`、`wheelSlipAngle`、`suspensionPosition`、`frontAeroHeight`、`rearAeroHeight`（所有四轮字段显式展开为 `rl/rr/fl/fr`）。
  3. **车手输入与弯道动态**（按 `lapDistance` 对齐，支持闪回自动裁剪）：`speed`、`throttle`、`brake`、`steer`、`gear`、`drs`、`gForceLateral`、`gForceLongitudinal`、单圈时间与分段成绩。
  4. **正赛策略、实时轮胎快照与可用胎套、车损与动力单元耐久、燃油/ERS、排名与自动策略播报（v0.3.3 / v0.4.0+）**：
     - 过终点线自动结算 S1/S2/自动推导 S3、四轮磨损与单圈磨损增量、全帧最高/平均胎芯温、轮胎配方与胎龄、**单圈耗油量 `fuel_used_kg` 与燃油模式 `fuel_mix`**、**ERS 单圈释放/MGU-K与MGU-H回收/净能耗（`+` 充 `-` 放）与四种部署模式时长占比**，以及每圈排名与车距演化；
     - **实时 `live_tyres` 顶层快照**：第 1 圈未完赛前即可直接获取当前配方（含 C6）、胎龄、四轮磨损、表温/胎芯温与动态热胎压；
     - **可用轮胎套数 `tyre_sets`（`PacketTyreSetsData`，ID 12）**：仅追踪玩家赛车（过滤其他车辆轮询包），导出当前装配胎索引、按配方汇总的全新/已用备胎数量与寿命（`available_summary`），以及各套胎的磨损、预期寿命与相对当前套单圈差（`lap_delta_ms`）；
     - **完整 46B `PacketCarDamageData` 车损与动力单元耐久（`car_damage`）**：六处空力面（左/右前翼、尾翼、底板、扩散器、侧箱）、四轮损伤/起泡/刹车损伤、DRS/ERS 故障标志、变速箱与发动机损伤、六大动力单元部件磨损（`MGU-H`/`ES`/`CE`/`ICE`/`MGU-K`/`TC` 严格匹配官方字节序）及爆缸/卡死状态；
     - **实时 `fuel_and_ers` 顶层快照**：兼容 F1 25（55B）与 2026（59B，含 `ers_harvest_limit_per_lap_mj` 与 `Boost` 模式命名）；
     - **SC/VSC/红旗累计次数与 `PacketEventData`（ID 3）事件支持**：解析 `RDFL`、`SCAR`、`FLBK`（闪回时自动重置单圈燃油/ERS 累计器）；
     - **低开销排名、前后两位与队友时间差（`race_position`）**：**平时每圈过线才算一次**（圈中 60Hz 帧跳过其他 21/23 车解析与排序），**当你呼叫 AI 工程师、自动策略触发或 MCP 主动调用 `get_telemetry_summary` 时立即现算**；含 `laps_delta`、`result_status`（套圈/退赛识别）、有效活跃车数过滤、前两位（P-1 / P-2）、后两位（P+1 / P+2）与队友（`teammate`）。
- **自动正赛策略播报（v0.4.0+）**：
  - 仅在正赛 / 冲刺赛（`session_type_id` 15..=17）启用，自动跳过暖胎圈、暂停、观战与已完赛/退赛状态；
  - 五类触发器：**每 N 圈定期播报**（默认 10 圈，应急后 30s 静默防抖）、**安全车 / 虚拟安全车**（双通道去重 + VSC→Full SC 升级 + 吸收挂起车损）、**红旗**（提示免费换胎与修前翼 + 吸收挂起车损）、**新增车损/系统故障/爆缸卡死**（**默认 5 秒后缘防抖合并** `auto_strategy_damage_debounce_s`，等待期间有新损伤自动重置计时并合并全部损伤，到期现算最新遥测触发单次播报；含 3× 防抖防饥饿上限、闪回/修好取消、爆缸卡死立即播报、15s 后置间隔）、**最后 N 圈冲刺/防守**（单次触发）；
  - 默认 **仅口播建议（`auto_strategy_allow_mfd_actions = false`）**，在服务端强制拦截 `reply_to_radio` / `execute_mfd_command` 避免自动误触发进站或改车。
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
  - **工程师语音播回游戏电台（`swofty::radio`）与风格/音色/语速自定义**：AI 回复自动经 Windows 本地离线语音（支持经典 **SAPI** 与 Windows 10/11 原生 **OneCore** 音色自动探测与下拉选择，如 `Microsoft Kangkang` 男声、`Huihui`、`Yaoyao` 等，并支持**可调语速 `tts_rate`**）或云端 TTS 合成 16-bit PCM WAV 播回游戏电台；支持 **干练（`terse`）/ 技术（`technical`）/ 亲和（`friendly`）/ 自定义人设（`custom`）** 风格及补充提示词（TTS 播报完整内容，游戏内字幕自动安全截断至 240 UTF-8 字节）。
- **按模式分栏设置 + 一键验证与模型下拉选择（v0.3.0 / v0.4.3）**：
  - 在 Swofty 侧边栏 **Settings → AI Race Engineer — Mode, Language & Reply Style** 选择接入模式（`Antigravity CLI (agy)` / `DeepSeek API` / `MCP Only` / `Both`）保存后，下方仅展示该模式及所选 STT/TTS 后端对应的专属卡片，不再混排；
  - **多 CLI Agent 模式（支持 `Antigravity CLI` / `Claude Code` / `OpenAI Codex CLI` / `Gemini CLI`）**：提供 **Detect CLI & Fetch Models** 一键探测本机路径与模型，以及 **Auto-Register MCP & Permissions** 一键注册本机 MCP 并安全合并最小作用域权限；支持赛中跨轮会话续接与赛后恢复命令复盘。需要接入其他自定义 CLI？可直接将 **[CLI Agent 适配指南（docs/cli-adapter-guide.md）](docs/cli-adapter-guide.md)** 交给 AI 助手按规范自动完成适配；
  - **DeepSeek / OpenAI 兼容 API 模式**：填入 Base URL 与 API Key 后点击 **Verify API & Fetch Models**，自动调用 `GET /models` 验证连通性与鉴权并将返回模型渲染为**下拉选择框**；支持原生多模态音频直传（跳过 STT）；
  - **Antigravity / MCP**：提供 **9 个 MCP Tools**（含 `execute_mfd_command`、`get_radio_requests`、`reply_to_radio`、`propose_setup_change`）、4 个 Resources 与 `GET /api/v1/events` SSE 实时事件流（含 `auto_strategy_trigger`），详见 [docs/ai-bridge-protocol.md](docs/ai-bridge-protocol.md)。
  - **多后端 STT**：默认 Windows 原生离线语音识别（免配置），也可切换为 OpenAI 兼容 STT API（如 SiliconFlow `FunAudioLLM/SenseVoiceSmall`、Groq Whisper）、本地 `whisper-cli.exe` 或 API 模式原生多模态音频直传。

---

## Windows 安装与使用

### 1. 在 Swofty Launcher 安装 Addon
1. 打开 **Swofty Launcher** → 进入 **Addons** 页面。
2. 安装打包好的 `tasteroid.ai-engineer-telemetry.swoftyaddon` 并在当前**单人离线 Profile** 中开启它。
3. 在左侧边栏打开 **AI Engineer** 页面，确认状态胶囊显示 `LISTENING :20777` 与 `MCP :20779`。

### 2. 在 F1 25 开启原生 UDP 遥测与语音识别
进入 F1 25：
- `Settings` → `Telemetry Settings`：开启 `UDP Telemetry = On`、`UDP Broadcast Mode = Off`、`UDP IP Address = 127.0.0.1`、`UDP Port = 20777`、`UDP Send Rate = 60Hz`、`UDP Format = 2025`（或 `2026`）。
- 如需按方向盘电台键直接说话，确保游戏内语音识别（Speech Recognition）处于开启状态；在游戏主菜单 `ADDON SETTINGS` 中也可随时开关语音接管、电台播报或静音原版工程师。

### 3. 自定义导出目录、采样率、DeepSeek API 与语音后端
在 Swofty 侧边栏 **AI Engineer → Settings**：
- 点击 **Choose Folder…** 弹出 Windows 目录选择框即可更改存储根目录；
- **Hotlap Sampling Rate** 默认 `5 Hz`，可随时切换为 `10 Hz`、`Every 12 m` 或 `Every 15 m`；
- 在 **AI Race Engineer — Mode, Language & Reply Style** 卡片中选择模式（`CLI Agent` / `DeepSeek & OpenAI API` / `MCP Only` / `Both`），并在下方配置对应后端与 STT/TTS。

### 4. 在车内测试或连接 Antigravity / 其他 CLI
- **Swofty 面板快捷测试**：进入 **Radio & AI** 标签页，可点击 **Test Mic & STT (3s)** 免开游戏测麦，或直接在文本框发一句测试呼叫验证回复链路。
- **MCP 配置**：CLI 模式可直接点 **Auto-Register MCP & Permissions** 一键配置；也可以打开导出目录自动生成的 `mcp_config.example.json`，将 `streamable_http_example`（`http://127.0.0.1:20779/mcp`）或 `stdio_example` 复制进 MCP 配置。

---

## 文档与二次开发

- **AI 桥接与 MCP 协议文档**：[docs/ai-bridge-protocol.md](docs/ai-bridge-protocol.md)
- **自定义 CLI Agent 适配指南（可直接交给 AI 按指南新增 CLI 支持）**：[docs/cli-adapter-guide.md](docs/cli-adapter-guide.md)

## 自行编译与打包

```bash
# 运行全部单元测试与端到端集成测试
cargo test

# 交叉编译 Windows (.exe) + Linux 并生成 .swoftyaddon 安装包
./scripts/package.sh
```
产物位于 `dist/tasteroid.ai-engineer-telemetry.swoftyaddon`。
