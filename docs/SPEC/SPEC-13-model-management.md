# 模型资产管理（元数据、导入与热重载）

状态：已实现（主机验证与 Jetson 板端实机验收均通过）。2026-12-04 起为待办清单，记法见 [SPEC.md](SPEC.md)。最后更新：2026-12-10。

## 目的与范围

把 RVC 模型的展示元数据（头像与标注）、本地 `.pth`/`.zip` 一键导入转化为完整 Mozart 资产、注册表热重载，以及前端角色展示与线上训练演示页边界收进统一规格。

- 本规格 owns：模型展示元数据 `meta/` 契约、模型导入状态机与安全预检、单入口构建脚本约束、空闲模型删除与热重载编排、线上训练前端演示页隔离边界。
- 不在本轮范围：Hugging Face 在线检索、第三方社区源订阅与远程拉取留待本底座完成后另立规格；真实云端付费训练后端不在本轮范围。

## 领域术语

| 术语 | 定义 |
| --- | --- |
| 模型主键（`model_id`） | 跨模块技术标识（`[a-z0-9][a-z0-9-]{0,63}`），用于目录名、文件前缀、`[[models]]` 与 CLI；不含中文与空白 |
| 展示名（`display_name`） | 面向用户的名称（支持中文），存放在元数据中；缺失时回退 `model_id` |
| 推理配置（`config.json`） | C++ `rvc` 读取的技术契约（采样率、通道数、说话人号、f0、版本），不含展示信息 |
| 展示元数据（`meta/`） | 模型目录下独立可写子目录，保存名称、标签、备注、音域提示、来源标注与头像文件 |
| 模型预设（`presets/`） | [SPEC-11](SPEC-11-preset.md) 定义的五键 RVC 会话参数持久化层，与 `meta/` 互不干扰 |
| 模型导入任务 | 由 `daemon` 单实例托管的一次性离线资产构建流程，把上传权重转化为完整 Mozart 模型并原子发布 |
| 热重载（Registry Reload） | 更新 `mozart.toml` 的 `[[models]]` 后刷新 `rvc` 内存注册表，不中断活动流、不重载共享特征引擎 |
| 线上训练演示页 | 前端独立的静态/交互预览页，用于展示私密定制训练流程，与真实设备状态和模型清单完全隔离 |

## 边界与原则

- 职责归属：`daemon` 是元数据读写、模型导入调度、空闲删除与 `[[models]]` 写回的单一权威；`rvc` 只负责推理与注册表热刷，不解析 `meta/`；`mozart-web-adapter` 保持瘦透传与安全上传/头像流式读取；CLI 与网页共用同一套控制命令。
- 隐藏工具链细节：导入构建依赖离线 Python 导出环境与 `trtexec`，但属于按需触发的一次性离线构建子进程，不进入常驻运行时。前端不暴露 Python、venv、ONNX、`trtexec` 等底层概念与内部路径，只展示用户可理解的阶段进度与可用性提示。
- CLI 快速调用：同一套导入、元数据读写、删除与热重载能力均经 `mozart-ctl` 暴露；底层收拢单一离线构建入口脚本 `tools/model/import_model.py`，供 `daemon` 调用，也可在命令行或无 `daemon` 环境下直接执行。
- 与现有规格分工：资产分层与离线脚本细节归 [SPEC-10](SPEC-10-env.md)，推理侧热刷命令归 [SPEC-03](SPEC-03-rvc.md)，控制面监管归 [SPEC-04](SPEC-04-daemon.md)，HTTP/前端路由归 [SPEC-06](SPEC-06-web.md)，配置键归 [config.md](../config.md)。

## 一、模型元数据与头像契约

### 存储与权限

- 位置：`~/mozart-assets/models/rvc/<model_id>/meta/`，与 `presets/` 并列作为资产树受管可写子目录，保持单个模型目录自包含。
- `daemon` 是唯一写者，写 `meta/info.json` 与替换头像均采用临时文件加 `rename` 原子落盘；拒绝目录内符号链接与路径穿越。
- 兼容老模型：缺少 `meta/` 或 `meta/info.json` 不报错，读视图回退为 `display_name = model_id`、空标签、空备注与无头像（前端仅在有有效头像图片时展示，无图或加载失败时不渲染占位头像）。

### `meta/info.json` 字段

```json
{
  "version": 1,
  "display_name": "示例角色",
  "tags": ["动漫", "48k"],
  "note": "适合女声或轻柔中音",
  "voice_hint": "female",
  "source": "自备素材导入",
  "avatar": {
    "file": "avatar.webp",
    "mime": "image/webp",
    "sha256": "<hex>"
  },
  "updated_at": "2026-12-04T12:00:00Z"
}
```

