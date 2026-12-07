# language：语言服务

状态：讨论中。2026-11-15 起为待办清单，`[x]` 已实现、`[ ]` 未实现，记法见 [SPEC.md](SPEC.md)。最后更新：2026-12-07。

## 方向

旧实现的 Python 服务全部用 Rust 重写，Python 不进入运行时。

- Rust：识别编排、字幕桥、翻译调度、质量检查、翻译播报调度、投递队列、变速、启动监督。
- 识别：C++ 经 sherpa-onnx 的 C/C++ 接口调用。合成：纯 Rust 直连 ONNX Runtime。翻译模型仍作为独立进程。
- 翻译播报：TTS 独立进程合成后直接喂 pre 播放，不走变声；扬声器分时（播报时静音实时，播完恢复）。经变声链路输出、用同一目标音色推迟，见 FUTURE。

## 已确认决策（摘要）


- 同音字纠错与旧实现逐条对拍，夹具 `tests/fixtures/preprocess/homophones.json`；质检对拍由 `bridge/src/checks.rs` 内联测试覆盖。
- 重试翻译的进程测试在原 5 s 预算内同时等待翻译与异步播报提交，保留全部状态断言。

## 已确认

### 识别服务

- 识别服务为 Rust 单进程；sherpa-onnx 以库形式链入，经其 C API 调用。复核模型用同进程第二个识别器实例。（`asr/src/`）
- 识别服务内分收包线程与解码线程，中间用 core 环形队列交接；收包线程不分配内存、不阻塞。环形队列容量为新增参数，设备上实测后定。
- 复核独立线程，队列容量 2；整句音频所有权随提交移交复核线程。队满标 skipped 并发事件，不阻塞解码。（`asr/src/review.rs`）
- 句音频缓冲上限 700 帧（14 s）兜底保留，触发即进程退出、由 daemon 重启，不改为强制切句。复核可选；模型加载失败不影响在线识别，每句报 failed 带原因，状态可查。
- 识别服务独立进程，事件经 Unix SEQPACKET 发给字幕桥：识别服务监听，桥连接，一条消息一个 JSON 事件；事件 socket 默认 `asr-events.sock`（run_dir 下）。partial/final/refined 三种类型与现有字段沿用。桥的读循环只入队，不做慢活。（`asr/src/event.rs`、`bridge/src/events.rs`）
- 事件新增识别启动号字段：识别服务每次启动生成一个随机编号，三种事件都携带；现有字段不变。（`asr/src/event.rs`）
- 输出侧由独立输出线程独占事件连接：发送、重连、暂存补发；解码与复核线程只交付事件，不碰 socket。（`asr/src/output.rs`）
- 桥断开期间 final/refined 存进有界内存队列，重连后按序补发；partial 直接丢。队列上限为新增参数，按几十句量级，设备上实测后定；超限丢最旧并计数。（`bridge/tests/process.rs:320@3537a8a`）
- 生命周期归 daemon 监管，跟随 SPEC-04。SIGTERM 退出沿用旧行为：喂 0.3 s 静音切出最后 final，复核队列限时排空、剩余标 skipped。pre 断流由 1 s 空闲兜底切句；识别服务重启重新绑定输入 socket，损失进行中的半句。
- 状态内容：收包数、拒收数、环形队列丢帧数、输出缓冲丢句数、final 数、复核 skipped/failed 数、最后收包时间、桥连接状态。经控制 socket 的 `GetStatus` 上报。（`asr/src/state.rs`）
- 控制面：绑定 `asr.sock`（run_dir 下），daemon 连接；最小命令 `Hello` / `GetStatus`，信封见 SPEC-01。控制独立线程，只读原子计数，不碰解码热路径。配置读 `[asr]` 段，socket 路径相对 run_dir。（命令号 0x04xx）

### 字幕桥

- 字幕桥为单个 Rust 进程：收字、写字幕、翻译调度、播报投递都在进程内，分线程执行。字幕记录表是进程内共享状态，不跨进程同步；旧桥拉起识别子进程的职责归 daemon。（`bridge/src/main.rs`）
- 字幕发布沿用文件：桥追加写 subtitles.jsonl，文件是发布点与存档，记录格式与 revision 覆盖语义沿用；内存记录表管修订合并。桥不对网页提供连接，推流方读文件，留到前端模块定。（`bridge/src/subtitles.rs`）
- 字幕文件放持久本地存储，重启保留，不放 tmpfs；默认 `~/.local/state/mozart/subtitles.jsonl`（XDG 状态目录，普通用户可写），经 `[bridge]` 的 `subtitles_path` 配置。旧环境变量 `MOZART_SUBTITLES_JSONL` 废弃。v1 不轮转，留实测后定。（`core/src/config.rs`）
- 字幕编号 utterance_id 用识别启动号:句号，不用桥会话号；识别或桥单独重启都不撞号，落盘队列里的老编号也能对上。
- 控制面：绑定 `bridge.sock`（run_dir 下），daemon 连接；命令 `Hello` / `GetStatus` 加字幕开关命令，信封见 SPEC-01。配置读 `[bridge]` 段。（命令号 0x05xx）
- 字幕链路命令（v1）：`translate on|off`、`speech on|off`、`speech stop`、`speech clear`，经 daemon 转发到桥执行。`translate off` 桥只发布原文字幕、不调 llama-server；`speech off` 桥停新投递、在途自然播完；`speech stop` 关播报并清空待播报队列（在途丢弃）；`speech clear`（`BRIDGE_SPEECH_CLEAR` `0x0506`）清空待播报队列、中止在途合成并建立 TTS/`pre` 截止屏障，同时保持 `speech_enabled` 不变且不改写状态文件；四者都不影响字幕落盘。`glossary` 编辑与 `subtitle clear` 缓（数据管理留前端适配器，clear 破坏存档）；识别开关不做，停识别用 daemon 停进程。（`bridge/src/control.rs`、`bridge/src/speech.rs`）
- 开关持久性（生效语义）：`[bridge]` 的 `translate_enabled` / `speech_enabled` 是 TOML 基线；经 daemon 转发的运行时命令改桥内临时开关并持久记录，重启恢复、不回落基线（直连 `bridge.sock` 仅改桥内存活状态，不写盘）。桥是开关的活权威。运行时开关命令（translate/speech）与 `config set` 改 TOML 基线、`config save` 批量提升分开（见 SPEC-04）。（`bridge/src/state.rs`）
- 开关持久性（存档归属）：经 daemon 转发的改动记入 daemon 的运行时状态文件 `state.json`（见 SPEC-04），桥只改内存开关并由 daemon 在启动与桥重启时恢复，不再自写 `bridge-state.json`。（`bridge/src/state.rs`、`daemon/src/poller.rs`）
- 桥 `GetStatus` 字段分四组：翻译（`translate_enabled`、待翻译队列深度、已翻译/失败/重试/质检拒绝数、llama-server 连接状态、最近成功失败时间与原因）；播报（`speech_enabled`、待播报队列深度、已投递/队满丢弃数、TTS 连接状态、受理计数 submitted/skipped/failed）；字幕（已发布句数、记录表条数、文件路径、最近写入时间）；降级原因列表（可查询，带原因与时间）。（`bridge/src/state.rs`）

