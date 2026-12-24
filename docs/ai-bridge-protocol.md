# AI Race Engineer MCP & Command Bridge Protocol

本模组同时提供**本地文件通道**与**内置 MCP（Model Context Protocol）Server**，让 AI 车辆工程师可以读取清洗降采样后的遥测数据，并向 Swofty Launcher 提交经过安全校验的调校/策略变更指令。

---

## 1. MCP Server 接入方式

模组随 Swofty Launcher 自动启动，默认在 `127.0.0.1:20779` 提供 Streamable HTTP MCP 服务；同时同一个可执行文件支持 `--mcp` 参数以 `stdio` 模式运行（零外部依赖，不需要 Python/Node.js）。

插件每次启动或修改设置后，都会在导出目录自动生成可直接复制的 `mcp_config.example.json`。

### 方式 A：Streamable HTTP（推荐，支持 HTTP MCP 的客户端）

```json
{
  "mcpServers": {
    "f1-25-ai-engineer": {
      "url": "http://127.0.0.1:20779/mcp"
    }
  }
}
```

### 方式 B：Stdio（Claude Desktop / Cursor / Antigravity 等）

```json
{
  "mcpServers": {
    "f1-25-ai-engineer": {
      "command": "C:\\Users\\<你的用户名>\\AppData\\Roaming\\swofty\\addons\\tasteroid.ai-engineer-telemetry\\bin\\f1-ai-engineer-helper.exe",
      "args": [
        "--mcp",
        "--api-url", "http://127.0.0.1:20779",
        "--export-dir", "D:\\你的遥测目录"
      ]
    }
  }
}
```

> 当 Swofty Launcher 正在运行时，`--mcp` 会实时代理请求至插件内存态；如果启动器未运行，会自动降级读取 `--export-dir` 下的 `latest/summary.json`、`latest/hotlap.csv` 与 `commands/` 目录。

---

## 2. MCP Tools 与 Resources 一览

### Tools（共 9 个）
1. **`get_telemetry_summary`** (`{ recent_laps?: number }`)
   返回当前赛道环境（含 SC/VSC/红旗累计次数 `num_*_periods`）、`race_position`（含对手 `laps_delta`、`result_status`）、`live_tyres`（实时配方/胎龄/四轮磨损/表温与胎芯温/动态热胎压 `pressure_psi`）、`tyre_sets`（来自 `PacketTyreSetsData` ID 12，仅追踪玩家赛车，含装配索引、按配方汇总的全新/已用备胎 `available_summary` 与各套寿命/单圈差）、`fuel_and_ers`（混油模式、油量/油箱上限、剩余圈数、ERS 百分比/模式/单圈释放与回收/2026 回收上限）、`car_damage`（四轮磨损/损伤/起泡/刹车损伤、六处空力面、DRS/ERS 故障、变速箱与六大 PU 磨损及爆缸/卡死状态）、完整 `CarSetupData`、进站/换胎/调校历史，以及最近 N 圈汇总（含单圈 `fuel_used_kg`、`ers_deployed_mj`、`ers_harvested_total_mj`、`ers_net_energy_mj` 与部署模式占比）。
2. **`get_hotlap_csv`** (`{ lap_number?: number }`)
   返回降采样（默认 5Hz，支持 10Hz / 12m / 15m）单圈轨迹 CSV（末尾含四轮动态热胎压 `tyre_psi_rl,tyre_psi_rr,tyre_psi_fl,tyre_psi_fr`）；不传 `lap_number` 返回当前选定的 `hotlap.csv`。
3. **`list_recorded_laps`** (`{}`)
   返回当前会话所有已完成单圈的摘要列表。
4. **`select_hotlap`** (`{ lap_number: number }`)
   手动指定某圈导出并覆盖 `latest/hotlap.csv`。
5. **`propose_setup_change`** (`{ reason, apply_mode?, car_setup_patch?, pit_strategy_patch? }`)
   提交调校与/或进站策略变更，立即执行范围安全校验、计算与当前车上调校的逐项 Diff、在 Swofty 的 **AI Commands** 标签页高亮展示，并写入 `commands/command_queue.json`。
6. **`execute_mfd_command`** (`{ reason?, target_tyre_compound?, box_this_lap?, next_front_wing_action?, next_front_wing_value?, next_tyre_pressure_psi?, brake_bias_pct?, diff_on_throttle_pct?, diff_off_throttle_pct?, target_fuel_mix?, strategy_prompt_response?, run_game_commands?, radio_reply? }`)
   直接向附加的原生 DLL 下发赛道实时 MFD（刹车平衡/差速器/燃油模式）与下一次进站指令（换胎/前翼/胎压/进站）；当自动策略播报正在进行且未开启 `auto_strategy_allow_mfd_actions` 时会被服务端拒绝。
