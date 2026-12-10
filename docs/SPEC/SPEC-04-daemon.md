# daemon：入口与控制面

状态：讨论中。2026-11-15 起为待办清单，`[x]` 已实现、`[ ]` 未实现，记法见 [SPEC.md](SPEC.md)。最后更新：2026-12-10。

## 职责

配置、生命周期、资源仲裁、文件任务与 Unix 控制面。网页 HTTP/SSE 适配器的边界见下文已确认条款。

## 已确认决策（摘要）


- CLI 用 clap + serde_json 实现，`mozart-ctl` 独立 crate，与 daemon 共用 core 协议定义；网页适配器经控制 socket 接入，进程监管归 daemon（方案 1）。
- CLI 普通请求、配置写入与启动停止的截止时间计算已提取为共用逻辑供适配器复用；保持现有 CLI 预算，不因增加 HTTP 层缩短控制请求时间。
- 模式名与状态字段已统一；端口集中配置（`core/src/config.rs`）。
- Web 适配器归 daemon 统一监管（方案 1）：`Role::Web` 读 `[process].web_bin` 与可选 `[web]`，随 daemon 拉起、崩溃退避重启、`PDEATHSIG` 孤儿防护、日志落 `run_dir/logs/web.log`；`GetStatus.processes` 上报 `web`，支持 `restart web`；daemon 自身仍不内置 HTTP。
- 停服超时收尾：超时只记降级原因并回 Internal，业务进程晚停完后由 `poller` 补做收尾，清运行时快照与业务生命周期留下的持久降级原因；`services start` 走同一收尾并重置 `restore.speech_stop`；停服期间 `config set rvc.*` 只更新生效配置，不打已停的 rvc。
- 停服期准入与竞态收口：`file submit` 在 `submit_lock` 内先校验停服回 NotReady（带与不带 `model_id` 一致），排队任务保留；停服校验统一读 `transition` 锁内 `state.services_active`。
- 业务角色集合单一来源：`Role::ALL` + `Role::is_business` 定义业务边界，监管拉起与停服判定都按角色取进程信息。
- （测试）已删除 web-adapter 测试的恒真断言与只为它保留的 `Harness.config` 字段。

## 已确认