- 桥 SIGTERM 收尾：停止收新事件，放弃在途翻译/播报请求，丢弃在途队列后退出；字幕存档逐行 flush 已落盘，不受影响。退出须在 daemon 的 2 s 宽限内完成。（`bridge/tests/process.rs`）

### 状态归属

- 每块状态只有一个主人，命令到主人那里改；daemon 的整机 `status` 是轮询来的派生读模型，不是第二份权威。跨进程交换状态只有两条路：`GetStatus` 拉只读快照、字幕文件发布；无跨进程共享可变状态。
- 桥：开关、待翻译/待播报队列、翻译/投递计数、llama-server 与 TTS 连接状态、字幕记录表与文件。识别服务：识别计数、复核状态、桥连接状态。TTS：合成计数、模型加载状态、任务队列。daemon：生命周期、资源仲裁、整机汇总。

### 翻译

- 翻译模型用 llama-server（llama.cpp 的 C++ 服务程序）独立进程，不链库进 Rust，以隔离崩溃域、解耦构建；模型与启动参数经 `[bridge]` 的 `llama_model_id` 与 `[[bridge.models]]` 统一配置（兼容旧单键 `llama_model`），由 `Config::active_llm_model` 同时供给 daemon 启动参数与 bridge 提示词策略。llama-server 由 daemon 监管，跟随 SPEC-04。（`core/src/config.rs`、`daemon/src/supervisor.rs`、`bridge/src/http.rs`）
- 传输用 Unix socket（llama-server 的 --host 填 .sock 路径），协议沿用其原生 HTTP（OpenAI /v1/chat/completions）。这是系统唯一保留 HTTP 协议之处：不重写第三方推理服务，传输层仍统一 Unix socket。板端需确认 llama-server 支持 --host .sock，不支持则重建 llama.cpp 或暂退 TCP 本机回环。（板端确认仍未做，保留退路）
- Rust 桥当 HTTP 客户端（经 Unix socket 连接），负责推理之外的全部编排：预处理（同音字纠正、术语表、数字归一化）、质检、失败重试（最多 2 次）、上下文管理、落字幕、投递。llama-server 只做翻译推理，目标语由 `[bridge].target_language` 指定。（`bridge/src/http.rs`、`bridge/src/translate.rs`、`bridge/src/quality.rs`）
- 同音字纠错（显式表）：显式纠错表搬成 Rust，有行为测试。（`bridge/src/preprocess.rs:13-26@cfd6c26`、`bridge/tests/process.rs:395-427@b0d9669`）
- 同音字纠错（术语同音索引，拼音匹配、词频过滤）：术语表生成无声调拼音索引，识别文本中与术语同音、写法不同的 2–4 字中文片段换成术语写法；词频不低于 10 的真词不替换。拼音用 pinyin crate 逐字 plain 读音（与 pypinyin 同源，ü 归一化为 v），词频表内嵌 jieba 的 2–4 字高频子集。先显式表、后拼音索引，接入翻译预处理与字幕原文纠错。（`bridge/src/preprocess.rs`、`bridge/data/word_freq.txt`）
- 翻译触发：未开复核在 `final` 触发，开启复核待 `refined` 触发，两次都按整句请求。
- 暂定翻译（`[bridge].provisional_translate`，默认关，S 类）：`partial` 到达时只译新增片段并追加进字幕，不投播报、不进上下文，`final` 到达后以整句译文覆盖。碎片合并（`[bridge].fragment_hold_ms`，默认 `0` 即关，S 类）：内容不足的 `final` 先挂起，与后续句合并后再翻译（标点/引号与 ASCII 单词间按语法拼接），避免半句被补全后播报；译文质检或翻译可重试场景支持最多 1 次退避重试（`bridge/src/translate.rs`）。

### 播报投递

