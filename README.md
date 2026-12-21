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
  4. **正赛策略与损耗**（过终点线自动结算）：S1/S2/自动推导 S3、四轮磨损与单圈磨损增量、全帧最高/平均胎芯温、轮胎配方与胎龄、剩余油量/油量圈数、ERS 电量与部署模式。
- **可配置降采样 & 自定义存储目录**：
  - 默认 **5Hz**（约 400–450 行/圈），可在 Settings 中切换 `5hz` / `10hz` / `distance_12m` / `distance_15m`。
  - 支持在 Settings 中通过 **Windows 原生文件夹选择弹窗** 自定义存储路径。
- **文件 + MCP 双通道接入 AI**：
  - **本地文件**：固定刷新 `<导出目录>/latest/summary.json` 与 `latest/hotlap.csv`（同时归档至 `sessions/`），并监听 `commands/pending_setup.json`。
  - **内置 MCP Server**：提供 `http://127.0.0.1:20779/mcp`（Streamable HTTP）与 `f1-ai-engineer-helper.exe --mcp`（Stdio）两种传输方式，支持 6 个 AI 工程工具与 3 个资源，详见 [docs/ai-bridge-protocol.md](docs/ai-bridge-protocol.md)。

---

## Windows 安装与使用

### 1. 在 Swofty Launcher 安装 Addon
1. 打开 **Swofty Launcher** → 进入 **Addons** 页面。
2. 安装打包好的 `tasteroid.ai-engineer-telemetry.swoftyaddon`（或直接安装包含 `swofty.json` 与 `bin/` 的目录），并在当前 Profile 中开启它。
3. 在左侧边栏打开 **AI Engineer** 页面，确认状态胶囊显示 `LISTENING :20777` 与 `MCP :20779`。

### 2. 在 F1 25 开启原生 UDP 遥测
进入 F1 25：`Settings` → `Telemetry Settings`：
- **UDP Telemetry**: `On`
- **UDP Broadcast Mode**: `Off`
- **UDP IP Address**: `127.0.0.1`
- **UDP Port**: `20777`（如与 SimHub 冲突，可在 Swofty 的 Settings 中改端口或填写 `UDP Forward Target` 转发给 SimHub）
- **UDP Send Rate**: `60Hz`（或 `20Hz`）
- **UDP Format**: `2025`（或 2026 Season Pack 的 `2026`）

### 3. 自定义导出目录与采样率
在 Swofty 侧边栏 **AI Engineer → Settings**：
- 点击 **Choose Folder…** 弹出 Windows 目录选择框即可更改存储根目录；
- **Hotlap Sampling Rate** 默认 `5 Hz`，可随时切换为 `10 Hz`、`Every 12 m` 或 `Every 15 m`。

### 4. 连接你的 AI 车辆工程师
- **方式一（直接传文件）**：在侧边栏点击 **Open Folder**，把 `latest/summary.json` 和 `latest/hotlap.csv` 发给 AI。
- **方式二（MCP 直连）**：打开导出目录自动生成的 `mcp_config.example.json`，将 `streamable_http_example` 或 `stdio_example` 复制进你的 MCP 客户端（Claude Desktop / Cursor / Antigravity 等）即可让 AI 自主读取遥测并调用 `propose_setup_change` 推送调校 Diff 至 **AI Commands** 标签页。

---

## 自行编译与打包

```bash
# 运行全部单元测试与端到端集成测试
cargo test

# 交叉编译 Windows (.exe) + Linux 并生成 .swoftyaddon 安装包
./scripts/package.sh
```
产物位于 `dist/tasteroid.ai-engineer-telemetry.swoftyaddon`。
