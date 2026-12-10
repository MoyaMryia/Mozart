# web：控制台与 HTTP API

状态：v1 首批 HTTP/SSE 接口已实现，完整命令面和设备验收待完成。最后更新：2026-12-10。

适配器作为独立进程连接 daemon 控制 socket；本机入口仍包括
`mozart-ctl`，见 [SPEC-04](SPEC-04-daemon.md#本机程序集成)。
待办标记沿用 [SPEC.md](SPEC.md)。前端实现与契约夹具验证记录见
[新控制台首轮实现](../../reports/web-console-20261116/RESULTS.md)。

## 一、边界与部署

- 前端使用 TypeScript/Vue，放在 `web/`。
- Rust crate `mozart-web-adapter` 位于 `web-adapter/`，二进制同名。
- 适配器同时托管静态文件、REST API、服务器发送事件（SSE）和文件上传下载。
- 适配器复用 `mozart-core` 的控制协议，连接 daemon；daemon 自身不起 HTTP。
- 生命周期与控制权分离：进程监管按方案 1 归 `daemon`（与业务子进程同级，见 [SPEC-04](SPEC-04-daemon.md)）；控制面角色与 `mozart-ctl` 同级，业务控制读写均经 `daemon.sock` 由 `daemon` 仲裁并下发，不直连 `pre`、`enhance`、`rvc`、`asr`、`bridge`、`tts` 控制 socket（例外：字幕 SSE 只读 `subtitles.jsonl`，清空等写动作仍须经 `daemon`；`/api/v1/finder/*` 请求按需唤醒并代理透传至独立子进程 `finder.sock`，见 [SPEC-14](SPEC-14-weight-finder.md)）。
- 音频帧继续走已有数据面；本文不定义网络音频上传流、WebSocket 或远程麦克风协议。
- llama-server 的 `/v1/chat/completions` 是内部翻译接口，不转发为公共端点。

```text
浏览器／HTTP 客户端
  └─ mozart-web-adapter
       ├─ Vue 静态资源
       ├─ REST → daemon.sock → 各服务控制面
       ├─ 状态 SSE ← daemon GetStatus
       ├─ 字幕 SSE ← subtitles.jsonl
       └─ 临时上传文件 → daemon 文件队列 → WAV 下载

CLI／本机程序集成 ─────────→ daemon.sock
音频采集／推理／播放 ─────→ 独立音频数据面
```

部署与运行方式已按方案 1 收口，由 `daemon` 按同一 `mozart.toml` 统一监管适配器进程（配置 `[web]` 时拉起，`Role::Web`，见 [SPEC-04](SPEC-04-daemon.md)）。
网页启停直接调用 daemon 业务子服务组启停命令，停机期间 `daemon` 与适配器保持在线、页面仍可访问；整机完全关停保留给 `mozart-ctl down`。
默认接入方式为设备热点，保留局域网访问；热点配置归 [SPEC-09](SPEC-09-pipeline.md)。
监听地址与静态资源位置等新增配置见 [config.md 的 web 段](../config.md#web)。
适配器与 daemon 使用同一运行用户、同一 TOML 和同一运行目录，不放宽 socket 目录权限。
进程支持 `--config` 与 `--print-config`（已移除 `--ctl-bin` 与 `--ready-file`）；main 使用 `Transport` 连接句柄关闭缓冲溢出的 TCP 客户端。
默认监听高端口 `0.0.0.0:8080`，不以 root 身份运行整套系统；手动配置低端口时的部署权限见 [SETUP](../SETUP.md#部署行为)。
低端口是已知的孤儿保护缺口，不做专门适配：授予 `cap_net_bind_service` 后内核按 `AT_SECURE` 处理 `execve`，会清掉 `PDEATHSIG`，daemon 被 `SIGKILL` 时适配器可能残留。正常 `mozart-ctl down` 与 `SIGTERM` 仍由监管终止适配器；默认 `8080` 不受影响。

## 二、HTTP 通用契约

### 请求与兼容性

- API 前缀固定为 `/api/v1`。不兼容的 HTTP 变更使用新版本前缀。
- JSON 使用 UTF-8，字段名沿用 core schema，不新增一套前端状态枚举。
- JSON 写请求使用 `Content-Type: application/json`；无参数动作发送 `{}`。
- 请求对象拒绝未知字段。路径参数是 URL 解码后单个非空标识，不解释为文件路径。
- JSON 正文与 multipart 文本字段的合计大小上限引用 `MOZART_CTL_MAX_BODY_BYTES`，不另设副本常量。
- 业务参数、文件类型与准入规则由 daemon 校验；适配器只校验 HTTP 表达与传输边界。
- GET 不改变业务状态。写请求不自动重试，文件提交不承诺幂等。
- API 路径不存在返回 404；方法不符返回 405 和 `Allow`。不得回退为 Vue 页面。
- 静态文件只从配置的资源目录读取，拒绝目录穿越；仅页面导航使用 SPA 回退。

### 响应

除 SSE 和成功的文件下载外，响应使用 `application/json`，保留 core 的四字段信封：

```json
{"status":"ok","code":"Ok","reason":"","data":{}}
```

失败使用 `status="error"`、具体 `code`、非空 `reason` 和 `data=null`。
直连 daemon 的请求原样保留其响应体；适配器只映射 HTTP 状态码。
HTTP 自身失败也使用此信封，但其错误码不进入 core 控制命令定义。
API 与 SSE 响应设置 `Cache-Control: no-store`。

| 来源／错误码 | HTTP 状态 | 说明 |
| --- | --- | --- |
| `Ok` | 200 | 文件提交例外，见路由表 |
| `InvalidArgument` | 400 | 包括 daemon 当前的未知 job_id、已结束任务取消等拒绝 |
| `NotLoaded` / `NotReady` / `Busy` | 409 | 保留 daemon 原因；不把 GPU 等待意图自行改为拒绝 |
| `Unsupported` / `UnknownCommand` | 501 | 对端不支持；前端显示失败，不模拟成功 |
| `InferenceFailed` / `Internal` | 500 | 业务执行或内部失败 |
| 未识别的 daemon 错误码 | 502 | 原样保留信封，视为协议版本不匹配 |
| `BadRequest` | 400 | HTTP 解析、参数位置或 JSON 结构错误 |
| `NotFound` / `MethodNotAllowed` | 404 / 405 | HTTP 路由层错误 |
| `PayloadTooLarge` / `UnsupportedMediaType` | 413 / 415 | 传输大小或 Content-Type 不符 |
| `Forbidden` | 403 | 不符合下文同源规则 |
| `UploadTimeout` / `UploadBusy` | 408 / 429 | 上传超时或上传并发额度已满 |
| `SourceUnavailable` | 503 | 字幕源读取或记录解析失败，不能继续推流 |
| `UpstreamUnavailable` | 503 | daemon 连接不存在、被拒绝或权限不足 |
| `GatewayTimeout` | 504 | 控制请求超过截止时间 |
| `BadGateway` | 502 | daemon 响应损坏、请求标识不符或发送后连接中断 |
| `ResultUnavailable` | 409 | 下载打开文件前，结果已被驱逐 |

收到 socket 响应不等于任务完成。异步操作通过后续状态确认。
写请求发送后超时或断连时，`reason` 必须说明结果未知；不得宣称操作未发生。
调用方先查询状态或任务列表，再决定是否重新提交。
RPC 截止时间复用 CLI 的普通请求、配置写入及启动停止预算，不另设更短的 HTTP 截止时间。
复合 HTTP 请求的总截止时间覆盖全部串行控制步骤，不把单次 RPC 预算当成整个流程预算。

## 三、REST 路由

表内路径均相对 `/api/v1`。未注明的成功响应使用 200，`data` 沿用对应控制命令。
控制命令号以 `core/include/mozart/ctl.h` 为准，请求与响应字段以
`core/src/ctl/schema.rs` 为准。业务语义见 [SPEC-04](SPEC-04-daemon.md)。

| 方法与路径 | 请求 | 下游操作／成功 data |
| --- | --- | --- |
| `GET /health` | 无 | 适配器自身状态与上传保留原因，见下文；不表示推理服务健康 |
| `POST /system/up` | `{}` | `DAEMON_SERVICES_START`（`0x0123`）；`{"state":"running"}` 或 `already-running` |
| `POST /system/down` | `{}` | `DAEMON_SERVICES_STOP`（`0x0124`）；`{"state":"stopped"}` 或 `not-running` |
| `GET /status` | 无 | `DAEMON_GET_STATUS`，整机快照 |
| `PUT /route` | `{"route":"direct"}` 或 `{"route":"rvc"}` | `DAEMON_ROUTE_SET`；退出托管输出模式 |
| `PUT /mode` | `{"mode":"direct"}`、`{"mode":"rvc"}` 或 `{"mode":"broadcast"}` | `DAEMON_OUTPUT_MODE_SET`；应答表示受理，按 `GET /status` 的 `output_mode` 查询转换 |
| `PUT /mute` | `{"mute":true}` | `DAEMON_MUTE_SET` |
| `PUT /translate` | `{"enabled":true}` | `DAEMON_TRANSLATE_SET` |
| `PUT /speech` | `{"enabled":true}` | `DAEMON_SPEECH_SET` |
| `POST /speech/stop` | `{}` | `DAEMON_SPEECH_STOP` |
| `POST /speech/clear` | `{}` | `DAEMON_SPEECH_CLEAR`；清空待播报队列并截断在途合成，保持 `speech_enabled` 不变与托管模式 |
| `GET /models` | 无 | `DAEMON_MODEL_LIST`，`{"models":[...]}` |
| `GET /devices` | 可选 `all=true/false`，默认 false | `DAEMON_DEVICE_LIST`，`{"devices":[...]}` |
| `PUT /devices/use` | `{"kind":"capture"\|"playback","device":"..."}` | `DAEMON_DEVICE_USE`（`0x0121`）；热切换运行中声卡，不重启 `pre` 且不改写 `mozart.toml` 基线，返回 `{"kind","device","previous_device"}` |
| `PUT /devices/capture-mixer` | `{"volume_percent"?:0..=100,"agc_enabled"?:bool}` | `DAEMON_MIC_MIXER_SET`（`0x0125`）；调节当前采集卡硬件混音器（不写 TOML） |
| `GET /logs` | 查询参数 `name=<服务>`（白名单） | 只读返回 `run/logs` 下该服务日志末尾定长片段，`{"name","tail"}` |
| `GET /config` | 可选查询参数 `key` | `DAEMON_CONFIG_GET`，`{"value":...}`；读取 TOML 基线 |
| `PUT /config` | `{"key":"rvc.pitch_shift","value":"3"}` | `DAEMON_CONFIG_SET`；value 必须是字符串 |
| `POST /config/save` | `{}` | `DAEMON_CONFIG_SAVE` |
| `POST /rvc/calibrate` | `{}` | `DAEMON_RVC_CALIBRATE`（`0x012E`）；停输出不停进程采 5 s 干声闭环校准四参数，返回推荐值与诊断摘要 |
| `POST /services/{service}/restart` | `{}` | `DAEMON_RESTART`，由路径构造 `{"service":...}` |
| `POST /files` | multipart，见下节 | `DAEMON_FILE_SUBMIT`；成功返回 202 与 `job_id/state/queue_position` |
| `GET /files` | 无 | `DAEMON_FILE_LIST`，`{"jobs":[...],"paused":...}` |
| `GET /files/{job_id}` | 无 | `DAEMON_FILE_STATUS`，单个 FileJob |
| `POST /files/{job_id}/cancel` | `{}` | `DAEMON_FILE_CANCEL` |
| `POST /files/pause` | `{}` | `DAEMON_FILE_PAUSE` |
| `POST /files/resume` | `{}` | `DAEMON_FILE_RESUME` |
| `GET /files/{job_id}/result` | 无 | `DAEMON_FILE_FETCH` 后流式返回 WAV，见下节 |

模型元信息/导入管理（`/models/*`，含新增 `GET /api/v1/models/import/history`）与 AI 权重检索（`/finder/*`，含新增 `GET /api/v1/finder/sessions/{id}/stream`、`POST /api/v1/finder/sessions/{id}/cancel`、`POST /api/v1/finder/staging/cleanup-orphans`）扩展路由分别定义在 [SPEC-13](SPEC-13-model-management.md) 与 [SPEC-14](SPEC-14-weight-finder.md)；其中 `/api/v1/finder/*` SSE 流代理须透传 `Last-Event-ID` / `?after=<seq>` 并禁用缓冲（`Cache-Control: no-store`、`X-Accel-Buffering: no`）。

`health.data` 固定包含 `adapter="running"` 和
`uploads={"active":0,"retained":0,"reasons":[]}`。active 是正在接收或等待提交应答的数量，
retained 是提交结果未知而保留的数量；reasons 列出保留原因，不含本机路径。

`service` 取值复用 `RestartRequest` 的服务范围。未知查询参数、重复单值参数和非法布尔值返回 `BadRequest`。
`models` 不按 `exists` 过滤；前端可按该字段筛选，但不得把 `exists=true` 显示为推理已就绪。
`config set` 的支持键和生效成本归 daemon；不得因为配置表列了某键，就假定写回已经接通。
变声参数面板以 `status.rvc_manual_params` 显示开关生效值，旧快照省略时按 `false`。关闭时隐藏四个参数调节器和预设操作。此时 `status.rvc.capabilities` 含 `sculptor` 显示「自动塑形」，否则显示「自动默认」。调参方式通过横向二选一分段栏（`自动塑形`/`自动默认` 与 `手动调参`）经已有 `PUT /config` 写 `rvc.manual_params`；状态与预设值的五键比较不包含开关。切换在途时锁定参数输入。发起关闭时先取消防抖和未发送的旋钮修改；已发送的请求先收尾。执行结果未知时须刷新核对，明确拒绝时保留最后确认的模式。
设备键写入成功后，前端按 `restart_required`/`affected` 自动调用 `POST /services/{service}/restart` 使基线生效；其余重启类提示与 `status.pending_restart` 原样展示。
设备面板提供「回声消除 (AEC)」开关，写 `pre.aec.enabled`（R 类，即时生效），`last_error` 以告警条展示；后端为 `unavailable` 时开关置灰并显示「未链接」，后端、延时估计、ERLE 与参考丢帧等工程遥测统一收拢到可折叠的 `INFO` 面板中展示。
设备面板内嵌可折叠的「麦克风调校」抽屉（默认折叠，出现 `capture_clips > 0` 时在折叠头部与抽屉内提示削波告警）：（1）硬件增益与硬件 AGC 走 `PUT /api/v1/devices/capture-mixer`（映射 `DAEMON_MIC_MIXER_SET` → `PRE_SET_MIC_MIXER`），无硬件混音器控件的设备显式提示不支持；（2）软件前级增益写 `pre.capture_gain_db`（`-24..=24 dB`，R 类即时生效并带一键归零）；（3）嵌套可折叠「降噪模式」横向单选框（以 `关闭` + `status.pre.denoise_backends` 动态渲染 `WOLA`、`UL-UNAS` 及后续扩展模型，不可用模型置灰并显示原因；单次点击写 `pre.dsp.denoise_mode` 实现三选一或 N 选一运行时热切换）；（4）独立前置处理三开关（`音量门` / `软件 AGC` / `防爆限幅`）直接读写既有 `pre.dsp.{gate,agc,limiter}`（R 类）与 `status.pre.dsp` 快照。
设置路由走 `PUT /api/v1/mode`（`direct`/`rvc`/`broadcast`），前端按 `output_mode.requested`、`output_mode.applied`、`output_mode.phase` 与 `output_mode.last_error` 分开展示请求意图、实际模式、过渡阶段及故障原因，不把等待切换显示为已经切换。

### 变声参数滑块与一键试音校准

1. **`POST /api/v1/rvc/calibrate` 适配器契约**：
   - 请求方法仅允许 `POST`（其余返回 `405` + `Allow: POST`）；请求头须为 `Content-Type: application/json`（否则 `415`）；请求体必须为空对象 `{}`（`#[serde(deny_unknown_fields)]` 拒绝未知字段，非对象或非法 JSON 返回 `400 BadRequest`，体积受 `MOZART_CTL_MAX_BODY_BYTES` 限制，超限返回 `413`）。
   - 适配器转发 `DAEMON_RVC_CALIBRATE`（`0x012E`），经 `core::ctl::request_timeout_ms` 分配 **至少 `20_000 ms`** 外层超时预算（严格小于 `MOZART_CTL_IDLE_TIMEOUT_MS = 30_000`，覆盖 `daemon` 内部 `15_000 ms` `RVC_CALIBRATE` 超时及停/复流与静音恢复余量，不沿用 2 s 默认预算）。
   - HTTP 状态映射沿用 `web-adapter/src/error.rs`：
     - `200 Ok`：返回四字段成功信封，`data` 字段与 [SPEC-03](SPEC-03-rvc.md#闭环一键试音校准rvc_calibrate) / [SPEC-04](SPEC-04-daemon.md) 严格 1:1 一致：
       ```json
       {
         "pitch_shift": 4,
         "index_rate": 0.5,
         "protect": 0.0,
         "rms_mix_rate": 0.0,
         "diagnostics": {
           "user_median_f0_hz": 185.07,
           "target_f0_hz": 228.0,
           "voiced_frames": 158,
           "voiced_duration_s": 1.58,
           "input_peak_dbfs": -2.39,
           "noise_floor_dbfs": -49.59,
           "snr_db": 26.33,
           "has_index": true
         }
       }
       ```
     - `400 InvalidArgument` / `BadRequest`：请求体非法，或干声门控拒绝（采样非有限值、长度非 320 整数倍、时长越界、削波、静音过低、有效有声帧不足 `< 50` 帧 / `0.50 s`、低信噪比 `< 10.0 dB`）；数值诊断摘要写在 `reason`，错误信封保持 **`data: null`**（`core/src/ctl/schema.rs` 与 `web/src/contracts.ts` 均强制 `status == "error"` 时 `data` 为 `null`）。
     - `409 NotLoaded` / `NotReady` / `Busy`：未加载模型（`NotLoaded`）、业务服务未激活 / `pre` 或 `rvc` 不可用 / `rvc-in.sock` 采帧不足 / `sculptor.json` 缺失或损坏（`NotReady`，严禁回退默认 `target_f0`）、文件任务占 GPU / GPU 归还中 / 托管模式过渡中 / 并发校准或关停中（`Busy`）。
     - `500 InferenceFailed` / `Internal`：推理执行失败或内部错误（含恢复/超时期安全失败）。
     - `503 UpstreamUnavailable`：无法连接 `daemon.sock`。
     - `504 GatewayTimeout`（及发送后断连或损坏应答 `502 BadGateway`）：`reason` 须声明结果未知，前端按未知结果锁处理。
   - **零自动写盘**：本接口绝不写入 `mozart.toml`、`state.json` 或 `presets/default.toml`，不改动 `rvc.manual_params` 与当前生效的 `rvc_params`。[SPEC-11](SPEC-11-preset.md) 多预设继续作为不阻塞主线的后续项。

2. **前端四参数正向百分比滑块规范**（`web/src/components/ParamsPanel.vue`、`web/src/useConsole.ts`）：
   - **后端与 TOML 数值契约不变**：`pitch_shift`（`-12..=12` 整数）、`index_rate`（`0..=1`）、`protect`（`0..=0.5`，实时极性 `0.0` = 100% 保护 / `0.5` = 0%）、`rms_mix_rate`（`0..=1`，实时极性 `0.0` = 100% 原声跟随 / `1.0` = 0%）。
   - **双向映射、展示标签、步进与快捷控制**：
     - `pitch_shift`（音高偏移）：滑块范围 `-12..+12`，步进 `1` 半音，配 `-12`、`0`、`+12` 快捷按钮；`UI <-> 后端` 恒等整数（`Math.round(clamp(v, -12, 12))`），展示带符号半音数。
     - `index_rate`（音色索引混合 `0%–100%`）：滑块范围 `0..100`，步进 `1%`（对应后端 `0.01`）；后端 → UI：`Math.round(clamp(x, 0, 1) * 100)`；UI → 后端：`Number((clamp(p, 0, 100) / 100).toFixed(2))`。
     - `protect`（清辅音保护 `0%–100%`）：滑块范围 `0..100`，步进 `1%`（对应后端 `0.005`）；后端 → UI：`Math.round((1 - clamp(x, 0, 0.5) / 0.5) * 100)`；UI → 后端：**必须使用 `toFixed(3)`**，即 `Number((0.5 * (1 - clamp(p, 0, 100) / 100)).toFixed(3))`（精确往返：`0.33 ↔ 34%`、`0.15 ↔ 70%`、`0.0 ↔ 100%`、`0.5 ↔ 0%`、`0.005 ↔ 99%`）。
     - `rms_mix_rate`（原声响度跟随 `0%–100%`）：滑块范围 `0..100`，步进 `1%`（对应后端 `0.01`）；后端 → UI：`Math.round((1 - clamp(x, 0, 1)) * 100)`；UI → 后端：`Number((1 - clamp(p, 0, 100) / 100).toFixed(2))`（`1.0 ↔ 0%`、`0.0 ↔ 100%`）。
   - **防抖、回滚、锁定与无障碍布局**：
     - 保留 `APPLY_MS = 200` ms 防抖（`@input` 更新草稿与读数，200 ms 后经 `PUT /api/v1/config` 提交）；SSE 状态推送不覆盖仍处于 `dirty` 的滑块；单键报错仅回滚已提交且匹配的字段。
     - `inputsBlocked` 覆盖 `unknowns.params` 未知结果锁、`manualPending !== null`、校准进行中与「应用推荐参数」写入中；锁定期间停止防抖定时器，解锁后重新调度仍为 `dirty` 的有效草稿；关闭手动模式时立即丢弃草稿并取消待发队列。
     - 每个滑块绑定独立 `<label :for>`、`tabular-nums` 百分比/半音读数与 `aria-valuetext`，移动端保证足够触控热区与焦点轮廓。

3. **前端一键试音校准与「应用推荐参数」交互流程**：
   - **入口可见性**：`"一键试音校准"` 按钮置于 `v-if="manual"` 条件块之外，在 `manual_params === false`（自动塑形 / 默认基线）与 `true` 时均保持可见与可操作；仅在 `!ready || !status.rvc?.model_id || inputsBlocked || presetBusy` 或校准/应用中时禁用（**不以 `capabilities` 是否包含 `sculptor` 隐藏或禁用**，以便模型缺失/损坏 `sculptor.json` 时明确触发并展示 `409 NotReady`）。
   - **引导与全卡接管进度展示**：闲置态保持单行紧凑入口，不在入口下方常驻发声说明小字。点击触发 `POST /api/v1/rvc/calibrate` 进入采音（`capturing`）或分析（`analyzing`）阶段后，由全卡接管视图（`.calibrate-takeover`）替换整个「变声参数」卡正文，集中展示确定性 **5 s 采音倒计时**、进度条、自然发声提示（引导用户自然说话或唱歌即可）、**扬声器已静音**徽章与随后的**闭环分析评分阶段**，同时锁定参数滑块、模型切换与路由切换等冲突控件。
   - **精简推荐结果预览卡**：`200 Ok` 后仅展示以 UI 正向百分比/半音为单位的四项推荐参数（不在主卡展开 8 项底层 `diagnostics` 工程遥测明细），并在 `has_index === false` 时明确提示已跳过索引与保护搜索并保持默认回退（`0%` / `34%`）。此阶段尚未修改后端参数或 `manual_params`。
   - **「应用推荐参数」串行写回顺序**：仅在用户显式点击 `"应用推荐参数"` 后执行（**绝不自动调用 `POST /api/v1/preset/save`**），取消未发防抖后按序串行调用 `PUT /api/v1/config`：
     1. `rvc.pitch_shift`
     2. `rvc.index_rate`
     3. `rvc.protect`
     4. `rvc.rms_mix_rate`
     5. 最后写 `rvc.manual_params = "true"`
     完成后刷新 `/status` 与 `/preset` 更新 `default.toml` dirty 指示（保存预设仍由用户手动点击）。若第 1–5 步任一步返回明确错误（非未知 4xx/5xx），立即中止后续写入、在错误横幅展示原因并保留预览卡供重试，且刷新状态对齐实际已写字段；若任一步出现 `GatewayTimeout` / `BadGateway` / 网络中断（`resultUnknown = true`），立即中止并锁定 `unknowns.params`，禁止自动重试，须等待后续 HTTP `/status` 查询并经用户确认后解锁。

### 业务子服务启停

`POST /system/up` 与 `POST /system/down` 通过 `daemon.sock` 透传 `DAEMON_SERVICES_START` / `DAEMON_SERVICES_STOP`（经 `core::ctl::request_timeout_ms` 共用扩展预算），不再由适配器拉起 `mozart-ctl` 子进程。
操作仅启停音频与 AI 业务子服务组，`daemon` 与 `mozart-web-adapter` 保持在线；整机停机走 `mozart-ctl down`。
成功沿用 `{"state":"running"|"already-running"}` 与 `{"state":"stopped"|"not-running"}` 幂等语义；文件任务正在执行或 GPU 归还中时停止返回 `Busy`（409），排队任务保留不动、恢复服务后按原仲裁继续。停服期间新的 `POST /files` 返回 `NotReady`（409）。`system/up` 成功只表示业务服务启动流程已触发，各服务就绪仍以 `/status` 为准。

## 四、文件上传与下载

### 上传

`POST /files` 使用 `multipart/form-data`，包含一个必需的二进制字段 `file`，
以及一个可选文本字段 `model_id`。重复字段、未知字段或空文件名返回 `BadRequest`。
模型参数无论出现在文件前后，都必须在提交 daemon 前收齐。

1. 从 filename 取得显示名；拒绝 NUL、CR/LF、路径分隔符及 `.`、`..`。
2. 在配置的上传目录创建随机独占子目录，以显示名创建临时文件。
3. 流式写盘，累计文件部分的实际字节数；不把整段音频读进内存。
4. 文件字节上限读取 daemon 生效配置的 `file.max_upload_bytes`，不使用编译期副本。
5. 完整接收并关闭文件后，将设备本地路径与可选 `model_id` 交给 `DAEMON_FILE_SUBMIT`。
6. daemon 复制并受理后返回 202，同时设置 `Location: /api/v1/files/{job_id}`。

获取当前生效上传上限的控制契约见 [SPEC-04 的程序集成补充](SPEC-04-daemon.md#程序集成待实现补充)。
该补充实现前，不用 `config get` 的 TOML 基线冒充当前生效配置。
Content-Length 包含 multipart 边界，不能直接当成文件字节数；chunked 上传同样按实际文件字节计限。
文件扩展名、解码时长、模型加载与任务错误沿用 daemon 规则，不在适配器复制业务校验。
文件受理不表示模型可加载；执行失败经 FileJob 的 `state/error` 返回。

上传目录由适配器实例锁独占。临时文件的回收按以下所有权规则执行：

- 尚未向 daemon 发送 submit：接收中断、超时或失败后直接删除。
- 收到与请求关联的明确成功或拒绝应答：daemon 已完成读取源文件，删除临时目录。
- 已发送但应答未知：保留源文件和并发额度，不把请求超时或浏览器断连当成读取结束。
- 未知请求仅在收到明确应答或确认处理该请求的 daemon 实例退出后回收；不重发 submit。

发送前将源文件信息与控制连接对端的进程身份原子记录在上传目录，供重启恢复。
进程身份必须能区分 PID 复用，例如 boot_id、PID 与启动时刻，不能只存 PID。
适配器重启不代表 daemon 已停止读取；重启后先恢复这些记录，再清理可确认安全的目录。
保留数量和原因经 `/health` 查询；`active + retained` 共用 web 配置中的上传并发额度。
daemon 的受管源副本和结果归 daemon 清理，适配器不修改队列存档。
上传接收截止时间见 [web 配置](../config.md#web)，额度在读取正文前取得。

### 下载

适配器先在同一控制连接上查询 `GetStatus.data.api_capabilities`，
确认包含 `file_fetch_safe_errors_v1`；字段或能力缺失时返回 `Unsupported`，不调用 FileFetch。
该能力的提供方前置修改见 SPEC-04，不能用提交号或统一的程序版本字符串代替能力确认。
适配器只接受 `job_id`，向 daemon 发送 `FileFetchRequest`，不接受 `path` 或 `output`。
成功后打开 daemon 返回的 `output_path`，使用已打开的文件句柄流式发送：

- `Content-Type: audio/wav`。
- `Content-Disposition: attachment`，文件名取 daemon 返回的 `name`，安全编码头字段。
- `Content-Length` 取打开文件的大小；v1 返回完整文件，不实现 Range／断点续传。

不把绝对路径作为下载 JSON 返回，也不提供任意路径读取接口。
返回头发送前文件已消失，返回 `ResultUnavailable`；打开后被驱逐不影响已打开句柄。
响应开始后发生读错误，只终止连接并记录原因，不在 WAV 后拼接 JSON 错误。
下载断开不取消转换任务。

## 五、SSE 推送

| 路径 | 事件 | data |
| --- | --- | --- |
| `GET /api/v1/events/status` | `status` | 与 `GetStatus.data` 相同的整机快照 |
| 同上 | `error` | 四字段错误信封 |
| `GET /api/v1/events/subtitles` | `subtitle` | 一条完整字幕记录，沿用 JSONL 字段 |
| 同上 | `reset` | `{"generation":"..."}`，要求清空旧字幕读模型 |
| 同上 | `error` | 四字段错误信封 |
| `GET /api/v1/finder/sessions/{id}/stream` | `text_delta` / `status_hint` / `cards` / `action_proposal` / `done` / `error` | 代理 `mozart-finder` 会话事件流，事件带 `id: <seq>`，支持 `?after=<seq>` 与 `Last-Event-ID` 断点续流（详契约见 [SPEC-14](SPEC-14-weight-finder.md)） |

响应为 `text/event-stream`，及时 flush，关闭代理缓冲。
心跳使用 SSE 注释，不占用业务事件 ID；间隔与每客户端缓冲上限见 web 配置。
慢客户端超过缓冲上限时记录原因并断开，由客户端重连；不得阻塞其他客户端、字幕写入或音频线程。
建立流前的参数错误用普通 HTTP 错误；流建立后的失败发 `error` 再关闭连接。

### 状态流

建立连接立即获取并发送当前快照，再按 daemon 的生效 `poll_interval_ms` 共享轮询、广播。
间隔读取 `GetStatus.data.daemon.poll_interval_ms`，新增字段要求见 SPEC-04；缺失时返回 `Unsupported`。
不为每个浏览器额外轮询各个服务，不维护第二份业务权威。
查询失败发送带原因的 `error`，不把旧快照当成新状态发送。
状态事件不带 `id`；重连重新获取当前快照，不补发历史状态。

### 字幕流与恢复

适配器用 inotify 监听字幕文件及父目录，按字节偏移读取完整 JSONL 行。
inotify 只是唤醒信号。通知溢出、watch 重建或读取状态无法确认时，更新 generation 并按当前模式重新回放。
不能仅凭 inode 未变或文件大小不小于旧偏移，就认定没有发生截断。
同 inode 更新继续旧游标前，使用定长首尾窗口摘要（文件头 `4 KiB` 与已读前缀末尾 `4 KiB` 的 SHA-256，文件不大于 `8 KiB` 时等价全量校验）核验已读前缀，避免大文件追加触发 `O(N)` 全量重算；前缀改变则更新 generation 并重新回放。
核验或读取期间发现源被改写，放弃该批读取并重建恢复状态；核验在独立读取任务中完成。
文件尚未创建时等待并发送心跳；其他打开、读取或 JSON 解析错误必须报告，不能跳过坏行。
末尾未换行的数据先缓存，写完换行后才发布。

字幕流的 `id` 格式为 `<generation>:<next_offset>`：

- `generation` 是适配器生成的不透明文件代号；实例启动、文件替换或截断时更新。
- `next_offset` 是该完整行之后的字节位置，使用十进制文本。
- 无恢复游标时先发 `reset`，默认从文件头流式回放，再接续追加内容；携带可选布尔参数 `tail=true`（默认 `false`，非法布尔值返回 `BadRequest`）时，无游标或代号变化重置改为从文件末尾最近 `128 KiB` 窗口内的首个完整行边界起推，避免超大存档拖垮首次连接与重启重连。
- 恢复游标取 `Last-Event-ID`；首次重建页面可用查询参数 `cursor`，两者同时存在时以前者为准。
- 同代号游标从给定行边界继续（优先于 `tail=true`，保证不断行）。非法格式、越界或落在行中间返回 `BadRequest`。
- 代号变化时发 `reset`，按 `tail` 模式从新文件头或末尾窗口起推，不把旧偏移用于新文件。
- 回放与实时追加的交接不得漏行；允许重传，客户端按记录身份和修订号去重。

页面重建只有在游标与对应字幕读模型一并恢复时才携带 `cursor`。
两者作为同一快照原子持久化；读模型丢失或不一致时，无游标重新回放。
收到 `reset` 时清空读模型与持久游标，随后按新事件重建。

`reset` 不带 SSE `id`。客户端以 `utterance_id` 标识一条字幕，
仅用更大的 `revision` 更新已有记录；不把 `seq` 当跨 ASR 重启的全局编号。
记录字段和修订语义归 [SPEC-05](SPEC-05-language.md)，适配器不改写译文或重新触发翻译。

## 六、访问边界

v1 沿用本地设备／自有热点无认证的决定，不提供公网部署入口或 TLS 终止。
前端与 API 同源，不设置通配 CORS。部署通过 web 配置声明 `allowed_origins`。
请求 Host 必须匹配该列表中某个 origin 的 authority，按默认端口归一化比较。
携带 Origin 时还必须同时匹配该列表及本次服务 origin；不能仅信任客户端提供的 Host。
拒绝浏览器 `Sec-Fetch-Site: cross-site` 请求；无 Origin 的本机或局域网程序仍可调用。
这些检查不构成用户鉴权，网络访问控制由部署负责。
配置写入、关停与取消必须使用写方法，不能通过链接或 GET 触发。

## 已确认决策（摘要）


- 默认监听 `0.0.0.0:8080`，默认 `allowed_origins` 同步带 `:8080`；手动低端口保留 `cap_net_bind_service` 兼容路径，孤儿保护缺口见第一节。
- 上传目录首次创建并规范叶目录为 `0700`；不安全的现有目录拒绝且不修改其权限，启动报错打印具体路径与实际权限/原因。
- 适配器归 `daemon` 统一监管（方案 1）：移除独立 ~~`tools/web-service.sh`~~ 与 `--ctl-bin`/`--ready-file` 及子进程 CLI 调起，启停透传 `DAEMON_SERVICES_START`/`DAEMON_SERVICES_STOP`。
- Rust 检查显式构建 daemon、ctl 和协议桩；适配器集成测试取 Cargo 正式产物路径，不依据测试可执行文件所在目录。
- 部署回滚恢复原先不存在的源码目录；Web 服务状态查询不修改运行目录权限。
- Web 后端与部署改动已迁移到当前主线，保留增强和 ASR 修复；资源读取失败后的写入限制与未知结果确认已修复并补前端回归，未知写入不重试。
- `web/` Vue 工程与 Rust 适配器已创建，接入共用配置、新 REST/SSE 客户端和本机检查入口；设备构建部署入口已接入，标准脚本整链的当前阻塞与已测范围见归档所引报告。
- 系统面板显示增强进程与工作状态，支持重启增强服务。
- 生效上传上限与轮询间隔查询已按 SPEC-04 补齐并接入对应 HTTP 路由。
- 验收通过：适配器存活期间 down → 页面可达 → up → 状态恢复（真实浏览器联调）；未声明下载安全能力的旧 daemon 下载明确拒绝且不透出本机路径；未知路由、方法、正文类型、同源限制、目录穿越与下载文件名编码的 HTTP 边界测试通过。

## 七、实现与验收待办

- [x] 变声参数正向百分比滑块交互：后端与 `default.toml` 数值契约不变；`pitch_shift`（`-12..+12` 步进 `1` + `-12 / 0 / +12` 快捷按钮）、`index_rate`（`0%–100%` 步进 `1%`）、`protect`（`清辅音保护 0%–100%`，`1 - x/0.5` 步进 `1%` / `0.005`，`toFixed(3)` 精确往返 `0.33 ↔ 34%`、`0.15 ↔ 70%`、`0.0 ↔ 100%`、`0.5 ↔ 0%`、`0.005 ↔ 99%`）、`rms_mix_rate`（`原声响度跟随 0%–100%`，`1 - x` 步进 `1%` / `0.01`）双向转换正确，保留 `200 ms` 防抖、单键回滚及 `unknowns.params` / `manualPending` 锁定语义（在 `web/src/components/ParamsPanel.vue`、`web/tests/console.test.ts` 与 `web/tests/browser.mjs` 覆盖）。
- [x] `POST /api/v1/rvc/calibrate` 适配器契约与前端闭环试音流程：`web-adapter/src/routes.rs` 校验 `{}`（`deny_unknown_fields`、`application/json`）并透传 `DAEMON_RVC_CALIBRATE`（`0x012E`，`core::ctl::request_timeout_ms >= 20_000 ms`），按 `web-adapter/src/error.rs` 映射 `200` / `400` / `409` / `500` / `502` / `503` / `504`（错误信封保持 `data: null`、数值诊断写入 `reason`）；不自动写回 TOML 或预设。前端在 `manual_params = false/true` 下均提供单行「一键试音校准」入口（不以 `capabilities` 含 `sculptor` 门控）、采音/分析期全卡接管视图（含 `5 s` 倒计时、自然发声提示与扬声器静音徽章）及仅保留 4 项推荐参数与 `has_index === false` 提示的精简预览卡。
- [x] 试音边界、静音恢复与「应用推荐参数」验收：覆盖 `sculptor.json` 缺失或损坏返回 `409 NotReady`、有效人声不足 / 低信噪比 / 静音 / 削波返回 `400 InvalidArgument`、无 `.index` 回退（`0%` / `34%`）并提示、校准成功/报错/超时后原静音状态与实时流均无条件恢复；仅用户点击「应用推荐参数」后按「四参数先行、`rvc.manual_params = "true"` 最后」顺序串行写 `PUT /api/v1/config`（绝不自动调 `POST /api/v1/preset/save`），更新 `default.toml` dirty 标记并覆盖部分失败保留重试与 `resultUnknown` 锁定；[SPEC-11](SPEC-11-preset.md) 多预设继续作为不阻塞主线的后续项。

- [x] 开关请求在途或结果未知时锁定手动输入；发起关闭时取消待提交的旋钮修改。用例见 `web/tests/console.test.ts`。
- [x] 变声参数面板默认隐藏备用手动调参区；从状态显示塑形能力，经配置入口切换模式。手动模式保留原有预设操作。用例见 `web/tests/console.test.ts` 与 `web/tests/browser.mjs`。

- [x] 接口与前端收口：保持适配器为 `daemon.sock` 瘦透传层，补齐 `PUT /api/v1/devices/use` 映射 `DAEMON_DEVICE_USE` 与前端热切声卡（保留「设为默认」写基线入口）；适配器 `RpcClient` 缓存 `Arc<WebAdapterConfig>`，不再每次 RPC 重读磁盘 TOML；前端改为按需刷新，避免每次写入后并发重拉 ALSA 设备列表与模型列表。（`web-adapter/src/{routes,rpc}.rs`、`web/src/{api,contracts,useConsole}.ts`、`web/src/components/DevicesPanel.vue`）
- [x] 控制台三态互斥路由与条件播报卡片重构：前端路由切换接入 `PUT /api/v1/mode`（`direct`／`rvc`／`broadcast`），移除左侧独立「翻译播报」卡片并在路由卡片内底部提供独立「翻译」开关按钮（`PUT /api/v1/translate`）；仅当播报启用时在右侧路由卡片下方条件展开「播报设置」卡片并提供 `POST /api/v1/speech/clear`「清除播报队列」按钮（不展示未实现功能占位文案）。
- [x] 前端写锁与 SSE 断连加固：拆分 `statusDataRevision` 与 `statusReadRevision` 解耦 HTTP 状态主动查询版本号与 SSE 推送版本号，消除 `statusReadFresh` 被 SSE 抢跑打断的竞态与刷新闪烁；幂等写操作在后续主动 HTTP 状态拉取成功后自动解除未知结果锁，仅不可幂等的文件提交与模型导入提交保留人工确认；前端 SSE 采用 `1 s` 起至上限 `10 s` 指数退避重连，连续持久数据错误单独降级提示。（`web/src/{streams,useConsole}.ts`、`web/src/components/PendingResult.vue`、`web/tests/{streams,console}.test.ts`）
- [x] 适配器网络异常、字幕回放与上传额度回收加固：`transport.rs` 中 `accept()` 未覆盖错误码由 `panic!` 改为记错更新健康态并退避重试；`journal.rs` 单遍哈希增量核验加批量读行，配合 `streams.rs` 有界节流回放避免历史文件增大撑爆健康客户端的 `sse_buffer_bytes`；`uploads.rs` 通过 `reconcile()` 向同实例 daemon 查询文件任务列表做保守匹配，确认任务已入队读取后回收超时保留目录并释放上传并发额度，无法确认时继续保留。（`web-adapter/src/{transport,journal,streams,uploads,routes}.rs`、`web-adapter/tests/{http,stream_backpressure}.rs`）
- [x] 大字幕存档 O(1) 校验与尾部窗口回放：`journal.rs` 改用头 `4 KiB` + 前缀尾 `4 KiB` 锚点 SHA-256 替代全文件重算，消除 `subtitles.jsonl` 增长后的 CPU 空转；`GET /api/v1/events/subtitles` 新增可选布尔参数 `tail=true|false`（默认 `false`），无游标或代号变化时从最近 `128 KiB` 完整行边界起推，前端字幕订阅启用 `tail=true` 并合并 `replayQueue` 落盘。（`web-adapter/src/{journal,streams,routes}.rs`、`web/src/{streams,useConsole}.ts`）
- [x] 日志尾随接口：适配器提供 `GET /api/v1/logs?name=<服务>`，只读返回 `run/logs` 下该服务日志的末尾片段（白名单、定长）；前端在 INFO 面板内查看并每 2 秒刷新，不写文件、不新增 daemon 命令。（`web-adapter/src/routes.rs`、`web/src/api.ts`、`web/src/components/LogTail.vue`）
- [x] 前端移动端适配、交互细节修复与错误提示美化：保持现有视觉风格不变，补齐移动端顶栏与四项资源展示、按操作优先级排布与底部快捷导航、触控目标与安全区适配；按控件归属分流错误提示并统一告警/悬浮通知视觉与可关闭/自动消隐体验；修复首屏系统暗色主题覆盖、参数失焦丢改与回改残脏、日志切服务乱序与强制回底、字幕视口缩放高度滞后与回底入口，以及 SSE 指数退避重连与克制动效。

- 写入结果未知后，确认须等待后续主动 HTTP 状态查询成功；SSE 推送不得替代主动查询（HTTP 确认在途遇较新 SSE 推送时不回退状态数据，仍可完成确认）。

- 上传目录必须为当前用户私有目录，拒绝符号链接及不安全的现有目录，不修改其权限。

勾选项以代码和所列测试为依据；设备部署和产品验收单独保留。
`tools/ci-local.sh adapter` 的两个 daemon 集成测试使用真实 daemon（拉起真实 `mozart-web-adapter`）、真实 ctl 与协议桩，不执行实际 RVC 推理（`web-adapter/tests/daemon.rs`）。
该测试覆盖 HTTP 业务启停（`system/down`/`system/up`）、`ctl down` 全栈停机、配置、文件提交与下载，以及无模型时的路由拒绝。
上传恢复、字幕游标和 HTTP 边界另有单元及集成测试；下列复合验收保留完整门槛。

- 对接单 default 预设和模型选择：`GET /api/v1/preset` 映射 `DAEMON_PRESET_LIST`；`POST /api/v1/preset/save` 和 `/api/v1/preset/use` 分别映射 `DAEMON_PRESET_SAVE` 和 `DAEMON_PRESET_USE`，请求体为空对象；`PUT /api/v1/model` 使用 `ModelUseRequest` 映射 `DAEMON_MODEL_USE`。响应透传 daemon 数据和错误，不复用旧多预设端点。
- [ ] CLI 与 HTTP 对同一 daemon 操作，核对业务状态和错误信封一致。
- [ ] 测试配置拒绝、待重启提示、路由等待与服务降级，网页不显示虚假成功。
- [ ] 测试 multipart 任意字段顺序、超限 chunked、并发额度、断连清理和提交超时不重发。
- [ ] 阻塞 daemon 的 submit 锁后使 HTTP 超时，再重启适配器；核对源文件仍在，直到明确应答或原 daemon 退出。
- [ ] 测试任务排队、执行失败、取消、重启续转，以及下载前驱逐和下载中断。
- [ ] 真实字幕恢复验收核对页面读模型中的话语身份、修订号和正文，不仅检查事件到达。
- [ ] 测试字幕修订、断线恢复、适配器重启、文件替换／截断、半行和坏行。
- [ ] 页面刷新只保留游标而丢失读模型时，核对客户端从头回放；同时恢复二者时才接续游标。
- [ ] 测试回放期间持续追加及 inotify 通知丢失，按游标核对无漏行。
- [ ] 同 inode 截断后立即写至超过旧偏移，并丢失通知；核对 generation 重置及新文件完整回放。
- [ ] 测试慢 SSE 客户端缓冲有界，控制请求和音频链路不受阻塞。
- [ ] 完成网页启动、切换、查看状态和停止的产品验收，保留 SPEC-08 原有门槛。
- [ ] 热点部署与低端口权限接入 SPEC-09。

实时模型选择已接入现有提供方；glossary 编辑和 subtitle clear 继续保留为接口欠账。
两者先在提供方定义命令与状态所有权，再补 HTTP 映射；不得由适配器绕过 daemon 或修改桥正在写的字幕文件。
- [ ] 补齐术语修改生效及安全清除字幕的提供方与 HTTP 契约。
- [x] 模型管理、头像展示与线上训练演示页：补齐 `/api/v1/models/{id}/meta`、`/avatar`、`/import`、`DELETE /models/{id}`、`POST /models/reload` 路由（沿用安全上传与无本机路径泄露约束）；保持顶栏不变，主页左侧主工作区上方展示当前在用模型紧凑卡片并附「切换/管理」「导入」「定制训练」跳转按钮，点击进入占满主内容整页的独立模型视图（带返回控制台与三分页切换）；前端屏蔽底层编译工具链细节，提交导入前显式弹窗确认停服，演示页与真实设备状态及模型清单完全隔离；详契约见 [SPEC-13](SPEC-13-model-management.md)。（`web-adapter/src/routes.rs`、`web-adapter/src/uploads.rs`、`web/src/components/ActiveModelCard.vue`、`web/src/components/ModelsWorkspace.vue`、`web/src/components/ModelImportTab.vue`、`web/src/components/TrainingDemoTab.vue`）
- [x] 修复手动调参开关未启用态外观与主页模型舞台交互升级：为 `ParamsPanel` 的「手动调参（备用）」补齐明确的开关轨道、边框与底色；在主页 `ActiveModelCard` 增加「快速切换」弹窗实现主页直接换模，并放大主页与模型页头像及角色名称强化舞台层次感。（`web/src/components/ParamsPanel.vue`、`web/src/components/ActiveModelCard.vue`、`web/src/components/ModelsWorkspace.vue`、`web/src/App.vue`、`web/src/styles.css`、`web/tests/console.test.ts`、`web/tests/browser.mjs`）
- [x] 精简控制台冗余小字与技术标签：移除「变声参数」卡重复模型徽章、双层标题与底部音高提取说明，移除「设备」卡 `REALTIME`/`UNKNOWN` 徽章与常驻「实际/基线」ALSA 路径小字（仅在临时生效或未应用时提示），将 AEC、增强后端与 GPU 占用等工程遥测统一收拢至可折叠 `INFO` 面板，仅在路由过渡/不一致时显示实际模式标签，并移除文件区空状态/0 项计数、播报零计数、文件队列内部阶段名与 `L2 已就绪` 等内部/占位文案。（`web/src/App.vue`、`web/src/components/ParamsPanel.vue`、`web/src/components/DevicesPanel.vue`、`web/src/components/SystemPanel.vue`、`web/src/components/ConnectionLog.vue`、`web/src/components/FilesPanel.vue`、`web/src/components/BroadcastPanel.vue`、`web/src/components/ModelsWorkspace.vue`、`web/tests/console.test.ts`、`web/tests/browser.mjs`）
- [x] 优化控制台提示体系、文案与 Material Design 3 风格统一：集中清洗错误码前缀与底层技术术语，去掉有即时状态反馈操作的冗余成功提示与下载提示；将离线、状态读取失败、推送降级与保留上传等常驻异常抽离到顶栏下系统状态横幅（附重试入口）；将模式切换、系统启停、服务重启、角色切换、调参模式切换与后台导入等过程性提示统一改为带 M3 线形进度条的 Snackbar（高对比反色表面，桌面端右下角停靠、移动端避让顶栏首行与底栏，支持悬停/聚焦独立暂停倒计时）；操作类报错不再定时自动消失，待核对结果提示补充「立即刷新」按钮，并统一全站告警横幅与线形进度条样式。（`web/src/messages.ts`、`web/src/useConsole.ts`、`web/src/App.vue`、`web/src/styles.css`、`web/src/components/{AlertBanner,PendingResult,ToastStack,SystemBanner,ProgressBar,ActiveModelCard,ModelsWorkspace,DevicesPanel,ParamsPanel,FilesPanel,LogTail,ModelMetaEditor,ModelImportTab,TrainingDemoTab}.vue`、`web/tests/{console.test.ts,streams.test.ts,browser.mjs}`）
- [x] 精简冗余 `.chip` 状态块、全站提示实心化、内嵌填充框去边框、Toast 最顶层与移动端触控/手势补强：移除进度条/候选卡/设置/演示页等处重复 `.chip` 徽章并将 `WeightFinderTab` 进度条与通知收口到全局 `ProgressBar` 与 `ToastStack`；所有 Toast 与告警横幅统一改为无亮色边框的高对比实心表面，去掉快速试音校准区、参数数值胶囊、降噪折叠块、各类浅色填充内嵌块及选项激活态的多余边框；`ToastStack` 经 `<Teleport to="body">` 提至 `z-index: 60` 压过模态弹窗，移动端按滚动位置避开顶部启停按钮、放大关闭/操作热区并支持滑动关闭手势。（`web/src/App.vue`、`web/src/models.ts`、`web/src/styles.css`、`web/src/components/{ToastStack,ActiveModelCard,DevicesPanel,ModelsWorkspace,ModelImportTab,ModelMetaEditor,TrainingDemoTab,WeightFinderTab}.vue`、`web/tests/{console.test.ts,browser.mjs}`）
- [x] 模型导入历史与 AI 找音色续流/控制路由适配：在 `web-adapter/src/routes.rs` 与 `web-adapter/src/finder_proxy.rs` 新增 `GET /api/v1/models/import/history`（支持 `?limit=N`，映射 `DAEMON_MODEL_IMPORT_HISTORY` `0x0131`），并确保 `GET /api/v1/finder/sessions/{id}/stream`（透传 `?after=<seq>` 与 `Last-Event-ID` 且零缓冲）、`POST /api/v1/finder/sessions/{id}/cancel` 与 `POST /api/v1/finder/staging/cleanup-orphans` 完整透传。（`web-adapter/src/routes.rs`、`web-adapter/src/finder_proxy.rs`、`web-adapter/tests/finder.rs`）
- [x] 「AI 找音色」前端状态解耦、自动恢复与续跑交互升级：将找音色会话状态、SSE 订阅与下载轮询提升至页面组件生命周期之外；切换回「AI 找音色」自动恢复进行中或最近活跃会话（保留「新对话」按钮显式开启空白会话）；切换分页、返回控制台或跨端口访问绝不中断后端 Agent 运行并自动重挂实时 SSE 流；卡片下载/安装/提案确认与拒绝统一绑定 `session_id` 并衔接后端自动续跑；模型导入期间保持对话、历史与设置可用，仅冻结新下载与并发安装；支持 XSS 安全的 Markdown 渲染、`max_tool_steps`（默认 `0` 不限制）与国内外源分组设置、孤儿下载缓存清理及最近安装记录展示。（`web/src/{api,contracts,models,useConsole,useFinder,markdown}.ts`、`web/src/components/{ModelsWorkspace,WeightFinderTab}.vue`、`web/tests/{api,console,finder,markdown}.test.ts`）
- [x] 模型导入完成后自动刷新加固：在 `web/src/useConsole.ts` 检测到 `modelImport` 到达 `completed` 时，对 `refreshModels()` 执行短退避重试直至列表包含目标 `model_id`；在 `web/src/components/ModelsWorkspace.vue` 与 `web/src/App.vue` 进入「角色切换」且模型清单非最新时自动触发刷新。（`web/src/useConsole.ts`、`web/src/App.vue`、`web/src/components/ModelsWorkspace.vue`、`web/tests/console.test.ts`）
- [x] 控制台交互精简与头像动态主题：路由模式改用横向三选一分段栏（`#system-route`，直出 / 变声 / 翻译播报）取代下拉框；右侧栏将「变声参数」卡置顶于「设备」卡上方（桌面与移动端一致）；主页角色舞台改为直接点击头像（`.voice-avatar-trigger` 附切换角标）打开快速选角弹窗并移除独立「快速切换」按钮；变声参数采用横向「自动塑形/自动默认 | 手动调参」分段栏，采音与分析期间全卡接管（`.calibrate-takeover`）并精简预览卡为 4 项推荐参数与无索引提示；新增 `web/src/avatarTheme.ts` 基于当前模型头像提取主色并生成亮/暗双主题 WCAG AA 对比度安全的 27 项动态主题 CSS 变量（保持错误/警告语义色不变），配合角色舞台动态雾色流光背景（`.voice-stage-ambient`，尊重 `prefers-reduced-motion`）。（`web/src/App.vue`、`web/src/avatarTheme.ts`、`web/src/components/{ActiveModelCard,ParamsPanel}.vue`、`web/src/styles.css`、`web/tests/{avatarTheme,console}.test.ts`、`web/tests/browser.mjs`）
- [x] 文件转换队列倒序展示与转换期冲突控件禁用：前端 `FilesPanel` 将队列按最新提交/转换优先（倒序）展示，保持后端 FIFO 调度与驱逐不变；`useConsole` 基于 `arbiter.gpu.owner === 'file'`、`arbiter.file_return_pending`、`rvc.stream_kind === 'file'` 及活动文件任务导出 `fileConversionActive` 与 `busyFileModelIds`（并在租约释放后立即刷新队列），转换期间置灰「停止系统」、角色切换入口、「一键试音校准」与变声参数/预设控制、模型导入/找音色安装、被队列引用模型的删除按钮以及服务重启按钮（路由按钮保留等待槽可预约切换，找音色保留对话、权重库管理、历史/设置抽屉与「先存权重库」，仅禁用安装、切换与校准入口）。（`web/src/{contracts,models,useConsole,useFinder}.ts`、`web/src/App.vue`、`web/src/components/{FilesPanel,ActiveModelCard,ModelsWorkspace,ModelImportTab,WeightFinderTab}.vue`、`web/tests/console.test.ts`、`web/tests/browser.mjs`）

当前主线迁移和控制台复核记录见[2026-11-22 报告](../../reports/web-console-20261122/RESULTS.md)。

本文不以现有命令缺口撤销这些需求；完成上述补充前，不把首批路由视为完整 v1 命令面。