- [x] 投递队列为有界内存队列，不落盘；队满丢最旧并计数，容量为新增参数、板端实测后定。桥里在途队列（待翻译、待播报）均放内存，落盘的是字幕存档与运行时状态文件（见 SPEC-04）。桥崩溃重启丢失在途播报，不补播旧句；译文存档不受影响（见字幕桥，先于投递写入 subtitles.jsonl）。（`bridge/tests/process.rs:572@3537a8a`）
- [x] 播报 TTS 为独立 Rust 进程，不链进桥，以隔离崩溃域、解耦构建；由 daemon 监管，跟随 SPEC-04。桥把合格译文发给 TTS 进程，合成一段发一段，流式喂给 pre 播放，不走变声；输出线程按固定单调网格推进 20 ms 节拍发帧，句内跨段保持单调不增的归一化增益；单句时长预算按真实发音单元（中文/假名/谚文 `420 ms/字`、英文实词 `600 ms/词`、数字 `350 ms/位`、句内停顿标点 + `1.1 s` 基线，钳位 `[2, 45]` 秒）动态估算，并叠加播后静音早停（达到最小有效语音时长后短单句连续 `360 ms` / 长句 `750 ms` 静音即 `20 ms` 淡出收句），流式引擎已交付有效音频后触顶改为 `20 ms` 淡出优雅截断收尾（`total_samples == 0` 仍按超限拒绝并打印错误日志）。引擎由 `[tts].engine` 选择：`pocket` 经 sherpa-onnx TTS 库（C/C++ 接口），`moss` 走纯 Rust ONNX Runtime（`tts/src/moss.rs`）。（`tts/src/synth.rs`、`tts/src/output.rs`）
- [x] TTS 逐段重采样保留跨回调插值状态，只有整句结束才延展最后一采样；整句时长按整数样本计。该契约针对重采样，不改变句内增益策略。
- [x] 翻译质检按字母与数字计字符比，单字符原文允许短词组扩展。测试同时覆盖正常短句、标点变化和过长拒绝；其余质检不变。
- [x] 播报音频采样率：v1 不走变声，TTS 合成后重采样到播放采样率直接喂 pre 播；经变声输出（FUTURE）时在 TTS 进程内重采样到 16 kHz 契约帧喂 RVC，RVC 输入统一 16 kHz。重采样为纯算术、逐块进行，延迟可忽略；算法沿用旧实现。（`pocket` 路径 24k→48k，`moss` 原生 48 kHz 直通；16 kHz 分支为 FUTURE 死代码 `tts/src/resample.rs:32-33@78b9e5f`）
- [x] 桥到 TTS 接口走 Unix socket + 自有协议（定长头 + JSON），不用 HTTP：TTS 为自有 Rust 进程，区别于第三方 llama-server。任务通道默认 `tts-jobs.sock`（run_dir 下），TTS 绑定、桥连接。命令号 0x06xx（任务 0x0610/停止 0x0612）。应答已改标准信封：type 回显请求号、体 status/code/reason/data、utterance_id 放 data（见 SPEC-01）。
- [ ] 桥发参考音色参数：桥只发 text + utterance_id（`bridge/src/speech.rs:119-123@b0d9669`）；`voice_params` 仅校验不生效（`tts/src/jobs.rs:6@2b5fcd6`），音色走配置 reference_wav。注：按句切换音色取决于 TTS 模型能力（当前 sherpa-onnx 固定参考音频），非纯接线问题；v1 单音色不受影响，通道预留待模型支持时接通。
- TTS 控制面：绑定 `tts.sock`（run_dir 下），daemon 连接；命令 `Hello`（`0x0601`）/ `GetStatus`（`0x0602`）/ `TTS_LOAD_MODEL`（`0x0603`）/ `TTS_UNLOAD_MODEL`（`0x0604`），信封见 SPEC-01。`GetStatus` 带合成成功/失败数、是否合成中、模型加载状态（`model_loaded`）、任务队列深度、最近错误。启动支持 `--defer-load` 延迟加载开关（由 daemon `State::should_defer_tts_load()` 动态判定：仅当前请求模式为 `broadcast` 且 RVC 处于空闲直通态时省略，其余情况默认延迟加载）：未加载期间 `TTS_JOB_SUBMIT` 拒绝 `NotReady`（`"TTS model not loaded"`），在途或排队合成期间 `TTS_UNLOAD_MODEL` 拒绝 `Busy`；`MossTts` 将 `reference_codes` 在 CPU 编码后缓存复用，CUDA 会话保持单会话 ORT 分配器并关闭 `session.enable_mem_pattern`。配置读 `[tts]` 段，socket 路径相对 run_dir。（`tts/src/control.rs`、`tts/src/state.rs`、`tts/src/jobs.rs`、`tts/src/synth.rs`、`tts/src/moss.rs`、`tts/src/moss_cuda.rs`）
- 第一版播报原速播放；灵活变速（按时长比例与积压反馈选 1.0–1.5 倍速、保留音高）推迟见 FUTURE。拉伸 DSP 用现成 C 库 libmozart-tempo，控制逻辑与时长模型待启用时搬 Rust。

## 改进点

- 在字幕桥为播报许可引入代次。桥首次处理句末 `final` 时绑定播报资格；等待复核、翻译、投递或重连时不重新获得资格。关停后重新开启不得从桥投递旧代任务，旧句仍更新文字字幕。专项回归覆盖待复核、翻译在途和投递重连（`bridge/tests/process.rs`、`bridge/src/translate.rs`、`bridge/src/speech.rs`）。
- 将播报代次扩展到 TTS 任务、音频输出和 pre 准入。使用同机单调时钟令牌 `issued_ns` 标识桥播报代次；停止建立 `cutoff_ns`，小于截止令牌的任务与帧不得通过，即使延迟到达。严格停止应答等待 TTS 安装截止值及 pre 播放线程处理帧边界。已提交给 ALSA 的尾音自然播完，不以应答宣称声学静音。TTS 和 pre 使用 `frame.h` 的同版播报线包，不能混用旧 `OutputFrame` 发送端。实测与范围见[本机联调报告](../../reports/speech-fence-20261123/RESULTS.md)。