- daemon 是独立进程；基础链路共三个进程：daemon（Rust）、音频进程（Rust）、推理进程（C++）。daemon 不在音频数据路径上，不影响实时延迟。
- daemon 拥有 C++ 推理进程的生命周期：启动、监控、崩溃重启；重启后重发 `Hello` / `LoadModel` / `StartStream`。（`daemon/src/supervisor.rs`）
- daemon 是 C++ 控制消息的唯一发送方；音频进程不参与 C++ 控制面。
- daemon 决定模式与路由策略；音频进程只执行切换、淡变和静音，不在热路径上做决策。
- v1 的 daemon 不含 HTTP/SSE；对外接口推迟到语言与前端模块。
- 控制面形式：daemon 单一权威 + Unix 控制 socket + CLI 瘦客户端（`mozart-ctl`）。CLI 只把命令翻译成控制消息，决策全在 daemon；程序集成直连 socket 用同一协议。网页接口作为独立 HTTP 适配器客户端接入，daemon 自身不起 HTTP；后续硬件控制复用同一协议与权威。
- 以 CLI 为统一启动入口，拉起 daemon 与各服务，便于 pipeline 封装。
- CLI 设计范式（参考 clig.dev 与 git plumbing/porcelain）：名词-动词语法 `mozart-ctl <对象> <动作>`，加整机聚合动词（up/down/status）。CLI 零决策，只解析、组消息、发 socket、格式化回复。（`ctl/src/main.rs`）
- 输出契约：stdout 放数据、stderr 放日志与错误；`--json` 的 schema 是稳定机器契约，人读输出可变；退出码分类（成功 / 连接失败 / 参数错 / 拒绝 / 超时）。（`ctl/src/main.rs`，退出码 0/1/2/3/4/5）
- 标志用全名，常用才给短名；非终端不出颜色与动画（认 `NO_COLOR`）；改状态要告知，危险操作确认或 `--force`，命令幂等。
- 启动方式：CLI 直接 spawn 控制 daemon；daemon 拉起并监管 pre、rvc 等服务进程。不依赖 systemd，systemd 部署留到流水线阶段再议。daemon spawn 子进程时传 `--socket`（控制面）与 `--config`（同一 TOML），子进程各读自己的配置段。（`daemon/src/supervisor.rs`）
- `--config` 传的是 daemon 自己解析出的 TOML 路径；内置默认启动（无配置文件）时不传，子进程按同一解析顺序得到同一默认值。（`daemon/src/supervisor.rs:350-354@de99e3c`）
- 部署布局：所有运行时二进制安装到 `~/mozart-runtime/bin`，daemon 按自身可执行文件同目录解析 pre/rvc（`process.*_bin` 为裸名时）；rvc 的 CMake 产物复制到同一目录，或用 `MOZART_RVC_BIN` 指绝对路径。目录规范见 [SETUP.md](../SETUP.md)。（`core/src/config.rs:211@81300ac`）
- 控制与内部 socket 固定在 `run_dir`（默认 `/run/mozart`）：`daemon.sock`、`pre.sock`、`rvc.sock`、`asr.sock`、`bridge.sock`、`tts.sock`、`llama.sock`，以及按配置/按需启用的 `enhance.sock`、`enhance-audio.sock`、`finder.sock`；daemon 用 `daemon.lock` 独占实例。运行目录与 `run_dir/logs` 统一由 `ctl` 与 `daemon` 经共用入口收敛为 `0700`，避免默认 `umask 0002` 放宽目录权限。（`core/src/config.rs`）
- daemon 平面命令：`Hello`、`GetStatus`、`RouteSet`、`MuteSet`、`Shutdown`。配置读 TOML：`--config` > `MOZART_CONFIG` > `./mozart.toml` > 内置默认；`MOZART_RUN_DIR`、`MOZART_PRE_BIN`、`MOZART_RVC_BIN`、`MOZART_DAEMON_BIN`、`MOZART_POLL_INTERVAL_MS` 覆盖。（`daemon/src/server.rs`）
- 配置持久化（模型甲）：TOML 是持久基线，运行时改动不自动写 TOML；只有显式写回动作（`config set` / `config save`）写 TOML，原子写。用户手改 TOML 随意，不做防冲突保护；手改在重启时被读取。（toml_edit 原子写）
- 运行时状态文件：daemon 在持久数据目录（默认 `~/.local/state/mozart/`，`MOZART_STATE_DIR` 可覆盖）维护 `state.json`，当前记录字幕开关的运行时覆盖（`bridge.translate_enabled` / `bridge.speech_enabled`）；`config set rvc.*` 与 `preset use` 直接写 TOML 基线并经 `SetParams`（或旋钮变化时 `StopStream`→`StartStream`）下发，不进 `state.json`。每次改动先更新内存覆盖再原子写盘（临时文件 + rename）；写盘失败只记 `degraded` 不阻断命令，桥重启仍由内存覆盖恢复，仅 daemon 自身重启失去未落盘更改。启动时读 TOML 基线叠加运行时状态，得到生效配置再拉起服务下发（字幕开关覆盖待桥就绪后下发一次；`Poller` 在桥进程重启且 pid 变化时重新从内存状态覆盖下发）。运行时状态文件是存档快照，不是第二份活权威；活权威在各服务，启动与桥重启恢复，运行时不对账。桥已不再自写 `bridge-state.json`。（`daemon/src/state_file.rs`、`daemon/src/poller.rs`、`daemon/src/server.rs`）
- 配置写回动作（均经 daemon，原子写 TOML）：`config set <键> <值>` 改单个键的持久基线（设备两键 + daemon/file 运行时键 + RVC 会话参数）；`config save` 把状态文件的全部运行时覆盖批量写进 TOML 成基线，随后清空状态文件覆盖，不改生效值、无需重启（`ctl/src/main.rs` ConfigAction::Save、`daemon/src/server.rs` config_save_reply、命令号 0x011C）。
- config set 实现范围：重启类设备键 `pre.capture_device` / `pre.playback_device`——原子写基线（toml_edit 保留注释）、对照当前设备清单校验存在（防呆，设备级；子设备号范围由 pre 打开时验证）、回 `restart_required` + `affected`；设备键分类单一来源 `core::config::device_key_kind`。daemon/file 运行时键写基线后清该键状态覆盖并即时下发（见下条分类）。RVC 参数写基线后由 daemon 按变更键编排（见下文）。当前支持设备键、`enhance.*`、`process.enhance_bin`、`[rvc.realtime]` 四键、daemon/file 运行时键、RVC 会话参数与 pre 运行时键（`pre.dsp.{denoise,gate,agc,limiter}` 经 `SetDsp`、`pre.dsp.{backend,denoise_mode}` 经 `SetDenoise`、`pre.aec.enabled` 经 `SetAec`、`pre.capture_gain_db` 经 `SetCaptureGain`，下发失败保留 TOML 基线与生效值不变）；bridge 运行时键的对端下发未接入，`config set` 明确拒绝。`config get` 读 TOML 基线（不含环境变量覆盖与运行时状态）。（`core/src/config.rs` set_key、`daemon/src/server.rs` config_set_reply）
- 配置键分类按机制 + 切换成本，能即时生效就归运行时：键值每次操作才读（阈值/上限/开关/超时）或 owning 服务有运行中应用命令 → 运行时；启动时固化进长活结构（打开的设备、绑定的 socket、预分配的环、加载的模型、spawn 的二进制、存储目录）→ 重启。`config set` 运行时键：写 TOML 基线、清该键状态覆盖、立即下发生效；重启键：只写 TOML、不动运行进程、返回需重启提示。逐键分类与机制依据见 [docs/config.md](../config.md)。（分类已定稿入库；daemon/file 运行时键的下发已实现：写基线后重建生效配置共享句柄，服务侧每次操作读最新快照；RVC 参数由 daemon 编排，成功后才替换生效配置（见下文）；pre 运行时键已接入（见上条），bridge 运行时键的对端下发命令未接入，`config set` 明确拒绝）
- `config set rvc.*` 写本次键的 TOML 基线；`preset use` 写预设五键。实时流在跑时，决定流缓冲结构的 `[rvc.realtime]` 旋钮变更经 `StopStream`→`StartStream` 应用，失败用旧参恢复。`manual_params`、`pitch_shift`、`index_rate`、`f0_method`、`realtime.skip_silence` 变化经 `SetParams`（`0x0308`）在下一推理块边界生效。开启手动调参时，`protect`、`rms_mix_rate` 也走 `SetParams`；平时只暂存。值未变化且参数已确认时不下发。判据见 `realtime_restart_changed` 与 `realtime_hot_params_changed`（`daemon/src/services.rs`）。
- `SetParams` 失败时返回错误，保留旧生效配置，TOML 保留新基线。传输失败且执行结果不确定时，在 `degraded` 记录未确认原因。下一次写 RVC 参数携带新的完整快照，即使写回旧值也重新下发。应答成功或确认旧流结束后清除未确认原因。实时路由下无法联系 rvc 时，手动开关同样返回错误，不确认生效；rvc 恢复后可用同键重试。其他键写入或载入预设不会应用待生效的手动开关。非开关参数沿用降级行为：rvc 不可达时只更新生效配置并记录 `rvc session params: rvc status unavailable; config updated, stream not verified`。结构旋钮的新 `StartStream` 丢失应答且未确认恢复旧参时，标记重建未确认。下一次写 RVC 参数执行停流和起流对账，不能用 `SetParams` 修复流缓冲结构。明确拒绝后的恢复若遇 Busy，也记录原因。
- 直出或空闲只更新配置。文件任务在 GPU 交接、加载模型及载入预设之后取参数快照；已启动的任务不中断，改动留给下一任务。`status.rvc_params` 报告预设五键的生效配置，`status.rvc_manual_params` 单独报告开关。两者都不是在跑流的应答。`status.rvc.manual_params` 由推理进程报告活动流最后接受的值；应答丢失或文件流沿用启动快照时，它可与 daemon 配置不同。
- 模型预设（SPEC-11）：`preset save/use/list` 命令（0x011D–0x011F）与载入编排见 [SPEC-11](SPEC-11-preset.md)。daemon 记录当前 `[rvc]` 参数来自哪个模型预设；模型切换时先读并校验该模型 `presets/default.toml`，`LoadModel` 成功后写基线（实时路由与文件链同序），复用 `config set rvc.<会话参数>` 的基线写回与 Stop/Start 判据；文件链参数快照后移到交接后。预设目录无法解析时降级用 live 参数并记录原因。`model use` 是唯一写 `[rvc].model_id` 基线的路径（见下条）。
- 换模型命令 `model use <id>`（`DAEMON_MODEL_USE` 0x0120）：体 `{"model_id"}`，data `{"model_id","previous_model_id"}`。`model_id` 为空回 InvalidArgument；文件任务占 GPU 时回 Busy「cannot switch realtime model while file job owns GPU」。`config set rvc.model_id` 仍拒绝，只有本命令改它。CLI 用长超时 `config_set_timeout_ms`：预算 7 次串行 RPC、下限 15 s，覆盖失败恢复路径。（`core/include/mozart/ctl.h:72@f8a46ff`、`core/src/ctl/schema.rs:797-802@72f2655`、`daemon/src/server.rs`、`daemon/src/services.rs`、`ctl/src/main.rs`）
- `model use` 编排为断流切换，全程持 transition 锁：resolve 读校验目标预设 → `StopStream` → `LoadModel` → 预设提交 → `StartStream`。选断流是为避免 8 GB 设备双引擎驻留 OOM，并支持跨采样率重建 `StreamingRvc`。读校验在停流前，损坏预设不打断在跑的流。提交在同一把 toml 锁内先写 `[rvc].model_id` 基线再写五键基线，然后重建生效配置、编排、记录 applied，并返回 `SwitchUndo` 回退快照。提交时流已停，编排只更新配置，成功路径复用 `LoadModel` 的 handle 只起一次流。两步契约见 [SPEC-11](SPEC-11-preset.md)，推理侧见 SPEC-03。（`daemon/src/services.rs`、`daemon/src/preset.rs:139-195@d8ef383`）
- `model use` 失败一律用旧模型 + 旧参数恢复流，不套用目标预设参数。起流失败先按 `SwitchUndo` 整体回退 TOML 基线、生效配置与 applied，再恢复旧流。恢复失败记持久降级原因，前缀 `rvc model use`；恢复遇 Busy 记「restore busy, running params unknown」。唯一残留窗口是回退时 TOML 写回本身失败，记降级 `preset: model switch baseline restore: …; TOML baseline may still name the target model`。（`daemon/src/services.rs`、`daemon/src/preset.rs:348-359@d8ef383`）
- 重启提示契约：`config set` 重启生效键的响应带稳定字段 `restart_required` 与 `affected`（受影响服务）；daemon 判定，CLI 与以后 HTTP 适配器读同一字段提示，不各自实现。写了重启键后 TOML 与运行值分歧，`status` 显示该服务待重启。（已实现：`ctl/src/main.rs` config_set 与 print_status；待重启集合见下条）
- 写重启键后 `status` 的待重启显示：daemon 维护 `pending_restart` 集合（写重启键加入、`restart` 该服务受理后清除），`GetStatus` 应答带 `pending_restart` 字段，CLI 人读输出显示待重启提示（`daemon/src/state.rs`、`core/src/ctl/schema.rs` Status）。同一分歧另记键级 `pending_restart_keys`（键 → 尚未重启的受影响服务集合），`GetStatus` 与 `config get` 应答都带该键名数组（无则空数组）；`restart` 某服务只从键的服务集合里去掉它，全部受影响服务都重启后才删键。`config get` 人读输出在值后列出待重启键，单键查询在该键待重启时提示，按段查询（如 `config get pre`）在该段下有待重启键时提示。受影响服务取 `core::config::set_key` 的 `affected`，daemon 不重新推导。
- 重启两粒度：`restart <service>` 重启单个服务（小模块）；整栈重启（大模块）用 `down`/`up`。`restart <service>` 重读 TOML 后重起该服务（应用 spawn 期键），但不更新 daemon 生效配置；手改的 RVC 会话参数仍需 daemon `down`/`up` 或下一次 `config set` 同键才生效。
- 控制连接由独立线程处理，空闲 30 s 断开，慢客户端不阻塞其他命令；daemon 退出时先向子进程发 SIGTERM，2 s 后 SIGKILL。
- `mozart-ctl` v1 命令：`up`、`down`、`status`、`mode <direct|rvc|broadcast>`、`route set <direct|rvc>`、`mute on|off`、`services start|stop`、`translate on|off`、`speech on|off|stop|clear`、`file submit <path> [--model <id>]`、`file pause`、`file resume`、`file cancel <job_id>`、`file fetch <job_id> [-o path]`、`file status <job_id>`、`file list`、`model list`、`model use <id>`、`model import / import-status / import-history / import-cancel / meta / avatar / remove / reload`（SPEC-13）、`finder status / sources / ask / staging`（SPEC-14）、`device list`、`device use <capture|playback> <设备名>`、`config validate|get|set|save`、`preset save|use|list`、`restart <service>`；`--json` 输出稳定数据；退出码：0 成功、1 其他错误、2 参数错、3 daemon 不可达、4 请求被拒、5 超时。`DAEMON_RVC_CALIBRATE`（`0x012E`）主要供网页适配器（`POST /api/v1/rvc/calibrate`）经 `daemon.sock` 调用，若后续暴露于 `mozart-ctl`（如 `rvc calibrate`），共用同一 `core::ctl::request_timeout_ms` 超时预算。（`ctl/src/main.rs`、`ctl/src/finder.rs`）
- 控制面命令覆盖字幕链路：字幕开关命令经 daemon 转发到桥执行，命令契约见 SPEC-05。daemon 不持有桥的活状态，只转发命令并轮询汇总。（`daemon/tests/language.rs`）
- 模式建模用资源仲裁，不用大模式枚举：资源为 GPU 与扬声器；活动（实时变声、文件转换、翻译播报、直出）声明占用，daemon 仲裁，冲突按裁决判据处理；mode 是派生状态。继承旧原则：控制面不碰音频、GPU 互斥、文件队列串行加取消检查点、上限 50。（`daemon/src/file/arbitrate.rs`、`daemon/src/services.rs`）
- v1 资源仲裁范围：GPU 仲裁（实时 / 文件互斥）+ 扬声器分时（播报时静音实时、播完恢复，沿用旧实现）；播报经变声占 GPU 的仲裁与混音见 [FUTURE.md](../FUTURE.md)。
- 文件任务队列 v1 落盘持久化（上限 50 沿用）；daemon/rvc 重启后续转待转任务（推理状态不保留，从头重跑），源副本已在受管存储目录持久。模式是资源仲裁的派生活状态，归 daemon 内存，不入配置状态文件，重启不恢复；RVC 会话参数实时与文件共用一份配置覆盖。（`daemon/src/file/queue.rs:76-109@3ee74f3`、`daemon/tests/file_queue.rs:193@b0d9669`）
- 冲突裁决判据：等待能解决的接受意图并排队/挂起，不让用户重试；等待不能解决的拒绝带原因。文件提交遇 GPU 被实时占用 → 入文件队列等待；GPU 空闲且有排队任务 → daemon 自动启动转换，无需显式启动命令。文件任务执行中收到 `route set rvc` → 挂路由等待槽（单槽，后请求覆盖前请求），当前任务结束后切换，剩余文件任务继续排队。参数非法、daemon 关停中 → 拒绝（模型缺失不拒收，执行时报错，见 SPEC-10）。队列满 50 拒收是容量准入规则，独立于本判据。
- 文件队列暂停/恢复保留：`file pause` 置暂停标志，不再启动新任务，正在执行的任务跑完；`file resume` 清除标志继续。暂停是队列级布尔标志，独立于 GPU 仲裁。
- 文件任务按任务选模型保留：`file submit <path> [--model <id>]`，不带 `--model` 用当前已加载模型。rvc 增 `ListModels` 查询，供 CLI `model list`（`--available` 滤空）。入队不预检模型存在性，报错统一归推理层（SPEC-10）：执行时 `LoadModel` 缺失回 InvalidArgument、损坏回 InferenceFailed，失败标 failed 带原因、队列继续。
- 文件转换数据面中间层归 daemon（Rust）：解码文件为 16 kHz 帧喂给 rvc、收 48 kHz 输出帧编码为结果文件；文件期间 daemon 绑定输出 socket 作数据面对端。此路径离线，不在实时音频路径上，不影响实时延迟。（`daemon/src/file/`）
- 数据面所有权归 daemon 单一权威（根治共享 socket 约定式所有权竞态）：pre 的 rvc AI 支路（发 `input_socket` + 绑 `output_socket`）仅在 daemon 断言实时态时活跃，pre 启动/重启后静默待断言、不单边 reclaim。daemon 每轮对账 pre 模式到权威态（`gpu_owner==File` → 文件接管），并按 pre 上报的 `startup_id` 识别重启重新断言；文件交接窗口内对账让位给交接守卫。文件任务期间 pre 重启不再丢失交接：pre 静默不污染攒帧、不孤儿化输出绑定，daemon 重断言恢复交接、任务继续；仅 pre 持续不可达才带原因中止。（`daemon/src/services.rs` `reconcile_pre_mode`）
- 文件降噪保留（旧 `file_denoise`，默认关）：daemon 离线调用与 pre 同一套共享 DSP（SPEC-02）对文件先降噪再喂 rvc；实时链路降噪不受影响。（`daemon/Cargo.toml:11@78143e0` 共用 `mozart-dsp`）
- 文件任务取消由 daemon 编排：排队中→移出队列、标 cancelled、删源副本；执行中→发 `StopStream` 给 rvc、停后标 cancelled。临时文件（解码裸音频、半成品输出）归 daemon 清理：取消/失败删除，成功改名发布；C++ 不碰文件。CLI `file cancel <job_id>`。
- 文件存储与结果生命周期：源副本与结果同放一个受管存储目录，默认 `~/.local/state/mozart/files/`（持久存储，不放 /run tmpfs），TOML 可配。结果原子发布：先写 `.part`、成功再 rename。驱逐沿用旧策略：每任务后目录总大小超上限（默认 1000 MiB，TOML 键）按时间戳从旧到新删至 80%，未完成任务的源/结果受保护，已完成结果可被删——结果是有限缓存，需及时取走。（`daemon/src/file/storage.rs:12,86-91@3ee74f3`）
- 取结果 v1 用 CLI `file fetch <job_id> [-o 路径]`，默认名原文件名主干 + `.wav`（输出固定 WAV）；HTTP 下载归 web 适配器，不沿用旧固定下载名 `mozart_output.wav`。
- 文件任务状态与进度：字段 `job_id` / `name` / `model_id` / `state` / `progress` / `error`，state 六态（queued / processing / cancelling / completed / failed / cancelled），completed 附结果可取标记（fetch 提示）；不带模式枚举（mode 派生）。进度 = 粗阶段（解码/喂入/推理/发布）+ 推理段用 rvc `GetStatus` 块/窗计数细化（daemon 每秒轮询已有）；依赖 rvc 文件模式给出有意义块计数，缺则退回粗阶段。CLI `file status <job_id>` 查单个、`file list` 看队列。
- 文件转换入口（v1）：CLI `file submit <path>` 提交本地路径；daemon 复制文件到受管存储目录后入队，队列只引用副本，原文件变动不影响排队任务。入口校验：扩展名白名单 `.wav` / `.mp3` / `.m4a` / `.aac` / `.flac` / `.ogg`，100 MiB 大小预检；300 s 时长上限在解码后检查。HTTP 上传归 web 适配器，流式写盘后经同一入队契约提交。（`daemon/src/file/decode.rs:46,75-80@ad5f876`）
- 监控归 daemon，不独立进程：进程存活与崩溃重启；每秒轮询各服务 `GetStatus` 汇总业务指标与降级原因；收集子进程日志。（`daemon/src/poller.rs`、`daemon/src/supervisor.rs`）
- 音频设备识别归 daemon（硬件发现，与 hwmon 一类）：用 ALSA API（`snd_device_name_hint`）枚举采集/播放设备，不 shell `arecord`/`aplay`；按需查询不缓存（USB 插拔）；返回设备 id（ALSA 名，配置用）+ 人读标签。CLI `device list` 缺省只列配置首选（`plughw:` 与 `default`），并隐藏 `tegra-ape` 上 mixer 路由未接通的 ADMAIF 通道（采集/播放分方向判断）与 jack 控件为 off 的设备；标签取 ALSA 描述首行。`--all` 返回完整 ALSA 别名清单。配置/切换设备时对照当前清单校验存在。pre 只打开配置的设备（使用）、不做枚举；持久配置 `config set` 仍由 daemon 重启 pre，运行时临时热切换见下方 `device use`。（`daemon/src/device.rs`、`ctl/src/main.rs`）
- 语言服务（识别、桥、TTS）各绑控制 socket，daemon 连接并每秒轮询，接法与 pre/rvc 一致。llama-server 不说控制协议：daemon 只管其进程存活与重启，业务可达性由桥的 `GetStatus` 带报。（`daemon/src/services.rs`）
- 监管退避：崩溃后从 500 ms 起倍增，上限 10 s；连续稳定运行 30 s 后重置。子进程日志追加到 `run_dir/logs/<name>.log`，daemon 退出前先停止子进程。（`daemon/src/supervisor.rs:87-229@e65873f`）
- 路由执行顺序：切到 rvc 先 `LoadModel` / `StartStream` 再让 pre `SetRoute(rvc)`，失败回滚停流；切回 direct 先 pre `SetRoute(direct)` 再 `StopStream` 并释放 GPU。轮询对账按同一顺序：rvc 方向先确保实时流在跑再切 pre 路由，流未就绪（rvc 缺席或起流失败）本轮不切、下一轮重试；direct 方向先切路由再停流，文件 GPU 门控不变。（`daemon/src/services.rs`；次序回归 `daemon/tests/linkage.rs`）
- 主机硬件指标（CPU/内存/GPU/可用性）由 daemon 读 `/proc`、`/sys` 采集（移植旧 `SystemMonitor`），并入 status。监控出口经 CLI `status`/`logs`，HTTP 适配器推网页；历史时序、告警、面板推迟。（`daemon/src/hwmon.rs`）
- RPC 超时（`rpc_timeout_ms`）覆盖 connect、send、recv 全程；控制通道任何一步不得无限阻塞，卡死的子进程不得拖住控制面。
- 子进程设 `PDEATHSIG` 后校验父进程仍存活（ppid 未变为 1），daemon 崩溃瞬间不留孤儿。（`daemon/src/supervisor.rs:369-381@12de4d5`）
- 关停幂等：关停进行中再次收到 `Shutdown` 仍应答 ok；其余命令返回 `Busy`，原因为 "daemon is shutting down"。
- daemon 捕获 SIGTERM/SIGINT，走与 `Shutdown` 相同的优雅关停（停子进程、退出），幂等。运行时状态每次改动已落盘，关停无需额外写盘。