| 字段 | 类型 | 约束 | 说明 |
| --- | --- | --- | --- |
| `version` | int | 固定 `1` | 不识别版本读时报错，不静默覆盖 |
| `display_name` | string | 可选，裁剪后 ≤ 64 字符 | 为空时展示层回退 `model_id` |
| `tags` | array<string> | 可选，≤ 8 项，单项 ≤ 24 字符 | 自动去首尾空白与去重 |
| `note` | string | 可选，≤ 200 字符 | 切换卡片的简短标注或备注 |
| `voice_hint` | string | 可选，枚举 `female` / `male` / `child` / `neutral` / 空 | 音域或声线提示 |
| `source` | string | 可选，≤ 120 字符 | 来源或作者标注 |
| `avatar` | object / null | 可选 | `file` 必须为纯文件名（如 `avatar.png` / `avatar.jpg` / `avatar.webp`），单张 ≤ 2 MiB，服务端校验真实魔数 |
| `updated_at` | string | RFC 3339 UTC | 由 `daemon` 写入 |

### 编辑与热生效语义

- 导入时可附带初始元数据与头像；任意已注册模型（含历史老模型）均可在运行中随时编辑资料、上传新头像或清除头像。
- 修改元数据与头像不涉及 `rvc` 进程，不中断实时变声或文件任务，写入成功后下次查询即生效。
- `DAEMON_MODEL_LIST` 在透传 `rvc` 返回的 `id` / `exists` / `loaded` 基础上，由 `daemon` 叠加每个模型的 `meta` 摘要（`display_name`、`tags`、`note`、`voice_hint`、`source`、`avatar_version`）以及可读能力摘要（`sample_rate`、`has_realtime`、`has_file`、`has_sculptor`）。

## 二、模型导入流水线（`.pth` / `.zip` → 完整资产）

### 输入形式与 `model_id` 规则

- 支持三种输入组合：
  1. 单个 `.pth` 文件；
  2. `.pth` 与可选 `.index` 文件组合；
  3. 单个 `.zip` 压缩包（内部包含 `.pth`，可选 `.index`、可选符合 [SPEC-03](SPEC-03-rvc.md) 契约的 `sculptor.onnx` / `sculptor.json` 与头像图）。
- 提交时可同时附带元数据字段与独立头像文件（表单独立上传的头像优先于压缩包内附图）。
- `model_id` 来源：
  - 前端选定文件后，自动从文件名提取英文与数字生成可读默认 slug（如 `Frieren_40k.zip` → `frieren-40k`）；若无可用 ASCII 字符，生成 `voice-<YYYYMMDD>-<4位随机码>` 并避开已有模型 ID。
  - 默认 ID 放在可折叠高级区供用户按需修改，普通用户无需手填即可直接提交。
  - `daemon` 入口统一校验 `model_id` 符合 `^[a-z0-9][a-z0-9-]{0,63}$`；若与现有 `[[models]]` 或目标目录重名，**拒绝覆盖**（返回 `InvalidArgument`），要求换新 ID 或先显式删除空闲旧模型。

### 停服前预检与安全底线

全部预检在暂停业务服务之前完成，不合法当场拒绝，不中断音频服务：

1. **工具链与空间检查**：确认配置或约定目录的构建环境可用，且资产目标磁盘剩余空间 `≥ 2 GiB`。
2. **体积与解压防炸弹**：上传总大小受 `[model_import].max_upload_bytes` 限制（默认 `512 MiB`）；`.zip` 解压累计字节上限 `1 GiB`、文件数上限 `256`；拒绝绝对路径、路径穿越（`..`）与任何符号链接；忽略 `__MACOSX/` 与系统隐藏文件。
3. **权重唯一性**：输入展开后必须**恰好包含 1 个 `.pth`** 且**至多 1 个 `.index`**；0 个或多个 `.pth` 直接拒绝，不猜测合集包中的目标文件。
4. **安全反序列化与格式校验**：离线探针读取 `.pth` 时默认强制 `torch.load(..., map_location="cpu", weights_only=True)` 防止 pickle 代码执行，在低权限受限子进程运行；强制校验 `version == "v2"` 且 `f0 == 1`，不满足立刻拒绝并清理暂存目录。

### 产物范围与原子发布