- 复核后再翻译播报：开启复核（`refinement_status = pending`）时，`final` 仅落盘原文字幕不入翻译队列；待 `refined`（`completed` / `failed` / `skipped`）到达后才以最终原文触发单次翻译与 TTS 播报（含终态复核状态校验、空 PCM 防挂起与替换时清理旧纠错字段）。复核未开启（`disabled`）时直接在 `final` 触发一次，消除同一句重复翻译播报两次的问题。（`bridge/src/subtitles.rs`、`asr/src/decoder.rs`、`bridge/tests/process.rs`）
- 复核丢失后有界收敛：等待到 `5 s` 单调时限（`REFINEMENT_DEADLINE`）或识别服务 `startup_id` 变化（`REVIEW_ASR_RESTARTED`）后标记复核跳过/中断，用在线原文继续文字翻译且不补播。桥重启从存档尾部最多 1 MiB、128 条最近 final 按最高修订恢复；仍未决的复核立即标记中断，已完成不重放，迟到复核不覆盖结果。超出读取范围记日志；无法翻译时标明原因。（`bridge/src/subtitles.rs`）
- 字幕常驻与播报解耦：默认 `bridge.speech_enabled = false`、`bridge.translate_enabled = true`；由 `SetOutputMode` 切换时不关闭识别和翻译字幕，`translate_enabled` 跨模式切换保持持久，仅 `broadcast` 模式启用 TTS。用户单独关闭翻译是独立设置，不由模式切换改写。`broadcast` 在无播报帧时静音，不回落到直通输出。验收见[模式往返报告](../../reports/speech-fence-20261123/RESULTS.md)。
- [ ] 端到端 STS 选型边界：8 GB Jetson 端侧暂不以本地端到端中译英 STS 替换现有 `ASR + LLM + TTS` 管线（受限于统一内存与流式生态）；后续若引入云端 STS，仅作为翻译播报模式的可选在线后端，本地管线保留为离线默认兜底。
- [x] 语言链路测试脚本与验收门限加固（步骤 1）：已将 `tools/jetson-language-test.sh` 改为 `startup_mode = "broadcast"` 独占播报隔离并校验 `output_mode.applied == "broadcast"`、`phase == "applied"` 与 `pre.playout_policy == "broadcast_only"`；等待就绪状态连续稳定消除启动首秒竞态，播完后补 `2 s` 尾静音并等待全链路队列及字幕完全排空收敛，采用原子快照避免失败破坏文件；新增仓内可复用核验脚本 `tools/verify-language-run.py`（纯标准库可用，含 23 项正反例自测，`--mode smoke|strict` 如实区分健康硬门限与断句/停顿告警），板端 `tools/jetson-e2e.sh --language` 实测 9/9 必需门限通过（`tools/jetson-language-test.sh`、`tools/verify-language-run.py`）。
- [x] 翻译模型切换至特化小模型与质检误杀修复（步骤 2）：在 `core/src/config.rs` 新增可扩展多模型配置 `[[bridge.models]]`、`llama_model_id`、`glossary_path` 与 `PromptProfile`（`qwen_chat` / `hy_mt` / `custom`，兼容旧 `llama_model`），`daemon/src/supervisor.rs` 按选中模型传递 `-m`、`-c`、`--cache-ram` 等参数；`bridge/src/http.rs` 实现按模板构建请求及术语表、滑动上下文注入；同步完成四项修复——`preprocess::eval_number` 与 `checks.rs` 对齐中文口语省位数字、默认 `max_tokens` 放宽至 `256`、`quality::check` 对英文高频虚词豁免总次数同时保留任意词连续 `>= 3` 次复读拦截、`translate.rs` 对纯 ASCII 英文复核原文直通放行并在有实质变化（去上下文或非零温度）时执行 1 次质检重试；已同步 `docs/config.md`。Jetson 板端已将运行配置切换至 `Hy-MT3-1.8B`（`Q4_K_M`，`hy_mt` 模板、`-c 1024 --cache-ram 64`、`context_window = 2`），7 服务含实时流式 RVC 并发运行 `degraded = []`、`MemAvailable = 1069 MiB`，`jetson-e2e.sh --language` 实测 `11/12` 终句通过、零崩溃零回退。（`core/src/config.rs`、`daemon/src/supervisor.rs`、`bridge/src/{http,preprocess,checks,quality,translate,subtitles,main}.rs`、`docs/config.md`）
- [x] 复核纯标点拦截、无字母数字内容跳过与质检上限调整：`asr/src/review.rs` 复用 `decoder::has_text_content`，将纯标点复核标为 `failed` 并保留在线原文；`bridge/src/subtitles.rs` 复用 `quality::content_char_count`，对无字母数字的 `final` 落盘后直接标记翻译 `skipped`（保持 `sub_finals >= finals`），对无字母数字的 `refined_text` 保留在线原文并记录 `failed` 与原因，同时透传 `refinement_error`；`bridge/src/quality.rs` 对无字母数字译文直接返回 `translation has no alphanumeric content`，并将 `MAX_LENGTH_RATIO` 由 `5.0` 调至 `6.5`（放行正常中译英短句与术语长句扩展）。主机单测与 `tools/ci-local.sh rust/lint/repo` 已通过；未验证项：Jetson 板端实机复测（阻塞原因：尚未部署本次改动至设备；解除条件：部署后运行 `tools/jetson-e2e.sh --language` 验证）。（`asr/src/{decoder,review,tests}.rs`、`bridge/src/{quality,subtitles,translate}.rs`）
- [ ] TTS 合成与播放解耦消除句间空白（步骤 3）：已完成代码实现与主机验证——`tts/src/synth.rs` 拆分 `synth` 合成线程与常驻 `playback_loop` 播放线程（在 `std::thread::scope` 内独占 `FrameWriter`），引入容量为 `1` 的 `PrefetchSlot` 并在播放当前句的同时预合成下一句 PocketTTS LM 与解码阶段，`SEG_BUFFER` 调至 `32` 使预合成短句可完整解码；`tts/src/state.rs` 新增 `in_flight` 原子计数并统一 `SeqCst` 发布顺序，保证仅当合成、预合成槽与播放全部收敛后 `state` 才回落 `"idle"`，同时保持 `TTS_JOB_STOP` / `SIGTERM` 中止契约；弹性变速播放（`libmozart-tempo`）本步未启用，视板端积压实测决定。待验证勾选项：部署至 Jetson 运行 `tools/jetson-e2e.sh --language` 与连续播报实测，确认超过 `1.5 s` 的异常空白占比 `≤ 10%`、单次最大空白 `≤ 2.5 s`、`tts.skipped == 0`。（`tts/src/synth.rs`、`tts/src/state.rs`）
- [x] 轮次结束模型接入（步骤 4 第 1 部分）：`mozart-asr` 接入轻量端侧轮次结束模型 Smart Turn v3（约 `8 MB` INT8 ONNX），以短静音初判加未完结动态延展窗口替代固定 `rule2 = 0.6 s` 单阈值切句；推理在独立评估线程运行（见步骤 5.2.3）。（`asr/src/smart_turn.rs`、`asr/src/decoder.rs`）
- [ ] 双工断句与 VAD 门控升级（步骤 4 剩余）：长句软切与兜底上限已由默认 SAVA 连续流软切（`20 s` 上限、空段前移）及 `1500` 帧（`30 s`）安全兜底替代旧 `700` 帧（`14 s`）重启策略；剩余待启用板端 `sherpa-onnx` 原生内置的 `Silero VAD v5` 将纯底噪挡在识别缓冲之外，外放双讲场景后续再衔接 `SPEC-02` 的回声消除（WebRTC AEC3）。验收：同音频 3 轮重放句数波动 `≤ 8%`、切分边界重合度 `≥ 85%`、短碎句率与句尾未完切率均 `≤ 15%`、超过 `15 s` 连续语音零重启零丢句、全栈剩余可用内存 `≥ 700 MiB`。（`asr/src/decoder.rs`、`asr/src/ffi.rs:503-505,534-537@ac0ac7c`）