## 本机程序集成

本机程序连接配置的 `daemon.run_dir` / `daemon.socket`，默认文件名为 `daemon.sock`。
传输和信封见 [SPEC-01](SPEC-01-core.md)；命令号的单一来源为
`core/include/mozart/ctl.h`，JSON schema 为 `core/src/ctl/schema.rs`。
Rust 调用方复用 `mozart-core::ctl`，其他语言按同一小端信封编码。
这是 Unix `SOCK_SEQPACKET` 接口，不是 HTTP，也不是无头 JSON 字节流。
响应回显请求的命令号与 `request_id`；调用方必须校验关联关系。

外部客户端统一经过 daemon，不直连业务子进程控制面。
HTTP 方法、路径、上传下载和 SSE 契约归 [SPEC-06](SPEC-06-web.md)，不在 daemon 内实现第二套网络入口。
CLI 的 `--json` 输出通常为响应的 `data`，不是完整 socket 响应信封。
`up` / `down` 是 CLI 的生命周期组合操作，不对应新的控制命令号。

### 程序集成补充契约

- [x] `GetStatus.data` 增加 `file_limits: {"max_upload_bytes": <整数>}`（`daemon/src/server.rs`、`core/src/ctl/schema.rs`）。
  从 daemon 当前生效配置取得，不从磁盘 TOML 单独重读；配置即时更新后下次查询反映新值。
  旧响应缺少此字段时，HTTP 上传返回 `Unsupported`，不得使用默认常量替代。
  此字段只供传输入口提前限流；最终准入仍由文件队列入口按当时生效限制裁定。