导入采用**单一路线一步到位**，不引入半成品补编译状态。所有产物先在隔离暂存目录（位于目标 `models_dir` 同文件系统下的受管隐藏暂存区，保证原子 `rename`）生成并通过校验：

1. 由 `.pth` 自动推导生成 `config.json`（含 `sampling_rate`、`emb_channels`、`spk.id`、`f0`、`version`）。
2. 调用现有导出逻辑生成离线动态 `<id>.onnx` 与实时固定形状 `<id>-front.onnx`、`<id>-decoder.onnx`（严格引用 `tools/model/realtime_chain_params.json` 单一来源）。
3. 调用本机 `trtexec` 编译离线动态 `<id>.engine`（按 `file_chain_tiers.json` 默认档）与实时 `<id>-front.engine`、`<id>-decoder.engine`（不重编共享 HuBERT / RMVPE 引擎）。
4. 复制可选 `<id>.index`、处理 Sculptor 资产（见下条自动装配策略），并生成 `meta/info.json` 与可选头像。
5. 全步通过后原子 `rename` 到成品目录 `~/mozart-assets/models/rvc/<id>/`，再由 `daemon` 在 `toml_lock` 下追加 `[[models]]` 并完成注册表生效；任一步失败或取消，彻底删除暂存目录，不留脏目录。

**Sculptor 自动装配策略（零额外 GPU 编译，遵守 [SPEC-03](SPEC-03-rvc.md) 不静默猜参不变量）**：

1. **自带成对优先**：若上传压缩包已成对内置合法的 `sculptor.onnx` 与 `sculptor.json`，原样保留不覆盖。
2. **显式参数或声线基线派生**：若未自带成对资产，则按以下顺序决定是否生成 `sculptor.json`：
   - `ModelImportSubmitRequest` 携带可选 `sculptor_params`（`gender ∈ {+1, -1}`、`target_f0 > 0`、`target_f0_std ≥ 0`、`softness ∈ [0, 1]`，均为有限数，入口严格校验）时，原子写入对应 `sculptor.json`。
   - 否则若提供 `meta.voice_hint`（`female` / `male` / `child` / `neutral`），由 `tools/model/import_model.py` 单一来源基线表 `VOICE_HINT_SCULPTOR_DEFAULTS` 派生并写入 `sculptor.json`：`female`（`+1`、`230.0`、`2.6`、`0.70`）、`male`（`-1`、`122.0`、`2.5`、`0.35`）、`child`（`+1`、`265.0`、`2.8`、`0.78`）、`neutral`（`+1`、`175.0`、`2.4`、`0.55`）。
   - 两者均未提供时，**不编造** `sculptor.json`，也不链接引擎（保留 [SPEC-03](SPEC-03-rvc.md) 缺失报错语义）。
3. **共享引擎相对符号链接**：凡自动生成 `sculptor.json` 时，`tools/model/import_model.py` 按序扫描兼容的共享 `sculptor.onnx`——优先检查 `<models_dir>/_shared/sculptor.onnx`（及 `<models_dir>/sculptor.onnx`），其次按字典序扫描 `<models_dir>` 下普通非符号链接同级模型目录，并校验固定输入形状与当前 `front_frames` / `emb_channels` 一致。命中兼容源后，以 `--final-dir`（目标成品目录 `models_dir/<model_id>`）为基准计算并在暂存目录创建相对符号链接 `sculptor.onnx`（若源目录存在同级普通非符号链接 `sculptor.engine`，一并创建相对符号链接），确保暂存区原子 `rename` 到成品目录后符号链接持续有效且零额外 GPU 编译耗时；若未找到兼容共享源，不阻断模型导入，已写入的 `sculptor.json` 仍可立即支持 `5 s` `RVC_CALIBRATE`。

### 8 GB 内存仲裁、进度、取消与历史

- **单实例串行**：同一时刻仅允许 1 个活跃导入任务；已有导入在跑，或文件转换任务占用 GPU / 正在归还 GPU 时，新提交返回 `Busy`。
- **显式确认与按需停服（保留 `mozart-finder` 在线）**：
  - 网页点击提交前必须弹出明确提示：“导入并适配本机需要暂停实时音频、变声与语音服务数分钟，完成后自动恢复”，经用户确认后发送请求（CLI 交互终端同理，支持 `--yes` 跳过确认）。
  - 预检通过进入构建前，`daemon` 记录导入前 `services_active`，调用既有 `services_stop` 逻辑仅停止重型推理与音频业务子服务（`pre`、`enhance`、`rvc`、`asr`、`tts`、`bridge`、`llama-server`）以释放 GPU 与内存；停服失败则中止导入并返回原因。
  - 导入期间 `daemon`、`mozart-web-adapter` 与 `mozart-finder` 均保持在线，`daemon` 不因导入活跃而阻塞 `DAEMON_FINDER_WAKE`（`0x012F`）；导入期间拒绝业务路由/切模/文件提交与 `services start`（返回 `Busy`），`mozart-finder` 则仅冻结新的权重下载与并发安装提交，保持 AI 对话、检索、历史与状态查询可用。