- [ ] **同传改造步骤 5（大拆建主线）：双工双向 + 同传状态机**
  1. [x] 目标语方向配置化：`bridge.target_language`（`en` 默认 / `zh`）控制原文直通、内置提示词和质检分派；自定义提示词仍由选中模型提供。
     - 已完成：主机进程测试验证目标为 `zh` 时，英文原文请求模型并发布中文译文，中文原文直通。
  2.1. [ ] 加大压测定位同传质量短板（20261130）：90 s→2×900 s 长段访谈回放（不同偏移段，暂定翻译开启），量化unfinished 切分、暂定片段中途截断（如「be al」）、翻译幻觉候选、mt p95、静默丢弃；产出问题清单与处理方案后再动代码。
  2.2. [x] 暂定翻译 P2 修复（压测问题 2/4）：① 子句边界入队——zh 增量以标点或语气词收尾才发起暂定请求（≥8 字增长，24 字无边界兜底强制刷新）；② 接续模式——`TranslateRequest.continuation` 携带已累积暂定译文作上下文，模型续译新片段而非对残句独立重译。实测（900 s 同口径）：暂定请求 792→72，半词拼接零出现（字母截尾 25% 均为完整词的子句边界）；正式译文 mt p95 4.4 s 未随暂定请求量下降，**证伪队列竞争假设**——p95 根因是长句（115 字）单次生成时延，流式翻译（见步骤 5.2 第 2 项）才是正解，「独立推理通道」缓解 p95 的预期作废。（`bridge/src/subtitles.rs`、`bridge/src/http.rs`、`bridge/src/translate.rs`）
  2.3. [ ] 切分归因与 Smart Turn 异步化（压测问题 3 根因）：归因打点（`decoder.rs cut_final` 记录 reason/frames/silence）900 s 实测——Smart Turn 启用时 `st_p_high` 54、`st_p_mid_silence` 4、`st_force` 1，force 上限生效；但 wall 900 s 仅处理 170 s 样本（19% 实时），`complete_probability` 在实时线程内联执行（每 200 ms 一次 8 s 窗口 mel + int8 ONNX 推理）堵塞音频路径，_dur_max 110 s、gap_max 99 s 皆源于此。修复：Smart Turn 评估移出实时线程（评估线程 + 有界通道，try_send 非阻塞投递尾部样本、try_recv 取最新 p，通道断开时降级 sherpa endpoint），阈值与打点不变。实测（900 s 同口径）：实时覆盖 19%→103%、restarts=0、mt p95 2352 ms 达标；但推理单次耗时高于 200 ms 评估周期，有界队列丢新保旧致判定滞后，`st_force` 成主力切分（57–63 次），unfinished 22–26% 未达 ≤15% 门。**部分达标，饥饿已消除**。修复：请求侧改 latest-value 信箱（`Mutex<Option>`，每 200 ms 覆盖写入最新尾部，评估线程永远计算最新一份；切句即清空在途请求；断线置 stop 位退出评估线程），结果通道只留 1 份。信箱版已实现、双端单测绿，但 900 s 板端复测（双语 int8）判定无效：素材 900 s 播成 1810 s，pre 采集在双语负载下欠载（同期 TTS 播报 1411 s 音频，与双语 ASR、llama 争抢 CPU），句数与边界全部失真（232 句、unfinished 23.7%、over_10s 25.4%、gaps 85）。**测量前提已定位**：采集欠载源于 TTS 合成与采集争抢 CPU（开播报播放拉伸 2.01×，关播报后 1.01–1.02×），语言实测默认 `SPEECH_ENABLED=false`。同时确认「未完句率」判据在无标点中文上近似随机：zh 语料 37.2% 汉字属其虚词表，实测 28.8% 低于随机基线；英文轮恒为 0 亦属伪值（覆盖目标语言时 `zh` 字段装原文）。**20261130 之前以 unfinished 门为依据的判断全部不成立**。当前真实缺陷是中文长句被 10 s 硬上限切：`st_force` 44%（英文 22%）、44.9% 的句子 ≥9.5 s；`P_HIGH=0.8` 与静音 15 帧按英文语料标定，中文需重新标定，但须先做 p 分布打点。
  2.4. [ ] 流式 ASR 主模型切换双语 zipformer（20261130 用户指令）：不顾内存门直接切换（此前 +679 MB 回退的解除条件被用户豁免），板端同口径 900 s 验证中文不退化 + 英文源可用。**回退政策（用户明确）：当前不是实际压测阶段，出现 OOM 不做回退；即使将来回退，也不允许回退到 zh-14M 单语模型——它只支持中文，产品交付物必须双语，它无论如何进不了交付，不构成任何意义上的备选。** 双语 int8 资产在板 `~/mozart-assets/models/asr/sherpa-onnx-streaming-zipformer-bilingual-zh-en-2023-02-20`。**实测（关播报 900 s，双语 int8）**：英文真实录音（Macintosh IIfx 修复片）→ 中文，覆盖率 100.7%、翻译 97/98、mt p50/p95 1200/1806 ms、零重启；中文访谈 → 英文，覆盖率 101.5%、翻译 113/118、mt p50/p95 1584/2161 ms、零重启。中文不退化与英文源可用两项均成立。待修：目标语言为中文时译文写入 `en` 字段（字幕字段语义按「中文源→英文」硬编码）；中文长句被 10 s 上限切（见 2.3）。
  2.5. [ ] 中文语流句末判定取证与重标定（20261130 用户指令）：中文 ASR 无标点、说话人停顿短于 0.3 s，`st_p_mid` 的「静音或句末标点」确认条件不成立，`st_force`（10 s 硬上限）占中文切分 44%、44.9% 的句子 ≥9.5 s，切点由上限而非语义决定。第一步取证（本项）：按句记录切点处 Smart Turn 概率、切点帧能量与语音参考 RMS 之比、句长、切分原因，输出 JSONL 供离线分析；默认关闭，由 `MOZART_ASR_TURN_TRACE` 指向文件时启用。第二步按 p 分布重标定阈值（`SMART_TURN_P_HIGH`、`SMART_TURN_P_MID`、静音确认帧数），新行为加配置开关且默认关闭。**取证结论（20261201）**：中文 118 句里 `st_force` 44 句（37%）的 p_max 中位仅 0.32，80% 全句 p_max <0.5；放宽静音门限最多救回 7%。**阈值重标定路线证伪**——成因是 Smart Turn 对中文句尾判别力不足，不是确认条件不匹配。下一步改为多语/中文轮次模型或能量低谷+VAD 的语义无关软切。已落地默认关闭的取证（`MOZART_ASR_TURN_TRACE`）与三阈值启动覆盖。**中英对照（同阈值 900 s×2）**：硬切段 p_max 中位中文 0.32 / 英文 0.37，两语种各有 78%/68% 的硬切段全句 p_max<0.5，`st_p_mid_silence` 通路正常（p 中位 0.74/0.57）——**阈值重标定在两语种上都没有意义**，属模型判别力限制。差异在能量形态：中文硬切点 rms_ratio 中位 0.12（已在安静处），英文 0.47（语流中段），故谷切对中文最直接，英文需单独验证。**离线判定（`tools/analyze-turn-trace.py`，对齐校验 r=0.998）**：46 个 `st_force` 段在 8–10 s 内**全部**存在严格换气谷（dip<0.25×peak、保持 4 帧、谷后回升），命中中位 8.40 s，即「提前软切」在音频层成立；但谷只是换气点，不保证是句末，`st_force` 应降为兜底。**已实现**：`MOZART_ASR_VALLEY_EARLY=1` 打开提前软切（默认关闭，行为不变；`MOZART_ASR_VALLEY_RATIO` 可覆盖低谷系数），判据为「8 s 起 + 局部凹陷 + 连续 4 帧保持 + 谷后 160 ms 回升 1.5 倍」，回升确认后才切、窗口内无回升则丢弃候选。**三轮板端 A/B + 云判切点质量（20261201）**：宽松谷切（hold 4、dip 0.25×中位）虽把 force 降到 34%/17%，但云端 ASR 判切点落在句子边界仅 **3/10**，比 10 s 硬切的 **5/10** 还差——压 force 不等于改善字幕。改为「长停顿 + 深凹陷」（hold 15 帧=0.3 s、dip 0.2×p75）后切点质量升到 **8/10**，并据此改默认值。另评估 Inworld SAVA（任意语言轮次模型，int8 32 MB）：自切 42 轮/中位 23 s 过粗，但其 per-frame turn 概率有区分力（好点中位 0.39、坏点 0.09，阈值 0.2 时 5/6 vs 1/5），适合当 pause 处切分的语义裁判。待验证：严格判据的板端 A/B；SAVA 阈值扩样。
  2.6. [x] 默认 SAVA 声学-文本联合提前软切：`MOZART_ASR_TURN_MODEL` 默认为 `sava`（可显式设 `sava` 强制启用，或设 `smart-turn` 回退到 Smart Turn）。默认路径在缺失 `ORT_DYLIB_PATH`、`sava/sava_streaming_int8.onnx` 或 ORT 初始化 panic 时记录原因并回退 `sherpa endpoint`，显式 `MOZART_ASR_TURN_MODEL=sava` 缺资产时直接报错退出。SAVA 输入每 40 ms 更新一次状态，取当前帧 `turn` 列 0 概率，与连续静音/低谷门（停顿阈值取语音参考 RMS × `0.30` 与底噪余量较大值；随段长 3–10 s 由 0.52 s 线性放宽至 0.25 s）及分级概率门（随段长 1.8–8 s 由 `MOZART_ASR_SAVA_THRESHOLD` 默认 0.85 线性放宽至 `th_lo`，8–13 s 继续线性放宽至 `0.50` 下限）共同触发；中文左末字为 `的` 或英文句尾弱悬挂词（`SOFT_HANG_EN`）时单独抬高门槛，多字完结词尾（`COMPLETE_ZH_ENDINGS`）放行收句；短段（`< 1.8 s` 或未提交 token `< 4`）在长停顿（`0.80 s`）、高 SAVA 概率与 token 静止（`40` 帧）时允许高置信切分。触发后通过至多 0.45 s 因果前瞻等待 token 词尾完整（切点相对末 token 时间戳延后 6 帧 = 0.12 s，英文非词首续接自动顺延到词尾；若新句 token 在前瞻窗内到达而待切片段仍不足 4 token 则否决切点并入下一句），再经中英悬挂词门（含 `because`/`while`/`since`/`although`/`though`/`unless`/`until`/`before`/`after`/`whether`/`whereas` 等英文从属连词）、中文右首虚词门与二字词粘连门过滤坏切点，并在前瞻否决后继续评估长静音兜底；另有长静音兜底切句（`sava_silence`）：常规完结句尾连续静音 `≥ 1.20 s` 且末 token 静默滞后 `≥ 0.90 s`、悬挂词句尾连续静音 `≥ 1.50 s` 且末 token 静默滞后 `≥ 1.50 s`、长段（`≥ 8 s`）连续静音 `≥ 0.60 s` 且末 token 静默滞后 `≥ 0.60 s` 时，越过短段、虚词否决与 SAVA 概率门强行收句，避免短答、句尾虚词或低置信静音拖到 20 s 硬上限。切出时校验帧级活跃语音（`vad_active || rms >= threshold`），活跃帧 `< 3` 且峰值 RMS `< 0.015` 的纯静音滞后尾音直接丢弃并记取证 `sava_silent_tail`，不发空幻觉 `final`；SenseVoice `"auto"` 复核拦截韩文谚文与日文假名等非目标语种幻觉（标 `failed` 并保留在线文本）。正常切句保持连续解码流不 `reset()`，按 token 游标与时间戳切片提交 `final` 并移交对应 PCM 给复核，仅在长静音或 20 s 流上限且无未提交 token 时复位流；无未提交 token 且连续静音与流时长均满 3 s 时主动空闲复位（保留 0.40 s 预卷回放进流并柔和衰减语音参考 RMS），避免十几秒空白混进下一句送复核或提前拉满段长斜坡，同时不截断轻声起音；20 s 硬上限与无 token 长段前移兜底避免触及 30 s 缓冲致命退出。此模式不启用 Smart Turn、换气谷软切或 sherpa endpoint；启用后运行期推理失败均退出，不静默回退（仅默认入口在初始化阶段缺资产或 ORT 不可用时记录原因并回退 `sherpa endpoint`）。资产及配置见 [SETUP](../SETUP.md#其他资产)，本机压测、信号互补性对照与译文对拍见 [early-segmentation-20261201](../../reports/early-segmentation-20261201/RESULTS.md)。（`asr/src/segmenter.rs`、`asr/src/decoder.rs`、`asr/src/review.rs`、`asr/src/ffi.rs`、`asr/src/main.rs`）
  2.7. [ ] 面向翻译的切分验证：SAVA 与 Smart Turn 是可选实现，不以轮次结束、标点或硬切占比直接验收。用同一批中英录音和同一翻译模型，对照按切点分译与跨切点合译，检查术语、论元和命题关系是否保留，并记录字幕等待时间。文本标注的「推荐切」与「可切」均计为应提交的翻译边界。首个可独立翻译且词尾已识别完整的分句应立即提交，不为等「推荐切」或整句结束额外延后。在本地确认收益后再部署。
     - [x] `mozart-asr` 启动时读取 `MOZART_ASR_TURN_P_HIGH`、`MOZART_ASR_TURN_P_MID` 和 `MOZART_ASR_TURN_MID_SILENCE_FRAMES`。未设置的项沿用默认值；有覆盖时记录全部生效值，非法配置报错退出。
     - [x] 切点前尾词完整性：切点落在词中时识别器尚未吐出最后一个词（本机实测英文 190.76 s 切点只出 `I PULLED THE MO`）。已修复 `asr/src/ffi.rs` 离线配置 ABI 尾字段缺失与本地回放丢帧误判，并验证 `sava` 连续流软切在本机 900 s 真进程回放下真实段文本英文半词切分降为 `0/113`、48 对 Hy-MT3-1.8B 译文致坏 `4/48`（基线 `smart-0` `19/48`、`sava-0` `12/48`）；900 s `release` / 60 s `debug` 压测与零滞后信号互补性对照证实 `SmartTurn` 与 `SAVA` 严格冗余且 `SAVA` 全方面占优，默认切句后端已切换为 `sava`；Jetson 板端 `--language` E2E（9/9 必需门限通过，5/5 `sava_pause`）、双语 120 s 中/英实时测试（各 8/8 必需门限通过，英文字幕末词半词 `0/18`，`mt p50/p95 = 976.5/1882.6 ms`）与常驻 `mozart.service`（RSS `855.8 MiB`，`MemAvailable = 3141.3 MiB`）均实测通过（见 [early-segmentation-20261201](../../reports/early-segmentation-20261201/RESULTS.md)）；`MOZART_ASR_TAIL_FLUSH_MS` 默认仍保持 0（用于 reset 路径按需配置）。
  2. 流式 LLM 转正：`translate_with_timings` 插桩（已实现，env 门控）转为正式流式翻译通道；增量触发：ASR partial（带尾静音判定）先发增量译，final 到达后修订重播；字幕/播报记录词级到达时刻（tokens.jsonl 契约转正为 `bridge` 内建指标）。
  3. 播报选路：按目标语种选 TTS 引擎（`pocket` 无中文，`zh` 方向走 `moss` 多语种，见步骤 7）。
  - 验收：英文音频实时链首译词相对说话结束 `≤ 0.3 s`（增量触发口径）；修订后最终字幕与整句一次性翻译对拍语义一致；播报无碎片句逐条播放；qc 无语种误杀；`jetson-e2e.sh --language` 全过。
  - 实测依据：双语流式 ASR 0% 碎句；Hy-MT 翻译首词 62–64 ms、35 词/s；SI 口径 median 0.82 s 全部耗在等 final；qc 100% 误杀中文输出（[language-si-probe-20261129](../../reports/language-si-probe-20261129/RESULTS.md)）。
- [x] **同传改造步骤 6：双语流式 ASR 上岗**
  - 资产 `asr/sherpa-onnx-streaming-zipformer-bilingual-zh-en-2023-02-20`（int8）已入设备。
  - [x] `asr/src/ffi.rs`：流式 Zipformer 优先使用 `*.int8.onnx`，缺失时回退原文件名。
    - `load_online` 分别为 encoder、decoder、joiner 选文件；主机单测覆盖两种文件名共存和仅有原名的情形。
  - [x] 板端复测（英文 300 s 与 jieshe 60–360 s 同口径，见 [language-si-probe-20261129](../../reports/language-si-probe-20261129/RESULTS.md) 续测）：英文短碎句 `0%`（zh 模型 22.4%，门限 15%）；中文对照 finals 70 vs 120、短碎 18.6% vs 22.5%、句尾未完切 12.9% vs 16.7%，切分不退化且句段更长；复核失败 0；内存增量按 int8 权重尺寸推算 `~175 MB ≤ 300 MB`（推算口径，未逐进程实测 RSS，未验证项）。
  - 中文样本 qc 拒绝偏高（12.9% vs 3.3%）由长句数字听写错误触发 en 向数字校验，归步骤 5.1/8 修复（a32ca3c 已实现，待板端复测）。
  - 未验证项：双语模型在 canonical 最坏并发口径（实时 RVC + 翻译播报同时运行）的稳定性。阻塞原因：内存增量实测超 `300 MB` 门限，且未逐进程实测 RSS；解除条件：板端 `900 s` 同口径压测记录峰值内存与零 OOM 结果。
  - 验收：英文样本实时链短碎句率 `≤ 15%`；中文样本短碎句率、finals 量级与复核失败率不退化；`jetson-e2e.sh --language` 通过。
- [x] PocketTTS 长句按子句标点拆句止血：`tts/src/synth.rs` 的 `precondition` 对规范长度超过 `60` 字符的英文单句，在满足左段 `≥ 28` 字符且句尾剩余 `≥ 20` 字符的安全 `, ` / `; ` / `: ` 处改写为句号（跳过域名/小数点、数字内逗号、日期年份与紧邻标点，跨开引号大写首字），使 PocketTTS 在单次 `synthesize` 调用内按小句借 `stream_callback` 提前吐出首段音频，经有界段通道（`SEG_BUFFER = 32`）与播放线程重叠合成后续小句。板端部署后实测（Jetson Orin Nano 8 GB，停服独占启动运行位 `mozart-tts`，PocketTTS int8 CPU，`threads=2`，提交至收到首帧 48 kHz 音频）：190 字符长句首声 `4168 ms → 1134.6 ms`（464 帧 / 9.28 s 音频，最大帧间隔 `20.2 ms`，无 `>100 ms` 间隙）；113 字符含逗号句 `1624.5 ms`（无逗号同长句 `2754.3 ms`）；26/61 字符短中句保持 `1134.9 / 1661.7 ms` 未退化。未验证项：真实同传 E2E `MT→首声` 延迟与人工连读听感（阻塞原因：主线已转入 MOSS-TTS-Nano，本次仅做单进程运行位复验；解除条件：开播报跑 120 s 访谈录音并人工抽听）。（`tts/src/synth.rs`）
- [ ] **同传改造步骤 7：TTS 引擎换型——MOSS-TTS-Nano**
  - 新目标 MOSS-TTS-Nano（0.1B、48 kHz 双声道、20 语种、原生流式、Apache 2.0、零样本克隆；权重已入设备 `tts/MOSS-TTS-Nano/`）：
    1. 官方 ONNX 导出适配——TTS 半边已导出成功（prefill/decode_step 流式三段式）；tokenizer 半边脚本与已发布 checkpoint 版本错位（`gpt2_config` 缺失），需按 MOSS 模型仓库的 modeling_moss_audio_tokenizer.py 实际结构适配导出脚本。
    2. ort 流式运行时压测（prefill/decode_step 口径）：目标 CPU RTF `≤ 0.5`、RSS `≤ 800 MB`、首包 `≤ 400 ms`（12.5 Hz token 流 + RVQ16）。
    3. [x] 纯 Rust `tts/` 接入 ONNX Runtime、SentencePiece、紧凑 KV 与逐帧 codec；按 `[tts].engine` 切换引擎。（`tts/src/moss.rs`）
    4. [x] 纯 Rust MOSS 升级 CUDA EP + 设备常驻紧凑 KV（`IoBinding` + 可选 CUDA Graph + 动态 `libcudart.so` + `UpdateCUDAProviderOptionsWithValue` 绑定阻塞流）、混合精度 FP16 KV、启动参考 WAV 一次性编码（`codec_encode.onnx` 用后即释）、补齐 `audio_end` 边界标记、修复 `codec_decode_step` `[1, C, N]` 下混，并实现静态 5 帧因果滑窗解码（`L=3, R=1` + 4 ms 交叉淡变，导出脚本 `tools/model/export_moss_codec_onnx.py --step-frames 5`）。板端实测（Jetson Orin Nano 8 GB，`moss-tts-fp16` + ORT 1.32.0 CUDA EP，`bria.wav` 25 帧参考音色）：
       - 独占运行位 6 句中英（35.5 s 音频）：启动 `3.85 s`（含预热），首句 TTFA `93.0 ms`，稳态中文/英文 26–190 字符 TTFA **`60.9–70.2 ms`**（对比 PocketTTS 190 字符 `4168 ms` 降 59×），最大帧间隔 `20.1 ms`（零 `>40 ms` 卡顿），帧边界跳变由单帧 `0.0764 (13.9×)` 降至 `0.0078–0.0119 (0.58×–1.16×)`，峰值 `VmHWM = 1,972 MiB`（`1.93 GiB`）。
       - 全栈隔离并存实测（9 进程全开，`mozart-tts` 切 `moss/cuda`）：`direct` 态 `MemAvailable = 1,710 MiB`、`broadcast` 播报态 `1,643 MiB`（连续中英 560 帧零失败）；切入 `rvc` 实时 TensorRT 变声流后 `mozart-rvc` 涨至 `2,426 MiB`，整机 `MemAvailable` 降至 **`159–161 MiB`**（Swap `427 MiB`，切回 `broadcast` 后 RVC 不释放仍余 `209 MiB`），未触发 OOM 但低于 `700 MiB` 安全红线。
       - 板端显存互斥复测（提交 `0769ef9` 已部署至 Jetson 实测）：已落地 `--defer-load`、`TTS_LOAD_MODEL`/`TTS_UNLOAD_MODEL`、`RVC_UNLOAD_MODEL`、`session.enable_mem_pattern=0` 与 CPU `reference_codes` 缓存；`tools/eval_pipeline.py --mode loopback --vram-stress`（`direct -> rvc -> broadcast -> direct -> rvc -> broadcast` `6/6` 步切换全部通过、`restarts_total = 0`、1122 次采样 `MemAvailable` 最低 `816.7 MiB >= 700 MiB`）与 `tools/jetson-e2e.sh`（退出码 `0`）均已通过，详见 [端到端优化报告](../../reports/pipeline-optimization-20261206/RESULTS.md)（在线 `Broadcast` 校准让位见 [SPEC-04](SPEC-04-daemon.md)）。
       - 未验证项：① 人工听感抽听与英文/中文可懂度验收（阻塞原因：无板端人工试听反馈；解除条件：用户试听已导出的中英 WAV 样本并确认自然度）；② 分词金标批量复核（阻塞原因：仅完成单句逐 id 对拍；解除条件：针对中英访谈语料跑 SentencePiece 与 Python 批量对拍）。（`tts/src/moss.rs`、`tts/src/moss_cuda.rs`、`tts/src/main.rs`、`tts/src/synth.rs`、`tts/src/control.rs`、`tts/src/jobs.rs`、`tts/src/state.rs`、`tools/model/export_moss_codec_onnx.py`）
  - [ ] CUDA 核心独占探针：半精度权重与 KV 合计 ≤ 1 GB，按克隆文本分块长跑 ≥ 180 s 音频；采样峰值 RSS ≤ 2 GB、首块后波动 ≤ 10%、稳态 RTF ≤ 0.5。同 RNG 对照 fp32，记录帧分歧与 PCM 抽查结果。
  - 验收：板端 CPU 实时流式 + RSS 预算 + canonical 最坏并发零 OOM；听感对比 PocketTTS。
  - 实测依据：[cosyvoice-onnx-probe-20261129](../../reports/cosyvoice-onnx-probe-20261129/RESULTS.md) 第四轮。
- [ ] **同传改造步骤 8：双向质检与术语表增强**
  - [x] 质检按目标语分派与双语字幕兼容字段：英文规则不变；中文译文至少含一个汉字，沿用有效字符长度比上限，拦截复读、截断与源文阿拉伯数字缺失（数字核对接受等值汉字数字，并先将无冒号 AM/PM 钟点如 `915 am` 归一为 `9:15` 再拆时分核对），允许源文含叠词时的肯定/感叹词最多连续 3 次及代码混排汉字直通；`target_language == "zh"` 时对全大写英文回声（`translation identical to source`）自动转小写重试一次，并在保留 `zh`/`en` 兼容字段基础上附带 `source_text`/`translated_text`/`target_language`。（`bridge/src/quality.rs`、`bridge/src/checks.rs`、`bridge/src/translate.rs`、`bridge/src/subtitles.rs`）
  - [ ] 术语表双向注入（访谈场景“昇腾/海思/鲲鹏”等领域词）；ASR 听写错误（夕洋→夕阳）靠复核 + 术语表兜底，不改质检。
  - 验收：访谈样本 qc 误杀 `≤ 2%`（20261129 实测中→英 2%、英→中 100%）；领域词译名正确率抽查 ≥ 95%。

## 待讨论

- 无。glossary 编辑与 subtitle clear 留前端模块（见 SPEC-06）。