7. **`get_command_status`** (`{}`)
   查询指令队列状态、逐项 Diff、DLL 执行日志与实时能力（`cars_live` / `fuel_mix` / `setup_queue` / 可用语音指令）。
8. **`get_radio_requests`** (`{ only_pending?: boolean }`)
   拉取车手在 F1 25 游戏内按电台说话（`swofty::voice`）、按 MFD 快捷项或由自动策略触发器（`source: "auto_strategy:*"`，其中车损触发默认经过 5 秒后缘防抖合并）生成的待处理请求；同时返回当前生效的 `engineer_language`、`engineer_style`（`terse`/`technical`/`friendly`/`custom`）、`engineer_custom_style_prompt` 与 `style_instruction`。
9. **`reply_to_radio`** (`{ request_id?, radio_reply, detailed_notes?, car_setup_patch?, pit_strategy_patch?, run_game_command?, run_game_commands? }`)
   直接向 F1 25 车内电台回复口播建议（完整文本用于 Windows SAPI / 云端 TTS 合成 16-bit PCM WAV 播放，SAPI 支持 `tts_rate` 调速；游戏内字幕自动安全裁剪至 ≤ 240 UTF-8 字节），同时可选把调校建议推入 **AI Commands** 队列或触发原生电台命令。当目标为 `auto_strategy:*` 且未开启 `auto_strategy_allow_mfd_actions` 时，服务端强制降级为 `apply_mode: "manual"` 且不执行 MFD/进站动作。

### Resources
- `f1://telemetry/summary` (`application/json`)
- `f1://telemetry/hotlap` (`text/csv`)
- `f1://commands/status` (`application/json`)
- `f1://radio/requests` (`application/json`)

---

## 3. REST & SSE API 端点（`127.0.0.1:20779`）

便于脚本、Antigravity 辅助进程或自定义 Agent 直接访问：
- `GET /api/v1/health`
- `GET /api/v1/events` —— **SSE 实时事件流**（推送 `radio_request`、`radio_reply`、`lap_completed`、`auto_strategy_trigger`、`mfd_action_result`）
- `GET /api/v1/summary`
- `GET /api/v1/hotlap`（支持 `?lap=N`）
- `GET /api/v1/laps`
- `GET /api/v1/commands/status`
- `POST /api/v1/commands`
- `POST /api/v1/agy/reset`
- `GET /api/v1/radio/requests` / `POST /api/v1/radio/ask` / `POST /api/v1/radio/reply`
- `POST /api/v1/radio/heartbeat` / `POST /api/v1/radio/listen` / `POST /api/v1/radio/action_result` / `GET /api/v1/radio/outbound` / `GET /api/v1/radio/clip/<id>`（供 `native/ai_engineer_radio.dll` 调用）

---

## 4. 本地文件指令通道（`commands/pending_setup.json`）

除 MCP 之外，AI 或脚本也可以直接写入 `<export_dir>/commands/pending_setup.json`：

```json
{
  "schema_version": 1,
  "command_id": "ai-silverstone-001",
  "source": "ai-race-engineer",
  "apply_mode": "next_garage_or_pit",
  "reason": "高速弯轻微推头且左前胎芯温偏高，加2格前翼并降0.2 PSI前胎压",
  "car_setup_patch": {
    "front_wing": 30,
    "brake_bias_pct": 56,
    "tyre_pressure_psi": {
      "fl": 22.8,
      "fr": 22.8
    }
  },
  "pit_strategy_patch": {
    "next_tyre_pressure_psi": { "fl": 22.8, "fr": 22.8 },
    "target_ers_deploy_mode": "Medium"
  }
}
```

插件每秒自动检测变更，校验后将状态与逐项 Diff 写入：
- `<export_dir>/commands/command_queue.json`
- `<export_dir>/commands/command_status.json`

---

## 5. Phase 2 引擎内存写入 DLL 桥接契约（预留）

当前版本以零侵入的 **Swofty Launcher Plugin** 形态运行，不注入 `F1_25.exe`，因此不受游戏小版本更新影响且对存档零风险。

若未来希望在**单人离线模式**下自动把 AI 指令写入正在运行的 F1 25 内存，只需在同 Addon 的 `swofty.json` 中增加一个 C++ Native DLL（`operations.native`）：
1. DLL 定期写入 `<export_dir>/commands/engine_bridge_heartbeat.json`（每 5 秒刷新 `updated_at_utc`），插件即可自动将状态切为 `engine_bridge_connected: true`。
2. DLL 轮询 `<export_dir>/commands/command_queue.json` 中状态为 `queued_for_engine_bridge` 的指令：
   - 进站换胎胎压修改可直接调用 Swofty Core SDK 的 `swofty::cars::live::queue_setup_step`；
   - 车库全量调校修改可接入 `Car_Setup_ApplyTuning` Hook；
3. 执行后将指令状态更新为 `applied` 或 `rejected`，AI 侧（MCP / 文件）协议无需任何改动。