- [x] `GetStatus.data.daemon` 增加生效 `poll_interval_ms`，供状态 SSE 共享轮询使用（`daemon/src/server.rs`）。
  旧响应缺少此字段时，状态 SSE 返回 `Unsupported`，普通 `/status` 查询仍可透传。
- [x] `FileFetch` 结果缺失时，错误 `reason` 使用 job_id 和失败原因，不包含受管文件绝对路径，并在 `GetStatus.data.api_capabilities` 声明 `file_fetch_safe_errors_v1`（`daemon/src/server.rs`）。
  路径只记 daemon 日志；成功响应的 `output_path` 仍供同机适配器打开，不作为 HTTP JSON 发布。
  字段缺失按空能力列表处理；适配器仅在同一 daemon 连接上确认该能力后开放下载。
- [ ] glossary 编辑和 subtitle clear 的提供方命令另行补齐；实时模型选择已有 `ModelUse`，Web 映射已接入。
  在提供方契约确定前，适配器不得直接向 RVC 发 `LoadModel` 或自行截断字幕文件。

## 改进点

- [x] 一键试音校准编排（`DAEMON_RVC_CALIBRATE`，`0x012E`）：
  - **命令与响应契约**：请求体必须为空 JSON 对象 `{}`（拒非对象或未知字段 → `InvalidArgument`）。成功时 `data` 原样透传 `RVC_CALIBRATE`（`0x030A`）返回的推荐四参数与 8 项 `diagnostics`（字段契约见 [SPEC-03](SPEC-03-rvc.md#闭环一键试音校准rvc_calibrate)）；任何失败回 `status = "error"`、具体 `code`、非空 `reason`（保留上游数值诊断）且 `data = null`（遵循 `core/src/ctl/schema.rs`）。
  - **超时层级**：`core::ctl::request_timeout_ms` 为 `DAEMON_RVC_CALIBRATE` 分配 **至少 `20_000 ms`** 外层总预算（例如 `rpc_timeout_ms.saturating_mul(10).max(20_000).min(29_000)`，钳位上限以保证严格小于 `MOZART_CTL_IDLE_TIMEOUT_MS = 30_000`）；`daemon` 内部通过 `ServiceLink` 按 **`15_000 ms`** 有界单次超时调用 `RVC_CALIBRATE`（`0x030A`），确保至少保留 `5_000 ms` 清理窗口完成实时流重启与静音恢复后再向客户端应答（若 `RVC_CALIBRATE` 超时或连接失败，清理恢复完成后回 `Internal` 或映射原因）。
  - **准入检查与锁边界（全程持有 `services.transition()` 互斥锁）**：
    1. 关停标志置位 → `Busy`（`"daemon is shutting down"`）。
    2. `!state.services_active()` → `NotReady`（`"business services are stopped"`）。
    3. 资源与过渡仲裁：`state.gpu_owner() == Some(Activity::File)`、`state.file_return_pending()`、`state.realtime_return_pending()` 或 `state.output_mode` 非空且 `phase != Applied` → `Busy`；并发校准请求由 `transition` 锁串行化或返回 `Busy`。
    4. 查询 `services.rvc_status()`：不可达 → `NotReady`；`stream_kind == "file"` → `Busy`；`model_id` 为空或 `state == "idle"` 时，在 `Manual` 模式或 `config.rvc.model_id` 为空回 `NotLoaded`（`"no model loaded"`），在受管 `Direct` / `Broadcast` 且 `!config.rvc.model_id.is_empty()` 时按显存互斥临时载入试音（`Broadcast` 下先卸载 TTS → 临时 `RVC_LOAD_MODEL` → 试音 → 无条件 `RVC_UNLOAD_MODEL` → 恢复 `TTS_LOAD_MODEL`）。
    5. `DAEMON_GET_STATUS` 不获取 `transition` 锁，校准期间保持非阻塞状态查询；`poller` 先轮询 `rvc` 并释放句柄后再调用 `try_transition()`，与「`transition` → `services.rvc()`」锁序不相交、无死锁，且校准持锁期间 `poller` 自动跳过 `reconcile` 与 `reconcile_pre_mode`。
  - **三路由适配与“停输出、不停进程”静音恢复**：
    - 全程**严禁修改 `State::mute`**（仅在局部读取 `saved_mute = state.mute()`），保持 `State::mute` 作为静音权威不变。
    - **Step 1（断言 `pre` AI 发送并静音扬声器）**：在 `PRE_SET_MUTE` 前先查询 `pre` 状态确认 `pre.mode_asserted && !pre.file_mode`（`pre` 不可达则立即中止回 `NotReady`）；若 `!pre.mode_asserted || pre.file_mode`，先向 `pre` 发送 `PRE_SET_FILE_MODE { active: false }`（`0x0206`，失败回 `NotReady`），避免刚完成 `services start` 或 `pre` 刚重启、尚未等到 1 s `poller` `reconcile_pre_mode` 对账时因 `rvc_ai_active == false` 在 `rvc-in.sock` 空等 `6 s`。随后发送 `PRE_SET_MUTE { mute: true }`（`0x0203`，`pre` 不可达则立即中止回 `NotReady`），覆盖 `Direct`、`Rvc` 与 `Broadcast` 三路由（`Broadcast` 下仅静音外放、不改变 `output_mode` 或 `speech_enabled`），等待 **`40 ms`** 使 `pre` 10 ms 淡出与采播帧稳定；期间 `pre` 保持 `rvc_ai_active = true` 并继续向 `rvc-in.sock` 发送 16 kHz 干声。
    - **Step 2（按需暂挂实时流）**：若 `rvc_status` 为实时流运行中（`state == "streaming" && stream_kind == "realtime"`，即 `Rvc` 路由），调用 `RVC_STOP_STREAM`（`0x0304`）释放 `rvc-in.sock` 与 C++ 单推理线程；若停流失败或超时，调用 `record_realtime_return` 标记租约待对账，并**无条件执行 `PRE_SET_MUTE(saved_mute)` 恢复**后返回错误。`Direct` 与 `Broadcast` 空闲态跳过停流。
    - **Step 3（有界校准执行）**：通过 `ServiceLink` 以 `15_000 ms` 有界超时调用 `RVC_CALIBRATE`（`0x030A`，`{}`）。
    - **Step 4（无条件恢复清理 — 覆盖 `Ok`、`Err` 与超时）**：
      1. 若 Step 2 曾停实时流：以原 `saved_model_id` 与**未修改的生效 `config.rvc`** 调用 `StartStream` 恢复实时流（不写回 TOML/预设）；恢复失败则调用 `record_realtime_return` 与 `push_degraded`，交由下一轮 1 s `poller` 自动重连恢复。
      2. **无条件**向 `pre` 发送 `PRE_SET_MUTE { mute: saved_mute }`；若恢复 RPC 失败，写入持久降级原因（`"rvc calibrate mute restore: ..."`），利用未改动的 `State::mute` 由 `poller` 在下一秒 `reconcile` 自动将 `pre` 追平回 `saved_mute`。
  - **零写回不变量**：本命令**绝不**写入 `mozart.toml`、`state.json` 或模型 `presets/default.toml`，也不更改 `rvc.manual_params` 与当前生效的 `rvc_params`；参数应用仅在用户于前端显式点击「应用推荐参数」后由后续写请求触发（见 [SPEC-06](SPEC-06-web.md)）。
  - **验收标准**：`daemon` 单测与协议桩覆盖 `Direct` / `Rvc`（含 `StopStream` → `StartStream`） / `Broadcast` 三路由校准、`services start` / `pre` 重启后 `!pre.mode_asserted` 首轮窗口先补发 `PRE_SET_FILE_MODE { active: false }`、`NotLoaded` / `NotReady` / `Busy` 准入拒绝、`RVC_CALIBRATE` 报错或 `15_000 ms` 超时下 `PRE_SET_MUTE(saved_mute)` 与实时流恢复、`pre` 静音恢复失败时 `degraded` 上报与 `poller` 1 s 追平、`DAEMON_GET_STATUS` 校准期间非阻塞响应，以及 `mozart.toml` / `state.json` / `presets/default.toml` 零改动。

- [x] 参数下发结果未知时标记未确认，同值重写可对账恢复（热更重发、结构参数重建）；验证切模型不改变手动开关。用例见 `daemon/tests/rvc_params.rs`、`daemon/tests/preset.rs`。

- [x] 下发 `rvc.manual_params` 并支持无中断热更，单独报告生效状态，不改变五键预设。热更、失败重试与文件快照用例见 `daemon/tests/rvc_params.rs`。

- [x] 隔离模式取消回归的启动时序：在直出和 RVC 就绪后切入实时流，再注入停流故障；维持全程仅一次起流的断言。

- [x] 队列写盘失败不改变已提交状态；终态未提交时保留源文件并重试，恢复后继续调度。 见[本机回归](../../reports/postprocessing-stability-20261124/RESULTS.md)。
- [x] 配置覆盖清除失败可重试，`config save` 不把部分成功报成完成。原子写失败清理本次临时文件；保留已执行但未持久化的运行时开关。 见[本机回归](../../reports/postprocessing-stability-20261124/RESULTS.md)。

- [x] 模式切换边界：已确认播报归还且未尝试再开时，直出与变声切换不依赖语言服务。未知播报开启必须重新隔离；未归还的 RVC 不提前重开，等待槽仅保留最新请求。板端范围与故障注入见[切换回归](../../reports/mode-switch-edges-20261124/RESULTS.md)。
- [x] 新增 `SetOutputMode`（`0x0122`，`direct`／`rvc`／`broadcast`），依次执行停播、路由选择和新播报许可。`GetStatus.output_mode` 分开报告请求、应用、过渡阶段和最近错误；等待文件归还时不抢占。不重启语言链。设路由或播报开启/关闭/停止的旧命令显式退出模式编排，并沿用各自语义；新增 `DAEMON_SPEECH_CLEAR`（`0x0109` / `speech clear`）只清待播报队列并执行 TTS／`pre` 截止屏障，保持 `speech_enabled` 不变且不退出托管 `broadcast` 模式、不写 `state.json`。模式选择本身只存在 daemon 内存，停止后的播报关闭覆盖仍按原规则落盘。

- 用显式 RVC 租约区分空闲、实时、文件和实时待归还。切回直通或补偿起流结果未知时，未收到 RVC 停流确认不释放租约；确认前不调度文件或发起下一次实时起流。状态区分已下发的直通与仍待归还的 RVC。`daemon/tests/file_queue.rs` 覆盖停流命令未执行及已执行但应答丢失两种结果。

- 文件驱逐仅删除队列已知任务的受管产物，保留其他文件与符号链接，报告访问错误。

- [x] （文档）职责行已移除残留的 `HTTP/SSE` 归属措辞，明确 v1 daemon 不起 HTTP。
- 实时换模型命令与编排：`model use <id>`（0x0120）落地 [docs/config.md](../config.md)「运行时换模型走控制命令」的设计意图。编排定为断流切换（StopStream→LoadModel→预设提交→StartStream），失败用旧模型旧参数恢复并回报原因；`[rvc].model_id` 由本命令写回基线，`config set` 继续拒绝。命令契约、次序与回退见本文件「已确认」三条。推理侧状态语义见 SPEC-03。板端切换延迟、接缝与帧守恒未验证，见 SPEC-03 板端条目。（`ctl/src/main.rs`、`daemon/src/server.rs`）
- 实时原生多采样率（控制面）：不做播放采样率协商，播放固定 48 kHz、边界重采样归 pre（SPEC-02）；跨采样率换模型走 `model use` 断流切换，几何随 `StartStream` 重建。主条见 SPEC-03，板端断流代价与多采样率验收见 SPEC-03 板端条目。
- 音频设备实时热切换命令 `device use <capture|playback> <设备名>`（`DAEMON_DEVICE_USE` `0x0121`）：体 `{"kind","device"}`，data `{"kind","device","previous_device"}`。入口按设备清单校验存在性与方向匹配，再经 `PRE_SET_DEVICE`（`0x0208`）下发 pre 实时生效；不写回 `mozart.toml`、不进 `state.json`，`config set pre.capture_device/playback_device` 维持 S 类。daemon 内存保留当前临时生效设备，pre 意外崩溃自愈重启时通过 `--effective-capture-device` / `--effective-playback-device` 沿用；显式 `restart pre` 或 `down`/`up` 清空临时覆盖、恢复 `mozart.toml` 基线。（`daemon/src/server.rs`、`daemon/src/supervisor.rs`、`daemon/src/runtime.rs`、`ctl/src/main.rs`、`daemon/tests/device_use.rs`）
- 文件租约归还：文件结果与数据面归还分开；确认停流、释放输出 socket、确认 pre 恢复，才释放文件租约。未知结果由 daemon 对账，可查询且阻止新任务与实时起流。 `arbiter.file_return_pending` 与降级原因区分文件终态和资源状态；停流前、停流后丢应答及 pre 归还失败均有本机故障注入回归。
- 主模式互斥切换与默认直出：默认以托管直出（`startup_mode = "direct"`）启动，不自动开启变声或播报；配置为 `"rvc"` 且已配置模型时默认托管实时变声（无模型回退直出）。翻译播报仅输出 TTS 并在空窗静音；实时变声和直出不插播 TTS。三种模式均保留识别和翻译字幕。旧命令与 `startup_mode = "manual"` 保留独立控制。
- 业务子服务组启停控制命令（方案 1）：新增 `DAEMON_SERVICES_START`（`0x0123`）与 `DAEMON_SERVICES_STOP`（`0x0124`）控制命令（`ctl` 对应 `services start|stop`，`Status.services_active` 反映当前状态），在保持 `daemon` 与 `web` 在线的前提下停止或恢复音频与 AI 业务子服务（`pre`、`enhance`、`rvc`、`asr`、`tts`、`bridge`、`llama-server`），供 Web 控制台释放或恢复 GPU 与内存资源；停服期间拒绝业务控制命令与新的文件提交（`NotReady`），文件任务正在跑或 GPU 归还中时拒绝停服（`Busy`），排队任务保留并在恢复服务后继续；整机完全关停仍走 `mozart-ctl down` / `Shutdown`。（`core/include/mozart/ctl.h`、`core/src/ctl.rs`、`core/src/ctl/schema.rs`、`daemon/src/{state,supervisor,poller,services,server}.rs`、`daemon/tests/{control_plane,file_worker}.rs`、`ctl/src/main.rs`）
- 降噪后端与启停运行时热切换：`config set pre.dsp.backend <id>` 与运行时复合键 `config set pre.dsp.denoise_mode <off|wola|ulunas|...>` 均由 daemon 校验 `[enhance]` 依赖并原子写入 `[pre.dsp].denoise`/`backend` 后经 `PRE_SET_DENOISE`（`0x020D`）下发 pre 无重启热切、同步修补快照的 `denoise_backend` / `enhancement.enabled`；崩溃自愈重启 pre 时通过 `--effective-denoise-backend` 与 `--effective-dsp` 沿用已生效后端与开关。（`core/src/denoise.rs`、`daemon/src/{server,services,supervisor}.rs`、`daemon/tests/enhance.rs`）
- [x] 设备清单默认可见性过滤：默认清单在 `default` 与 `plughw:` 之上再隐藏 `tegra-ape` 上 mixer 路由未接通的 ADMAIF 通道（采集看 `ADMAIFn Mux` 是否为 `None`，播放看是否有 I2S/DSPK Mux 选中它；已接通的 ADMAIF1/2 保留）与 jack 控件为 `off` 的设备；Loopback 与 USB 等外部声卡保留。标签取 ALSA 描述首行，去掉别名类型后缀。`--all` 仍返回完整清单；探测失败 fail-open，daemon 日志按原因各记一次。单测覆盖别名解析、`/proc/asound/cards` 解析、路由表、可见性与应答接线。（`daemon/src/device.rs`）
- [ ] 设备清单过滤的板端验收：部署后 `mozart-ctl device list` 应只剩 `default`、Loopback、USB 与已接通的 APE 通道（当前 ADMAIF1/2），`--all` 仍含全部 APE 与 HDMI。接 HDMI 显示器时 jack 是否实时刷新未验证（阻塞：当前未接显示器；解除：接显示器后对比 `amixer -c 1 contents` 的 `HDMI/DP,pcm=<n> Jack` 与设备清单）。
- [x] 控制面超时表与连接队列加固：将 `DAEMON_MODEL_USE`、`DAEMON_FILE_SUBMIT` 与 `DAEMON_RVC_CALIBRATE`（`0x012E`，分配 `>= 20_000 ms` 预算，严格小于 `MOZART_CTL_IDLE_TIMEOUT_MS = 30_000`，对应内部 `ServiceLink` 调 `RVC_CALIBRATE` 固定 `15_000 ms` 有界超时）纳入 `core::ctl::request_timeout_ms` 共用长超时预算，避免切模型、大文件入队与 5 s 闭环试音误超时；将 `daemon.sock` 的 `listen` 队列上限由 `8` 调大至 `64`，保留 `transition` 互斥锁串行语义。
- [ ] 优雅关停与停机超时加固：关停标志置位后 `poller` 立即提前退出、不再继续对已停子服务做轮询等待；`mozart-ctl down` 停机等待时限与 `start_timeout_ms` 解耦并给足缓冲（至少 `10–15 s`），避免满载停栈误超时。
- [x] 模型展示元数据、本地导入托管与注册表热重载（`0x0126`–`0x012D`）：统一管理 `meta/` 读写与头像校验、单实例串行 `.pth`/`.zip` 导入编排（停服前预检、自动停服腾内存与按原状恢复、取消清理与原子发布）、空闲模型删除及经 `RVC_RELOAD_REGISTRY` 热刷新，并补齐对应 CLI 子命令；详契约见 [SPEC-13](SPEC-13-model-management.md)。（`daemon/src/model_meta.rs`、`daemon/src/model_import.rs`、`ctl/src/main.rs`、`daemon/tests/model_import.rs`）
- [x] 真实 USB 音频设备热插拔自动切换与回切：在 `PreStatus` 暴露 `capture_active` / `playback_active`（旧快照缺省 `true`）；`daemon` 每轮轮询按 `/proc/asound/cards` 的 `USB-Audio` 驱动筛选实际可用的 USB 采/播设备（排掉 `Loopback`、板载 `APE`/`HDA` 与 `default`），按以下规则经 `PRE_SET_DEVICE` 临时热切换（不写回 `mozart.toml`，崩溃重启经 `--effective-*-device` 沿用）：① 开机优先使用配置基线，首轮只建立基线不误切；② 某侧缺设备待机满 `5 s` 后，若期望主设备在线则先尝试唤醒恢复，否则按「同名 `_<数字>` 后缀 USB 设备 → 纯 USB 麦（仅采集）→ 其他在线 USB 设备」自动降级切换并记录降级；③ 运行中新插真实 USB 设备直接切换（输出直接切；输入在原期望设备插回、新插纯 USB 麦、或当前待机/降级时切，当前正常独立麦不被新插二合一 USB 声卡抢占；降级态下备用设备本身闪断重插保持降级不覆写原期望主设备；首次热插打开失败 `2 s` 后单次短重试覆盖 udev 权限竞态，再次失败按归一化键 `10 s` 冷却并保留失败原因）；④ 降级态下原期望设备重新插回即自动切回并清降级；⑤ 手动 `device use` 更新期望主设备，`restart pre` / `services start`（有 TOML 路径时）重读 TOML 恢复设备基线并隔离重启过渡期旧快照；待机、降级与自动切换失败原因统一汇入顶层 `degraded`。（`core/src/ctl/schema.rs`、`pre/src/state.rs`、`daemon/src/device.rs`、`daemon/src/services.rs`、`daemon/src/server.rs`、`daemon/src/model_import.rs`）
- [ ] 真实 USB 音频设备热插拔自动切换的板端验收：全栈部署至 Jetson 后，实测拔插 `HK MIC` 与 `USB PnP Sound Device` 验证待机 5 s 降级切换、插回主麦自动切回、以及拔插二合一音箱不抢占独立麦（阻塞原因：尚未在连接双 USB 真实声卡时安排物理插拔回归测试；解除条件：连接 `HK MIC` 与 `USB PnP Sound Device` 后按上述场景实测验证）。
- [x] 8 GB 显存互斥生命周期与文件/校准仲裁：
  - 新增控制命令号 `RVC_UNLOAD_MODEL`（`0x030B`）、`TTS_LOAD_MODEL`（`0x0603`）与 `TTS_UNLOAD_MODEL`（`0x0604`），`request_timeout_ms` 为 `TTS_LOAD_MODEL` 与 `RVC_LOAD_MODEL` 分配 `>= 30_000 ms` 超时预算。（`core/include/mozart/ctl.h`、`core/src/ctl.rs`）
  - `supervisor` 每次启动/重启 `Role::Tts` 时经 `State::should_defer_tts_load()` 动态判定是否传入 `--defer-load`：仅当前请求模式为 `Broadcast` 且 RVC 处于空闲直通态（`route_active == Direct`、无 GPU 占用/归还待决且 `rvc.state == "idle"`）时省略 `--defer-load`，其余情况均延迟加载以避免 8 GB 双模型显存并存。（`daemon/src/supervisor.rs`、`daemon/src/state.rs`）
  - `mode::tick` 保持既有 `OutputPhase` 枚举不变（兼容 `web/`），在 `OutputPhase::Routing` / `OpeningSpeech` 内执行显存先卸后载：`Direct` 卸载 `tts` 与空闲 `rvc`（手动 `DAEMON_ROUTE_SET` 维持原语义不强制卸载 `rvc`）；`Rvc` 先卸载 `tts` 再加载 `rvc`；`Broadcast` 先停流并卸载 `rvc` 再加载 `tts`（`tts` 缺席时 `Direct <-> Rvc` 仍可切换）；`reconcile` 在 `Broadcast` 已应用但 `tts` 重启回未加载态时自动重入重载。（`daemon/src/mode.rs`、`daemon/src/services.rs`）
  - `FileCoordinator` 在 `OutputMode::Broadcast`（含过渡阶段或 `tts.model_loaded == true`）期间阻塞启动新的 GPU 文件任务；在 `OutputMode::Direct` 下文件任务完成并归还租约时执行 `RVC_UNLOAD_MODEL` 退回空闲显存余量。（`daemon/src/file/mod.rs`）
  - 主机验证：`daemon/tests/{language,file_worker,calibrate}.rs` 已覆盖启动 `--defer-load`、`Direct -> Rvc -> Broadcast -> Direct` 互斥顺序、`Broadcast` 阻塞文件任务、`Direct` 文件收尾卸载 RVC 与 `Broadcast` 显存让位试音校准。
- [ ] 8 GB 显存互斥的板端 Jetson 实机内存余量验收：提交 `0769ef9` 已部署至 Jetson 实测，其中 `tools/eval_pipeline.py --mode loopback --vram-stress`（`direct -> rvc -> broadcast -> direct -> rvc -> broadcast` `6/6` 步切换全部通过、`restarts_total = 0`、1122 次采样 `MemAvailable` 最低 `816.7 MiB >= 700 MiB`）与 `tools/jetson-e2e.sh`（退出码 `0`，含 `16/16` CTest `rvc_calibrate` 离线校准）已通过（见 [端到端优化报告](../../reports/pipeline-optimization-20261206/RESULTS.md)）；剩余未验证项：在线 `Broadcast` 模式下执行 `DAEMON_RVC_CALIBRATE` 实机显存让位往返（阻塞原因：本次自动化闭环压测未触发在线 `Broadcast` 校准接口，当前由主机集成测试 `daemon/tests/calibrate.rs` 与板端离线 `rvc_calibrate` CTest 覆盖；解除条件：在 Jetson 运行态切至 `broadcast` 后触发 `DAEMON_RVC_CALIBRATE` 实测 `MemAvailable >= 700 MiB` 与 TTS 恢复）。
- [x] 模型导入保活、持久化历史、装后就绪校验与 `[finder]` 配置写回（[SPEC-13](SPEC-13-model-management.md)、[SPEC-14](SPEC-14-weight-finder.md)）：
  - **编译期保留 `mozart-finder` 在线**：模型导入编译期间仅停止重型推理与音频业务子服务（`pre`、`enhance`、`rvc`、`asr`、`tts`、`bridge`、`llama-server`），不再主动停止 `mozart-finder`，且不因导入活跃而以 `Busy` 拒绝 `DAEMON_FINDER_WAKE`（`0x012F`）；导入期间的新下载与并发安装提交由 `mozart-finder` 冻结。
  - **持久化有界模型导入历史（`DAEMON_MODEL_IMPORT_HISTORY`，`0x0131`）**：在 `core/include/mozart/ctl.h`、`core/src/ctl.rs` 与 `core/src/ctl/schema.rs` 新增命令号 `0x0131`（请求 `{"limit"?: u32}`，响应 `{"records": [ModelImportHistoryRecord]}`）及 `ModelImportSubmitRequest.item_id`；`daemon/src/model_import.rs` 将每个终态导入任务（含批编译逐项）原子落盘至状态目录 `model-import-history.json`，按时间倒序保留最近 `50` 条（含 `job_id`、`batch_id`、`model_id`、`display_name`、`item_id`、`state`、`stage`、`failure_class`、`error`、失败/取消脱敏 `log_tail`、`started_unix_ms`、`finished_unix_ms`），重启后恢复。
  - **保注释 `[finder]` 非敏感配置写回（`DAEMON_FINDER_CONFIG_SET`，`0x0132`）**：新增命令号 `0x0132`（`DaemonFinderConfigSetRequest`，仅接受可选 `llm_base_url`、`llm_model`、`enabled_sources`、`idle_timeout_secs`、`max_tool_steps` 且拒绝未知字段，严禁接收任何密钥/Token）；由 `daemon` 在 `toml_lock` 内以保留注释方式原子更新 `mozart.toml`，避免剥离用户注释或与 `[[models]]` 写回竞态。
  - **装后 `rvc` 就绪校验修复**：模型导入恢复服务或注册表热重载后，以专用就绪超时窗口（`≥ 30 000 ms`）等待 `rvc` 引擎就绪并核验目标 `model_id` 出现在 `rvc` 模型清单中，确认后才标记 `completed`；超时或缺失目标模型时明确上报失败/诊断原因。（`core/include/mozart/ctl.h`、`core/src/ctl.rs`、`core/src/ctl/schema.rs`、`core/src/config.rs`、`daemon/src/finder.rs`、`daemon/src/model_import.rs`、`daemon/src/server.rs`、`daemon/tests/model_import.rs`、`daemon/tests/finder_and_batch.rs`；注：`DAEMON_MODEL_IMPORT_HISTORY` 与 `DAEMON_FINDER_CONFIG_SET` 已板端在线实测，编译期保活与装后就绪核验已通过板端集成测试，真实 GPU 编译装机留待 [SPEC-14](SPEC-14-weight-finder.md) 实机闭环）

## 待讨论

- HTTP/SSE 接口契约已归 [SPEC-06](SPEC-06-web.md)，实现按该规格推进，不再互相等待。