- **状态、进度映射与装后就绪核验**：
  - `daemon` 维护导入状态快照（并在 `GetStatus.model_import` 暴露摘要）：`state`（`idle` / `running` / `cancelling` / `completed` / `failed` / `cancelled`）、`job_id`、`model_id`、`display_name`、`stage`、`percent`、`error`。
  - 内部阶段按序推进：`preflight` → `stopping_services` → `exporting` → `compiling_realtime` → `compiling_file` → `publishing` → `restoring_services`。前端将技术阶段映射为简明用户文案（如“检查模型文件”→“暂停音频服务”→“适配本机运行环境”→“载入并恢复服务”），不暴露底层工具名。
  - 恢复服务或注册表热重载后，`daemon` 必须充分等待 `rvc` 引擎就绪（专用装后就绪超时预算 `≥ 30 000 ms`）并核验目标 `model_id` 确实出现在 `rvc` 上报的模型清单中，确认后才标记 `completed`；若 `rvc` 未能按期就绪或清单中缺少目标模型，须记录明确失败/诊断原因，不得静默回报 `completed`。
- **取消与自动恢复**：
  - 支持运行中取消：`daemon` 向构建子进程组发 `SIGTERM`，宽限 `5 s` 后 `SIGKILL`，等待退出并删除暂存目录。
  - 无论导入成功、失败还是取消，只要导入前 `services_active == true`，收尾阶段自动调用 `services_start` 恢复业务服务；恢复失败记入 `degraded` 原因并明确回报，不伪装成功。
- **持久化有界导入历史**：
  - 每次导入任务到达终态（`completed` / `failed` / `cancelled`，含批编译中的逐条记录）后，`daemon` 原子持久化写入状态目录的 `model-import-history.json`，按时间倒序有界保留最近 `50` 条记录，重启 `daemon` 后仍可查询。
  - 每条记录包含 `job_id`、`batch_id`（可选）、`model_id`、`display_name`（可选）、`item_id`（可选，关联原料工作区条目）、`state`、`stage`、`failure_class`（可选）、`error`（可选）、`log_tail`（可选，失败或取消时截取经脱敏的导入日志末尾片段，约最近 `20` 行且 `≤ 2 KB`）、`started_unix_ms` 与 `finished_unix_ms`。

### 工具链配置与单入口脚本

- 可选配置段 `[model_import]` 见 [config.md](../config.md#model_import可选)；未显式配置路径时按 [SETUP.md](../SETUP.md) 约定位置探测。
- 工具链缺失或不可用时，不影响主运行时启动；`GetStatus.model_import.available = false` 并附内部诊断原因（写入日志与 CLI，网页端仅给简明提示“当前设备未就绪模型导入功能”）。
- 仓库 `tools/model/import_model.py` 作为唯一离线构建入口，封装“预检 `.pth` → 生成 `config.json` → 调现有导出与 `trtexec` 编译 → 输出 JSON 阶段行到 stdout”，同时供 `daemon` 子进程与命令行直接使用，避免两套脚本逻辑分叉。

## 三、注册表热重载与空闲模型删除

### 注册表热重载

- 维持 `mozart.toml` 的 `[[models]]` 为模型注册单一权威，不破坏手写注册项与外部路径模型。
- 新增控制命令 `RVC_RELOAD_REGISTRY`（`0x0309`，详契约见 [SPEC-03](SPEC-03-rvc.md)）：`daemon` 在更新 `[[models]]` 与内存生效配置后，若 `rvc` 正在运行则发送最新 `type = "rvc"` 清单；`rvc` 在控制锁内替换 `ModelManager::registry_`，清理缓存中已移除且未在用的条目，**不中断当前实时流，不重载共享 HuBERT / RMVPE 引擎**。
- 导入完成并重新拉起 `rvc` 时，新进程直接读取最新 `mozart.toml`；在未停服场景（如删除空闲模型或手动新增目录后执行 `mozart-ctl model reload`），通过 `RVC_RELOAD_REGISTRY` 即时生效。

### 空闲模型删除

- 删除模型前，`daemon` 在 `transition` 锁内校验：
  1. 目标模型不得为当前已加载模型、`[rvc].model_id` 当前生效目标或活动流使用中模型；
  2. 目标模型不得被文件队列中 `queued` / `processing` / `cancelling` 任务引用；
  3. 导入任务运行中拒绝删除。
- 校验通过后：先从 `mozart.toml` 的 `[[models]]` 原子移除并经 `RVC_RELOAD_REGISTRY` 通知 `rvc`；随后仅当模型路径位于受管 `models_dir` 子目录内（确认非符号链接、无穿越）才删除磁盘目录；指向 `models_dir` 之外的自定义外部路径只摘除注册表条目，不删除外部目录，并在响应中说明。

## 四、控制面、CLI 与 HTTP 契约

### 控制命令（`core/include/mozart/ctl.h`）

| 命令 | 号 | 请求体 | 成功 `data` |
| --- | --- | --- | --- |
| `DAEMON_MODEL_META_GET` | `0x0126` | `{"model_id"}` | `{"model_id","meta":{...}}` |
| `DAEMON_MODEL_META_SET` | `0x0127` | `{"model_id","display_name"?,"tags"?,"note"?,"voice_hint"?,"source"?,"avatar_path"?,"clear_avatar"?}` | `{"model_id","meta":{...}}` |
| `DAEMON_MODEL_IMPORT_SUBMIT` | `0x0128` | `{"source_path","index_path"?,"model_id"?,"item_id"?,"meta"?,"avatar_path"?,"tier"?,"sculptor_params"?,"confirm_stop_services":true}` | `{"job_id","model_id","state"}` |
| `DAEMON_MODEL_IMPORT_STATUS` | `0x0129` | `{}` | `ModelImportStatus` |
| `DAEMON_MODEL_IMPORT_CANCEL` | `0x012A` | `{"job_id"?}` | `{"job_id","state"}` |
| `DAEMON_MODEL_REMOVE` | `0x012B` | `{"model_id"}` | `{"model_id","deleted_files":bool}` |
| `DAEMON_MODEL_RELOAD` | `0x012C` | `{}` | `{"count":u32}` |
| `DAEMON_MODEL_AVATAR_FETCH` | `0x012D` | `{"model_id"}` | `{"model_id","avatar_path","mime","sha256"}`（仅同机适配器打开，不向 HTTP JSON 透出绝对路径） |
| `DAEMON_MODEL_IMPORT_HISTORY` | `0x0131` | `{"limit"?:u32}` | `{"records":[ModelImportHistoryRecord]}`（按时间倒序，最近至多 `50` 条） |
| `RVC_RELOAD_REGISTRY` | `0x0309` | `{"models":[{"id","path"}]}` | `{"count":u32}` |

### CLI 快速调用（`mozart-ctl`）

沿用 [SPEC-04](SPEC-04-daemon.md) 瘦客户端、`--json` 与退出码契约：

```bash
mozart-ctl model import <pth或zip路径> [--index <路径>] [--id <model_id>] \
    [--name <展示名>] [--tag <标签>]... [--note <备注>] \
    [--voice-hint <female|male|child|neutral>] [--source <来源>] \
    [--avatar <图片路径>] [--tier <compact|balanced|large|max>] [--yes]
mozart-ctl model import-status
mozart-ctl model import-history [--limit <N>]
mozart-ctl model import-cancel
mozart-ctl model meta get <model_id>
mozart-ctl model meta set <model_id> [--name <展示名>] [--tag <标签>]... [--note <备注>] [--voice-hint <值>] [--source <来源>]
mozart-ctl model avatar set <model_id> <图片路径>
mozart-ctl model avatar clear <model_id>
mozart-ctl model remove <model_id> [--yes]
mozart-ctl model reload
```

### HTTP 路由（`/api/v1`，归 `mozart-web-adapter`）

| 方法与路径 | 说明 | 映射命令 |
| --- | --- | --- |
| `GET /models` | 既有端点，扩展返回每个模型的 `meta` 与能力摘要 | `DAEMON_MODEL_LIST` |
| `GET /models/{id}/meta` | 读取单模型完整元数据 | `DAEMON_MODEL_META_GET` |
| `PUT /models/{id}/meta` | 更新展示名、标签、备注、音域、来源 | `DAEMON_MODEL_META_SET` |
| `PUT /models/{id}/avatar` | `multipart/form-data` 上传头像（≤ 2 MiB），适配器流式落临时文件后提交 | `DAEMON_MODEL_META_SET` |
| `DELETE /models/{id}/avatar` | 清除模型头像 | `DAEMON_MODEL_META_SET` |
| `GET /models/{id}/avatar` | 流式返回头像二进制，带 `Content-Type` 与 `ETag`（配合 `?v=<sha256>` 缓存） | `DAEMON_MODEL_AVATAR_FETCH` |
| `POST /models/import` | `multipart/form-data` 上传 `.pth`/`.zip`、可选 `.index`/头像与元信息，返回 `202` | `DAEMON_MODEL_IMPORT_SUBMIT` |
| `GET /models/import` | 查询导入可用性与当前/最近任务状态 | `DAEMON_MODEL_IMPORT_STATUS` |
| `GET /models/import/history` | 查询持久化模型导入历史（可选 `?limit=N`，`1..=50`，默认 `20`） | `DAEMON_MODEL_IMPORT_HISTORY` |
| `POST /models/import/cancel` | 取消进行中的导入任务 | `DAEMON_MODEL_IMPORT_CANCEL` |
| `DELETE /models/{id}` | 删除空闲模型 | `DAEMON_MODEL_REMOVE` |
| `POST /models/reload` | 触发注册表热重载 | `DAEMON_MODEL_RELOAD` |

上传临时文件的独占目录、所有权回收与不透出本机绝对路径规则均复用 [SPEC-06](SPEC-06-web.md#四文件上传与下载)。

## 五、前端展示与线上训练演示页边界

### 页面布局与模型切换

- **不新增顶栏导航**：保持现有顶栏（标题与状态、启动/停止系统、刷新、硬件资源、主题切换）不变。
- **主页左侧上方放「当前模型」角色舞台卡片**：主页只展示**当前正在使用的这 1 个模型**（大尺寸可点击头像附切换角标、大号展示名、`model_id` 与简短备注，配合随当前头像主色动态渲染的柔和流光背景，不堆砌标签徽章；导入进行中显示简洁进度提示），直接点击头像即可在主页原地打开快速选角弹窗（支持搜索、头像预览与 `PUT /api/v1/model` 一键切换），不离开控制台且保障首屏聚焦实时字幕与文件转换。
- **卡片旁设入口按钮跳转至独立模型整页**：保留「切换 / 管理」「AI 找音色」「导入」「定制训练」四个跳转按钮；点击任一按钮后进入**占满主内容整页的独立模型视图**（顶栏保留状态与启停，隐藏主页字幕、文件转换与右侧控制栏，页顶带「返回控制台」按钮与分页切换）：
  - 「角色切换」：以大尺寸头像、大号展示名与备注为主的多列角色卡片列表（不堆砌标签徽章，但保留按名称/ID/标签/备注搜索）、一键切换、就地编辑资料/头像与空闲模型删除；
  - 「AI 找音色」：AI 开源权重检索与原料工作区视图（见 [SPEC-14](SPEC-14-weight-finder.md)）；
  - 「导入与管理」：拖拽上传 `.pth` / `.zip`（加可选 `.index` 与头像）、填写展示名与标注、折叠高级区可改自动生成的 `model_id`、提交前明确停服提示确认弹窗、用户友好导入进度条与取消按钮、已登记角色管理；
  - 「定制训练」：线上训练前端演示页。
- **主页右侧栏保持聚焦**：在主控制台视图继续保留路由模式横向切换栏与翻译开关、条件展开的播报设置、置顶的当前模型变声参数（`ParamsPanel`）、设备与麦克风调校以及系统服务状态。

### 线上训练前端演示页边界

- 定位为纯前端展示页面，用于演示“用户自备音频 → 按 Mozart 配方轻量定制 → 仅限个人设备配置、不公开分发”的业务闭环。
- 必须带清晰「演示预览」标识，**不发任何真实后端写请求，不改写 `daemon` 状态，绝不向真实模型列表注入假角色**（遵守 [SPEC-06](SPEC-06-web.md) 不模拟真实设备运行状态原则）。
- 交互流程保持克制轻量：
  1. 选择本地音频（仅浏览器本地读取文件名与时长，不上传）或填入示例素材，勾选“素材自备、产物仅限个人设备配置且不分发”声明；
  2. 选择 Mozart 目标档位与轻量付费套餐卡片；
  3. 触发简化版训练进度演示（粗粒度状态与进度条，不堆砌细节日志，支持一键快进与重置）；
  4. 展示私有交付提示，并提供快捷按钮跳转至「导入与管理」分页体验真实的本地 `.pth`/`.zip` 导入。

## 六、实现与验收待办

### 1. 协议与推理侧热重载（core / rvc）
- [x] 在 `core/include/mozart/ctl.h`、`core/src/ctl.rs` 与 `core/src/ctl/schema.rs` 新增 `0x0126`–`0x012D`、`0x0309` 命令号与请求/响应 schema，补充 `[model_import]` 配置解析与校验。（`core/src/model_meta.rs`、`core/src/config.rs`、`tests/test_control_contract.cpp`）
- [x] 在 `rvc/src/rvc/model_loader.cpp` 与 `rvc/control/stream_session.cpp` 实现 `RVC_RELOAD_REGISTRY`（控制锁内原子替换 `registry_`、保留活动流与共享特征引擎、锁外清理已移除或路径变更的空闲缓存），补 C++ 单元测试与协议回归。（`tests/test_rvc_control.cpp`）

### 2. 单入口离线导入脚本（tools/model）
- [x] 新增 `tools/model/import_model.py`：实现 `.zip` 安全解压、单 `.pth` 校验、`weights_only=True` 安全探测与 RVC v2+f0 校验、自动生成 `config.json`、串行调用现有离线/实时导出与 `trtexec` 编译、结构化 JSON 阶段输出与退出码，补主机单元测试（含坏包、路径穿越、非 v2/无 f0 拒载用例）。（`tools/model/import_model.py`、`tools/model/test_import_model.py`）

### 3. 元数据、导入托管与删除编排（daemon / ctl）
- [x] 实现 `daemon` 模型元数据 `meta/` 读写与头像校验（`info.json` 原子写、魔数与大小校验、老模型缺省回退），在 `DAEMON_MODEL_LIST` 叠加 `meta` 与能力摘要，并实现空闲模型删除与 `DAEMON_MODEL_RELOAD`。（`daemon/src/model_meta.rs`、`daemon/src/server.rs`、`daemon/tests/model_meta.rs`）
- [x] 实现 `daemon` 单实例模型导入托管：停服前预检、与文件队列/活动导入互斥、自动 `services_stop` 释放内存、子进程组取消与暂存清理、原子发布与 `[[models]]` 写回、结束后按原状自动 `services_start` 恢复。（`daemon/src/model_import.rs`、`daemon/tests/model_import.rs`）
- [x] 实现空闲模型删除与 `DAEMON_MODEL_RELOAD`，在 `mozart-ctl` 补齐 `model import / import-status / import-cancel / meta / avatar / remove / reload` 子命令与主机集成测试（使用桩脚本覆盖成功、失败、取消、停服恢复与热重载）。（`ctl/src/main.rs`、`ctl/tests/cli.rs`）

### 4. HTTP 适配与前端控制台（web-adapter / web）
- [x] 在 `web-adapter` 新增元数据、头像上传/流式下载、模型导入上传、状态查询、取消、删除与重载路由，严格隔离本机路径并复用上传临时目录回收机制，补适配器集成测试。（`web-adapter/src/routes.rs`、`web-adapter/src/uploads.rs`、`web-adapter/tests/models.rs`、`web-adapter/tests/daemon.rs`）
- [x] 重构前端模型入口与独立模型整页（不加顶栏）：主页左侧上方以紧凑卡片展示当前在用模型（头像、标注与能力）并附「切换/管理」「导入」「定制训练」跳转按钮；点击进入占满主内容整页的独立模型视图（带「返回控制台」与三分页切换），支持头像展示、资料/头像编辑、角色搜索切换、`.pth`/`.zip` 导入表单（自动生成可读 `model_id`、折叠改名、提交前显式停服确认弹窗、屏蔽底层工具链文案的进度条与取消）、空闲删除与线上训练前端演示页，补前端单测与浏览器回归。（`web/src/contracts.ts`、`web/src/api.ts`、`web/src/models.ts`、`web/src/useConsole.ts`、`web/src/App.vue`、`web/src/components/ActiveModelCard.vue`、`web/src/components/ModelsWorkspace.vue`、`web/src/components/ModelImportTab.vue`、`web/src/components/ModelMetaEditor.vue`、`web/src/components/ModelAvatar.vue`、`web/src/components/TrainingDemoTab.vue`、`web/tests/api.test.ts`、`web/tests/console.test.ts`、`web/tests/browser.mjs`）
- [x] 主页角色舞台大卡与快速选角弹窗：放大主页与模型页头像及展示名，增强舞台氛围层次感；在主页 `ActiveModelCard` 提供「快速切换」弹窗直接切换模型（含搜索与状态锁定，不遮挡首屏实时字幕）。（`web/src/components/ActiveModelCard.vue`、`web/src/components/ModelsWorkspace.vue`、`web/src/App.vue`、`web/src/styles.css`、`web/tests/console.test.ts`、`web/tests/browser.mjs`）

### 5. 板端实机验收
- [x] Jetson 实机跑通单 `.pth` 与 `.zip` 端到端导入（验证停服腾内存无 OOM、完整离线/实时 `.engine` 生成、自动恢复服务与立即 `model use` 变声及文件转换）。
- [x] Jetson 实机验证老模型补头像/改展示名/加标签实时生效不断流、运行中删除空闲模型热重载、删除在用模型明确拒绝，以及 CLI 与网页操作状态一致。

### 6. 导入保活、历史持久化与装后核验加固
- [x] 导入编译期间保留 `mozart-finder` 在线：仅停止重型业务子服务（`pre`、`enhance`、`rvc`、`asr`、`tts`、`bridge`、`llama-server`），`daemon` 不阻塞 `DAEMON_FINDER_WAKE`（`0x012F`），由 `mozart-finder` 冻结新下载与并发安装提交。（`daemon/src/finder.rs`、`daemon/src/model_import.rs`、`daemon/src/server.rs`、`daemon/tests/finder_and_batch.rs`；注：已通过板端集成测试，真实 GPU 编译装机未在本次线上实测中重跑以免改动在用模型）
- [x] 持久化有界模型导入历史：`core/include/mozart/ctl.h`、`core/src/ctl.rs` 与 `core/src/ctl/schema.rs` 新增 `DAEMON_MODEL_IMPORT_HISTORY`（`0x0131`）及 `ModelImportSubmitRequest.item_id`；`daemon/src/model_import.rs` 原子落盘最近 `50` 条终态记录（含脱敏 `log_tail` 与时间戳）并在重启后恢复；`web-adapter/src/routes.rs` 暴露 `GET /api/v1/models/import/history`（支持 `?limit=N`），`ctl/src/main.rs` 补齐 `model import-history`。（`daemon/tests/model_import.rs`、`web-adapter/tests/finder.rs`、`ctl/tests/cli.rs`）
- [x] 修复装后 `rvc` 就绪核验与前端模型刷新：装后恢复/热重载阶段充分等待 `rvc` 引擎就绪（`≥ 30 000 ms`）并核验目标 `model_id` 出现在 `rvc` 清单中再标记 `completed`；前端在导入完成后对 `refreshModels()` 做短退避重试，并在进入「角色切换」时按需刷新。（`daemon/src/model_import.rs`、`daemon/tests/model_import.rs`、`web/src/useConsole.ts`、`web/src/App.vue`、`web/src/components/ModelsWorkspace.vue`、`web/tests/console.test.ts`；注：`rvc` 装后核验已通过板端集成测试，真实 GPU 编译装机未在本次线上实测中重跑以免改动在用模型）

### 7. Sculptor 自动装配（Automatic Sculptor Provisioning）
- [x] 在 `core/src/ctl/schema.rs` 新增 `SculptorParamsInput` 校验结构（`gender: +1|-1`、`target_f0 > 0`、`target_f0_std ≥ 0`、`softness ∈ [0, 1]`）并扩展 `ModelImportSubmitRequest.sculptor_params`；`daemon/src/model_import.rs` 入口校验并向 `tools/model/import_model.py` 透传 `--sculptor-json-data`、`--voice-hint`、`--shared-sculptor-dir` 与 `--final-dir`；`tools/model/import_model.py` 实现三分支优先级（自带成对保留 → `sculptor_params` 或 `VOICE_HINT_SCULPTOR_DEFAULTS` 四声线基线派生 `sculptor.json` 并按 `--final-dir` 基准相对符号链接兼容共享 `sculptor.onnx`/`sculptor.engine` 保证原子 `rename` 后持续有效 → 均缺省时不编造），补齐 Python 与 Rust 单测。（`core/src/ctl/schema.rs`、`tools/model/import_model.py`、`tools/model/test_import_model.py`、`daemon/src/model_import.rs`、`daemon/tests/model_import.rs`）
- [x] 前端本地导入页在「基础资料」主区展示音域提示选择器并补充一行辅助说明（“选择声线后将自动配置 Sculptor 自动塑形与试音校准参数”），引导手动上传 `.pth` 时自动装配 Sculptor 与 `5 s` 试音校准参数。（`web/src/components/ModelImportTab.vue`、`web/tests/console.test.ts`）
