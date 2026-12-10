# rvc：变声

状态：讨论中。2026-11-15 起为待办清单，`[x]` 已实现、`[ ]` 未实现，记法见 [SPEC.md](SPEC.md)。最后更新：2026-12-10。

## 边界

- C++ 推理进程：HuBERT、RMVPE、Generator。
- 输入源包括实时麦克风帧和文件任务帧。翻译播报路径见 [SPEC-05](SPEC-05-language.md#播报投递)。
- daemon 侧（Rust）：模式、队列、文件任务、状态。

## 链路分工

文件链路和实时链路的目标、资产与几何不同，分别设计、分别验收，不用文件链路的结果证明实时质量。

| 链路 | 目标 | 资产 | 几何与约束 |
| --- | --- | --- | --- |
| 文件 | 质量优先 | 整段、大窗或动态生成器；可用文件专用 profile | 无实时节拍；优先大窗，小窗只作回退 |
| 实时 | 延迟优先 | 必须实时 front/decoder 与实时 HuBERT/RMVPE；模型可与文件链路不同 | 固定 240 ms 块、2.5 s 过去上下文；淡化 50 ms 与 SOLA 10 ms 为定值，启动 340 ms 可调；输出采样率随模型，块几何由采样率推导 |

- 同一模型可以同时具备文件和实时能力；缺实时资产时只提供文件能力，不静默降级。
- 文件链路的大窗/小窗策略不能直接搬到实时链路；实时链路已有的 SOLA、淡化与启动缓冲按实时约束单独优化。

## 已确认决策（摘要）


- 推理核心保持独立进程，非推理逻辑归 Rust；板端 60 s 长跑确认小缓冲布局成立（1:1、丢弃与欠载零增长、净滞后约 0.5 s），启动缓冲留 C++、音频进程只留小缓冲。
- 实时原生多采样率（32k/40k/48k）已实现：几何由采样率推导，播放固定 48 kHz、边界重采样归 pre；采样率生态调研结论见归档与 `reports/realtime-sample-rate-20261116/RESULTS.md`。
- 实时换模型为断流切换：`StartStream` 重建 `StreamingRvc`，过去上下文、SOLA 状态与音高缓存不跨模型保留，跨采样率重建几何；空闲切换先释放旧 inferencer 防 OOM，活动流期间保持旧模型直到新模型换入。
- 文件链路多模型板端验收通过（40k/48k 共 10 个模型，`frames_in == frames_out`）；空闲切换先释放旧 inferencer 并腾出缓存槽位，避免 TensorRT OOM 回退 ONNX。
- 实时几何单一来源已落地：导出/编译脚本与 C++ 门控镜像同一 JSON 公式；`[rvc.realtime]` 四键接入校验、`StartStream` 与 SPEC-04 Stop/Start 判据；RMVPE 逐块帧数由几何推导并进门控。
- `SetParams`（`0x0308`）在块边界取参数快照、原子更新 `skip_silence`，不重建推理器与流缓冲；模型加载移出控制锁；LoadModel 入口预检与注册表冲突已修复，路径解析与报错归 ModelManager。
- 板端多采样率与换模型冒烟通过（48k↔40k↔32k、overlap 定值拒绝、失败恢复、文件占 GPU 回 Busy）；采集静音时须置 `skip_silence = false` 才真跑推理，否则 `blocks` 恒 0。

## 已确认

- C++ 进程只保留推理：`StreamSession` 封装 `StreamingRvc` 和 `RVCInferencer`；`RealtimeRvcWorker` 与 `AudioWorker` 的外层传输、队列、模式、统计归 Rust。
- 静音和旁路归音频进程；C++ 不实现这两个概念。
- 初始参数随 `StartStream` 下发，`SetParams`（`0x0308`）在下一实时推理块边界生效，保留流缓冲、音高历史与随机状态。换模型仍由 daemon 断流编排。热更判据见 [SPEC-04](SPEC-04-daemon.md)，五键预设见 [SPEC-11](SPEC-11-preset.md)。
- 输出节拍由输入帧驱动：C++ 每收到一帧输入就回一帧输出，输出环不足时补零。启动缓冲留在 `StreamingRvc.startup_delay_out`（默认 340 ms，`startup_delay_ms` 旋钮），音频进程只保留小缓冲吸收送达抖动。大缓冲只有一个主人。
- [ ] 1:1 泵假设采集与播放时钟同源；使用不同声卡时，长期漂移会导致周期性欠载或缓冲增长，需时钟漂移补偿（见 [FUTURE.md](../FUTURE.md)）。推迟项，未实现。

## 接口约束

- 粗粒度边界：数据面只有“输入帧进、输出帧出”，控制面只有加载、清单查询、启动、停止、重置、在线调参和状态查询；不暴露张量、引擎和 stream。
- 数据面沿用 core 的帧契约：16 kHz 输入，一帧一条消息。实时输出按模型原生采样率（32/40/48 kHz）填 `sample_rate` 与 `valid_samples`；文件输出仍固定 48 kHz，离线收尾重采样。字段与偏移见 SPEC-01。（`rvc/src/rvc/audio_worker.cpp:137-139@4daf2c3`、`rvc/src/rvc/file_worker.cpp:116-117@72f2655`）
- 文件转换复用帧数据面：C++ 只收帧/发帧、不接触文件，对端是 pre（实时）还是 daemon（文件）无感知。文件帧发送必须不丢（阻塞/流控，区别于实时的非阻塞丢弃）；输出 socket 由数据面对端绑定（实时 pre、文件 daemon），实时/文件互斥故不冲突，切换时交接绑定。（`rvc/src/rvc/file_worker.cpp:67-127@d2e9667`、`rvc/transport/unix_dgram_stream.cpp:290-311@857ba46`）
- 文件模式收齐帧后批处理。输入峰值归一化至 0.95，再做 48 Hz 高通并提取整段基频（F0）。生成器按引擎形状选择整段或分窗重叠淡化。拼接后裁掉填充区，按当前模式处理增益，再重采样与限幅。文件分窗几何见 [SPEC-12](SPEC-12-file-chain-params.md)。分块流式见 [FUTURE.md](../FUTURE.md)。
- 错误用返回码或状态原因表达；不跨进程抛异常，不传 C++ 容器和指针。
- 内存所有权明确：消息自带长度，谁分配谁释放，进程间不共享裸指针。
- 线程模型：Rust 调度独占模式和队列；C++ 进程内单推理线程；控制命令不阻塞音频路径。（模型加载不占控制锁：`rvc/control/stream_session.cpp`）
- 协议和配置带版本号；不兼容时拒绝并给出原因。
- 状态可查询：队列深度、丢弃计数、推理耗时、模型版本；不向 Rust 实时线程回调。
- [ ] 若以后并入同一进程，改为粗粒度 C ABI：不透明句柄、调用方提供缓冲、无 STL 类型跨边界。条件项，未触发。

## 参数边界

| 层 | 提供方 | 内容 |
| --- | --- | --- |
| 进程启动 | 部署配置 | `device`、`half`、`cache_limit`；模型路径由 `[[models]]` 注册表提供（回退 `models_dir` 扫描）；特征引擎路径可选，缺省自动发现 |
| `LoadModel` | Rust 控制命令 | `model_id`；C++ 读 `config.json` 并报告 `capabilities` 和模型版本 |
| `StartStream` | Rust 控制命令 | `kind`、`model_handle`、`pitch_shift`、`index_rate`、`rms_mix_rate`、`protect`、`f0_method`、可选 `manual_params`；实时另带四个可选 `[rvc.realtime]` 旋钮；文件另带 `total_frames`、可选 `total_samples` |
| `SetParams` | Rust 控制命令 | `pitch_shift`、`index_rate`、`rms_mix_rate`、`protect`、`f0_method`、可选 `manual_params` 与 `skip_silence` |
| C++ 内部 preset | C++ | `StreamingRvc` 的分块、历史、淡化、SOLA 和启动缓冲参数 |
| Rust / 音频进程 | Rust | 播放侧小缓冲、静音 / 旁路、数据面队列；340 ms 启动缓冲留在 C++，不重复设大缓冲 |

- `kind` 只分 `realtime` 和 `file`。C++ 按模型能力选择实时资产或 quality / full-history preset；缺实时资产时拒绝实时，不静默降级。
- 文件模式的 `total_frames` 必填，类型为正整数 u32，表示本次输入帧数。C++ 收齐后开始整段推理；取消仍用 `StopStream`。`total_samples` 可选，类型为 u64，表示 16 kHz 输入的有效采样数。显式传入时须在 `1..=total_frames × 320` 内；C++ 在推理前据此裁掉尾帧补零。省略时保留全部帧样本。实时模式忽略这两个字段。
- `manual_params` 在两个请求中只接受布尔值；省略时取 `false`。daemon 校验 TOML，rvc 只从会话请求接收此值。
- `filter_radius` 在旧 C++ 里只保存、未参与计算，v1 不放进 `StartStream`、不暴露死参数；保留为 FUTURE 提升项，推迟实现 F0 中值滤波，见 [FUTURE.md](../FUTURE.md)。
- [ ] 若板端实测小缓冲扛不住抖动或时钟漂移，再把大缓冲搬到音频进程，同时把 `startup_delay_out` 设为 0 并重测首帧。条件项，未触发。

## 塑形与备用手动调参

| `manual_params` | 模型有 Sculptor | 两条链路的行为 |
| --- | --- | --- |
| `false`（默认） | 是 | 用 L2 因果意图塑形器的融合特征、基频与增益；不移调，不做索引检索、清辅音保护或 RMS 包络跟随 |
| `false` | 否 | 跑固定中性基线：移调 0、检索比 0、RMS 混合比 1、`protect = 0.33`（未检索，不改变特征） |
| `true` | 任意 | 旁路塑形器，按会话参数执行手动移调、索引检索、清辅音保护和 RMS 包络跟随 |

- 实时均不插值无声帧；手动实时的 `protect = 0.5` 跳过混合。文件的非塑形路径保留原有线性插值；手动文件对插值后仍无基频的已检索特征执行保护，`protect = 0` 跳过混合。
- `LoadModel` 加载可选的 `sculptor.onnx` 或 `sculptor.engine` 及 `sculptor.json`。资产与实时前段共享定长帧数；加载失败则拒载，不静默回退。成功后 `capabilities` 含 `sculptor`，表示可用资产，而非开关状态。`sculptor.json` 为模型目录中的独立元数据，`RVC_CALIBRATE` 无条件按严格 JSON 校验读取其中的 `target_f0` 等字段（不依赖 `sculptor.onnx` 或 `sculptor.engine` 是否存在，缺失或损坏明确报错，严禁回退 `228.0f` 默认值）。索引在加载模型时预载。缺少索引可加载，存在但读入失败则拒载。热切进入手动模式时不在推理块线程读盘。
- 塑形输出按帧拼接对数 F0、清浊音判别值、分贝增益和融合后的 HuBERT 特征。清音帧的 F0 为零，不做无声插值。增益先夹紧到 ±4 dB，再做标准差为 6 帧的高斯平滑。两种模式输出均做 0.99 峰值限幅。
- 实时意图与未移调 F0 历史沿同一帧轴推进。音高重算重叠帧；意图只计算丢弃 RMVPE 右缘后一块中新进入的帧。跳过静音块时滑动并补零，不推进意图 EMA。手动模式保留历史。
- 文件按真实音频时间轴计算局部意图；从整段 F0 中取真实帧。填充区不推进指数移动平均（EMA），生成器的填充帧按对应边界延拓。文件不读写实时缓存。文件和实时复用同一 280 帧引擎：首窗保留全部有效输出。后续每窗提交一个 8 帧因果块。续窗首个保留帧可用的感受野为 `front_frames - sculptor_hop_frames + 1`，含当前帧（默认 273 帧）。末窗右侧延拓，只提交有效帧；每窗检查取消。
- `tools/model/export_sculptor_onnx.py` 只导出融合特征。导出拒绝超过续窗感受野的模型；输出形状、有限值和对拍误差通过后才原子替换资产。`--fused` 仅为旧命令兼容。
- 文件三条生成器路径均使用同一真实帧轴上的塑形结果。分窗的激励相位从塑形 F0 累计，增益在裁掉填充后应用一次。生成器返回短于其帧数对应的采样数时，本次推理失败。

## 控制消息

- 控制面传输：Unix `SOCK_SEQPACKET`，可靠、保留消息边界；数据面保持 Unix `SOCK_DGRAM`。
- 消息格式：定长头 + JSON 体。头含 `magic`、`version`、`type`、`request_id`、`body_len`。
- 命令：`Hello`、`LoadModel`、`ListModels`、`StartStream`、`StopStream`、`ResetStream`、`GetStatus`、`SetParams`（`0x0308`）、`ReloadRegistry`（`0x0309`）、`Calibrate`（`RVC_CALIBRATE`，`0x030A`）、`UnloadModel`（`RVC_UNLOAD_MODEL`，`0x030B`）。不提供 `Shutdown` 命令；退出用 SIGTERM。（`core/src/ctl.rs:186-204@e65873f`、`rvc/control/stream_session.cpp:159-205@e65873f`、`rvc/main.cpp`）
- 响应：`request_id` + `status`（`ok` / `error`）+ `code` + `reason` + 可选体（错误响应遵循 `core/src/ctl/schema.rs`，`data` 恒为 `null`，数值诊断写入 `reason`）。
- 错误码：`InvalidArgument`、`NotLoaded`、`NotReady`、`Busy`、`Unsupported`、`InferenceFailed`、`Internal`。
- `Hello` 做协议版本握手；不兼容时拒绝并关闭连接。
- `StartStream` 携带参数边界表中的会话参数；已有活动流时返回 `Busy`，daemon 须先 `StopStream`。`SetParams` 在实时流活动期间于下一推理块边界无中断生效：未加载模型返回 `NotLoaded`，无活动流返回 `NotReady`，文件流活动返回 `Busy`，参数越界或类型不符返回 `InvalidArgument`（`rvc/control/stream_session.cpp`、`rvc/src/rvc/inferencer.cpp`、`rvc/src/rvc/streaming_pipeline.cpp`）。`StopStream` 停止收新帧，等当前推理块结束后返回：实时约 240 ms，文件停在下一个检查点（整段 F0 前后、Generator 窗/引擎调用前后）；`GetStatus` 只读原子快照，不阻塞推理线程。（`rvc/control/stream_session.cpp`、`rvc/src/rvc/audio_worker.cpp:63@938e788`、`rvc/src/rvc/file_worker.cpp:38-46@857ba46`、`rvc/src/rvc/inferencer.cpp`）
- `Calibrate`（`RVC_CALIBRATE`，`0x030A`）接收空对象 `{}`，要求已加载模型（否则 `NotLoaded`）且无活动流或文件任务（否则 `Busy`），先强校验 `sculptor.json` 再绑定 `rvc-in.sock` 采集 250 个 `InputFrame`（5.0 s 干声，6,000 ms 截止），在 `15,000 ms` 预算内单次特征提取并完成四步闭环评估，返回推荐四参数与 8 项 `diagnostics`；全程不写配置文件、不改流或路由状态（详情见「闭环一键试音校准（RVC_CALIBRATE）」）。
- `ListModels` 返回模型目录清单，每项含 `id`、`exists`（资产齐全可加载）、`loaded`（当前已加载）。只读，不加载模型、不阻塞推理线程；供 CLI `model list`（入队不预检，见 SPEC-10）。（`rvc/src/rvc/model_loader.cpp`）
- 状态字段：`state`、`model_id`、`model_version`、`capabilities`、`stream_kind`、`manual_params`、`frames_in`、`frames_out`、`frames_dropped`、`blocks`、`inference_ms_last` / `avg` / `p95`、`queue_depth`、`last_error`。`manual_params` 是活动流最后接受的开关值，供 daemon 观察；没有活动流时为 `null`。（`rvc/control/stream_session.cpp`）
- 文件模式下 `blocks` 按 Generator 窗计数，供 daemon 推导文件转换推理进度（见 SPEC-04）。（`rvc/src/rvc/file_worker.cpp:59,150@c56bb88`）
- Rust 每秒轮询一次状态；C++ 不向 Rust 实时线程回调。
- 控制消息由 daemon 发送；音频进程不参与 C++ 控制面。C++ 进程崩溃由 daemon 重启，重启后重发 `Hello` / `LoadModel` / `StartStream`。

## 模型注册表

TOML 顶层 `[[models]]` 数组声明可用模型，每项含 `id`、`type`（rvc/asr/tts/llm）、`path`。

- `LoadModel(model_id)` 在注册表中按 id + type=rvc 查找 path，不再拼 `models_dir/model_id`；注册表为空时回退 `models_dir/model_id`。入口不预检目录，路径解析与报错归 ModelManager。（`rvc/control/stream_session.cpp`、`rvc/src/rvc/model_loader.cpp`）
- `ListModels` 返回注册表中 type=rvc 的全部条目；注册表为空时回退扫描 `models_dir` 子目录。（`rvc/src/rvc/model_loader.cpp`）
- 注册表为空时保持旧行为，向后兼容。
- [x] 注册表热重载（`RVC_RELOAD_REGISTRY` `0x0309`）：接收 daemon 下发的最新 `type = "rvc"` 模型列表，在控制锁内原子替换 `ModelManager::registry_` 并锁外清理已移除或路径变更的空闲缓存条目，不中断活动流、不重载共享特征引擎；元数据不进入推理进程，详见 [SPEC-13](SPEC-13-model-management.md)。（`rvc/src/rvc/model_loader.cpp`、`rvc/control/stream_session.cpp`、`tests/test_rvc_control.cpp`）
- 特征引擎路径（hubert_path / rmvpe_path / realtime_hubert_path / realtime_rmvpe_path）可选；缺省时从 `models_dir` 按约定文件名自动发现（`hubert_base_dynamic.onnx`、`rmvpe_dynamic.onnx`、`hubert-realtime.onnx`、`rmvpe-realtime.onnx`），找到即用，找不到报错。显式配置优先。见 `rvc/config/rvc_config.cpp` 的 `load_rvc_config`。

## 实时几何与资产参数

实时几何、资产形状与编译参数的单一来源是 `tools/model/realtime_chain_params.json`，三段：`model_contract` 只读训练常量、`geometry` 自由参数、`compile` 编译参数。运行时门控与导出/编译脚本镜像同一套公式，取代「C++ 常量、CLI 手填、门控字面量」三处手动同步。会话五参数归参数边界与 [SPEC-11](SPEC-11-preset.md) 预设（两链共用、按模型存）；文件链几何归 [SPEC-12](SPEC-12-file-chain-params.md)；`[rvc.realtime]` 旋钮文件链不读不扫。

`geometry` 段还定义四个非形状旋钮的默认值（`crossfade_ms`、`sola_search_ms`、`startup_delay_ms`、`skip_silence`）与启动缓冲上限 `startup_delay_max_ms`。C++ 侧常量、默认值、上限与整除模数集中在 `rvc/include/rvc/realtime_geometry.hpp`，`validate_realtime_knobs` 单点判定范围、整除与 overlap 定值，`StartStream` 入口与 `AudioWorker` 默认值都引用它。Rust 侧 `core/src/config.rs:390-408@e99a033` 镜像同一套值。两侧由对拍测试钉住：`tests/test_rvc_realtime_params.cpp` 运行时读 JSON 逐项比对 C++ 常量、按 32k/40k/48k 独立重算几何，并校验 `validate_realtime_knobs` 的接受与拒绝分支；`core/src/config.rs` 的 `realtime_knobs_mirror_params_json` 读同一 JSON 比对 Rust 常量。

### 推导公式

帧率：生成器 100 Hz（hop 160 @ 16 kHz）、HuBERT 50 Hz、倍频 2。输入固定 16 kHz；输出采样率 `sr` 取模型原生值（32000 / 40000 / 48000），升采样比 `sr / 16000`。设 `W = window_samples`、`P = past_context_samples`（16 kHz 样本），`C = crossfade_max_out`、`S = sola_search_max_out`（48 kHz 契约参考样本，运行时按 `sr` 同比缩放）：

- `overlap_out = (C + S) × sr / 48000`；`margin_16k = (C + S) / 3`（按契约参考值算，与 `sr` 无关）
- `front_frames = (P + W + margin_16k) / 160`；`skip_head = P / 160`
- `return_frames = decoder_frames = (W + margin_16k) / 160`
- `hubert_samples = front_frames × 160`；`model_frame_out = sr / 100`；`output_frame_samples = sr / 50`
- `decoder_out_samples = return_frames × model_frame_out`；`output_hop = W × sr / 16000`（接缝网格周期）
- `flow_head = skip_head − 24`；`latent_frames = front_frames − flow_head`；`decoder_head = skip_head − flow_head`

16 kHz 侧帧数与 `sr` 无关，输出侧样本数按 `sr` 缩放。48 kHz 当前值：overlap 2880、margin 960、front 280、skip 250、return/decoder 30、hubert 44800、decoder_out 14400、hop 11520、flow_head 226、latent 54、decoder_head 24、每帧 960。40 kHz：overlap 2400、decoder_out 12000、hop 9600、每帧 800。32 kHz：overlap 1920、decoder_out 9600、hop 7680、每帧 640。（代码确认：`rvc/include/rvc/realtime_geometry.hpp`、`rvc/src/rvc/audio_worker.cpp:64-73@72f2655`、`tools/model/realtime_chain_params.py:50-137@d8ef383`）

RMVPE 前端 mel 128 带、n_fft 1024、hop 160、30–8000 Hz、HTK Slaney（代码确认：`rvc/src/rvc/feature_extractor.cpp:351-352@4daf2c3`）。实时块帧数 32 是 `rvc/include/rvc/realtime_geometry.hpp` 的契约常量。逐块帧数由几何推导：`f0_samples = W + 800`，向上补到 `32 × 160` 的倍数再减 160，mel 帧数再向上补 32 倍数。引擎门控和补整见 `rvc/src/rvc/feature_extractor.cpp`。`emb_channels`/`inter_channels`/`source_dim` 由模型定，门控校验 front emb 一致（`rvc/src/rvc/pipeline.cpp:236-240@72f2655`），不入 JSON 常量。

边界：运行时 `crossfade + sola` 恒等于 `overlap_out`（两键锁为定值，见下方旋钮表）；`P`、`W`、`(P + W + margin_16k)` 整除 160；`return ≤ latent`；`decoder == return`；RMVPE 帧数 32 倍数；模型原生采样率须属 {32000, 40000, 48000}（`is_supported_realtime_sample_rate`）。ms 旋钮整除约束：`startup_delay_ms % 20 == 0`（契约帧网格 20 ms）。overlap 锁为定值 60 ms 后天然落在模型帧网格（10 ms）上，入口不再重复校验该整除（不写不会被触发的守卫）；解耦放开范围时须恢复。违反在入口回 InvalidArgument，不到推理层抛异常。

### 资产生产与运行时

每模型一套 front/decoder（同 pth 成对），共享一套 hubert-realtime/rmvpe-realtime。导出默认值从 JSON 推（`--front-frames/--skip-head/--return-frames/--decoder-frames`、`--samples`、`--frames`），CLI 覆盖仅实验、登记注明偏离。编译校验定长与推导形状；`compile` 段当前写死脚本、`--fp16` 已暴露。引擎绑设备板上编译，build-manifest 记几何来源与哈希。形状类（W/P）改值即新资产变体，v1 单 profile，变体命名待多 profile 阶段定。decoder 输出长度取模型 `dec.upp`（即原生采样率 / 100），采样率同样是资产变体维度；front 形状与采样率无关。（`tools/model/export_generator_split_onnx.py:176@6c14c5c`）

门控 `supports_realtime_streaming` 读 `derive_realtime_geometry(model_sr)` 的推导形状，不写字面量：采样率属支持集、HuBERT 样本数、RMVPE 帧数、front 帧数与 emb 通道、decoder 帧数逐项比对引擎形状（`rvc/src/rvc/pipeline.cpp:211-241@72f2655`）。`[rvc.realtime]` 段存非形状类旋钮，实时独有、不进预设（与模型无关，全局一套）：

| 键 | 默认 | 边界 | 生效 |
| --- | --- | --- | --- |
| `crossfade_ms` | 50 | 定值 50，偏离拒绝 | StartStream |
| `sola_search_ms` | 10 | 定值 10，偏离拒绝 | StartStream |
| `startup_delay_ms` | 340 | 0..=15000，且 % 20 == 0 | StartStream |
| `skip_silence` | true | bool | StartStream / SetParams |

`crossfade_ms + sola_search_ms` 锁为定值 60 ms（50 + 10），等于最大 overlap。入口按「各自 ≤ 上限且和 == 60」判定，等价于两键各锁定值，任何偏离都拒绝；拒绝原因写明「引擎形状按最大 overlap 固定，可调 overlap 尚未实现」。定值按 48 kHz 契约换算：`crossfade_max_out 2400 / 48 = 50`、`sola_search_max_out 480 / 48 = 10`、两者之和 `2880 / 48 = 60`；各采样率的 max_out 同比缩放，故 ms 边界与采样率无关。ms 按模型输出采样率换算样本。`startup_delay_ms` 与 `skip_silence` 不参与块几何，保持可调；前者上限 15000 来自 C++ 输出环 16 s @48 kHz 留 1 s 余量（`rvc/src/rvc/streaming_pipeline.cpp:24@4daf2c3`）。

锁定原因是分析窗尚未与引擎形状解耦（代码确认）。资产按 `overlap_ref = 2400 + 480 = 2880` 固定，推出 `margin_16k 960`、front 280 帧、decoder 30 帧（`rvc/include/rvc/realtime_geometry.hpp:142-159@72f2655`）；`StreamingRvc` 的分析窗却按实际旋钮值算（`rvc/src/rvc/streaming_pipeline.cpp:40-43@72f2655`）。淡化 40 ms + SOLA 10 ms 得分析窗 279 帧，与引擎 280 帧不符，推理层每块抛异常、输出补零（`rvc/src/rvc/streaming_pipeline.cpp:286-296@2ac8de0`）。只有默认 50 + 10 = 60 ms 与引擎形状一致；main 上这两个值是写死常量，永远匹配。锁为定值即回到 main 的既有几何行为，音质不退化。解耦做法与解除条件见改进点「淡化与 SOLA 真正可调」。

延迟影响（推断，按代码公式推算，非实测听感）：48 kHz 单块 decoder 输出 = 11520 样本 + 淡化 + SOLA，默认 14400 样本 = 300 ms。淡化调小 10 ms 只省 10 ms 块长，而净滞后约 0.5 s 中 400 ms 是启动缓冲（板端实测见 `reports/realtime-pipeline-20261112/RESULTS.md`）。降延迟的可用旋钮是 `startup_delay_ms`，不是调小淡化。

四键归 R 类运行时键（overlap 两键只接受定值）：`config set` 修改 `skip_silence` 走 `SetParams` 块边界无中断生效，`startup_delay_ms` 走 `StopStream`→`StartStream`（[SPEC-04](SPEC-04-daemon.md)，`daemon/src/services.rs`），复用同一失败恢复与降级语义。形状类不做运行时调参。

验收：形状推导 C++/Python 双镜像单测（`tests/test_rvc_window_geometry.cpp` 黄金锚点、`tests/test_rvc_realtime_params.cpp` 读 JSON 对拍并按 32k/40k/48k 重算、`tools/model/test_realtime_chain_params.py`）；旋钮范围、整除与 overlap 定值拒绝由 `validate_realtime_knobs` 与 `core::config` 两侧单测钉住；流式 golden 对拍按变体跑（`run_streaming_reference.py` 24 帧窗参考需泛化到契约块长）；板端按 [RVC-FILE-BENCHMARK](../RVC-FILE-BENCHMARK.md) 四层适配实时（接缝网格 = `output_hop`），记推理耗时/净延迟/接缝伪影比/音分配对差，变体入 `reports/`；非形状类固定形状扫 `startup_delay_ms` 与 `skip_silence`，按延时 + 效果定值，crossfade/sola 扫描待解耦后做。

## 闭环一键试音校准（RVC_CALIBRATE）

### A. 前置准入与 `sculptor.json` 强校验（顺序不可颠倒）

1. **请求体校验**：`RVC_CALIBRATE`（`0x030A`）请求体必须为空 JSON 对象 `{}`（拒绝非对象或未知字段，回 `InvalidArgument`）。
2. **模型与引擎就绪校验**：已加载模型 `model_id` 非空且处于就绪态（否则 `NotLoaded`）；至少一套可用合成引擎已加载（实时 `front` + `decoder` 或离线生成器，否则 `NotReady`）。
3. **单推理线程互斥校验**：`worker_ == nullptr`（当前无实时流或文件任务在运行；否则回 `Busy`）。
4. **`sculptor.json` 快速失败校验（必须在绑定 `rvc-in.sock` 等待 5 s 之前执行）**：从已加载模型目录无条件读取并解析 `sculptor.json`（不依赖 `sculptor.onnx` 或 `sculptor.engine` 是否存在，**严禁回退 `228.0f` 默认值**）：
   - 文件缺失或不可读 → 返回 `NotReady`（`reason` 前缀 `"sculptor.json missing"`）。
   - 严格 JSON 类型校验（对齐 `rvc/src/rvc/sculptor.cpp` 并阻断布尔隐式强转）：`gender` 必须为严格 JSON 整数 `+1` 或 `-1`（**显式拒绝布尔值 `true`/`false`**）；`target_f0 > 0`、`target_f0_std >= 0`、`softness ∈ [0, 1]` 必须为有限 JSON 数值（显式拒绝布尔值与字符串）→ 任一项不符返回 `NotReady`（`reason` 前缀 `"sculptor.json malformed: ..."`）。

### B. 干声传输契约（方案 A：`rvc-in.sock` 直采）

- 干声传输不经由控制面 JSON 载荷（避开 `MOZART_CTL_MAX_BODY_BYTES = 65536` 上限）、不改动 [SPEC-02](SPEC-02-pre.md) 协议，并恪守「C++ 不碰文件」。
- `RVC_CALIBRATE` 直接对配置的 `input_socket`（默认 `rvc-in.sock`）执行 `unlink` + `bind`（`AF_UNIX` `SOCK_DGRAM`，增大 `SO_RCVBUF` 至少容纳 `>= 250` 帧），**不连接也不触碰 `rvc-out.sock`**。
- 在 **`6,000 ms`** 采集截止时限内接收 **`250`** 个有效 `mozart_input_frame_t` 数据包（`MOZART_INPUT_PACKET_MAGIC`，16 kHz 单声道 `f32`，每帧 `320` 样本 / `20 ms`，总计 `80,000` 样本 = `5.0 s`）；超时仍不足 `250` 帧返回 `NotReady`（`"insufficient dry audio frames captured"`）。收齐或失败后**立即 `close(fd)`**，再进入质量门控与闭环评估。
- 可测试性：独立单测或协议桩可直接向 `rvc-in.sock` 注入符合 `InputFrame` 线格式的 `320` 样本整数倍合成帧，无需依赖 ALSA 或 `pre` 进程。

### C. 输入质量与有效人声 / 信噪比门控（`InvalidArgument`）

所有电平、峰值与 RMS 门控均基于**未归一化的原始 16 kHz PCM** $x[0\dots N-1]$；F0 与 mel 特征在 `48 Hz` 高通副本上提取（单次前向提取并跨四步复用）。门控严格按以下顺序执行：

1. **有限性、对齐与时长校验**：全部样本须 `isfinite`，采样数满足 `N % 320 == 0` 且时长 `1.0 s <= N / 16000 <= 10.0 s`（实时 `rvc-in.sock` 采集固定 `80,000` 样本 / `5.0 s`）；任一不符返回 `InvalidArgument`。
2. **削波检测**：计算 `peak = max(|x|)` 与 `clip_ratio = mean(|x| >= 0.999)`；若 `peak >= 0.999` 且 `clip_ratio >= 0.001` → 返回 `InvalidArgument`（`"input audio is clipping ..."`）。
3. **静音检测**：按 `100 Hz` 网格（hop `160`、居中 `320` 样本 RMS $E_t$）计算 `input_peak_dbfs = 20 * log10(max(peak, 1e-12))` 与 `max_t E_t`；若 `input_peak_dbfs < -50.0 dBFS` 或 `max_t E_t < -55.0 dBFS` → 返回 `InvalidArgument`（`"input audio is silent or too quiet"`）。
4. **单次特征与索引提取**：提取 `100 Hz` RMVPE F0（`[50, 1100] Hz`，`salience > 0.03f`）与 `50 Hz` HuBERT 特征 $h_k$；若模型已加载有效且维度匹配（`d = 768`、`ntotal > 0`）的 FAISS `.index`，单次执行 `r = 1.0` `IndexSearch`（`nprobe = 1`、`k = 8` 平方反距离加权，倒排列表候选不足 `8` 时跳过该帧），缓存检索特征 $\hat{h}_k$ 与最近质心 $c_k^*$。
5. **底噪与 SNR 估计（含数字静音缺口与陡降悬崖守卫）**：
   - 有效有声帧集合 $V_{\text{f0}} = \{t : f_0[t] > 0 \text{ 且 } E_t > -55.0\text{ dBFS}\}$，`voiced_frames = |V_f0|`，`voiced_duration_s = 0.01 * voiced_frames`，`voiced_ratio = voiced_frames / T`。
   - 过滤近似数字零缺口帧：`active_e = {E_t : E_t > -120.0 dBFS}`（若为空则回退全部帧；既排除 `-240 dBFS` 数字零缺口，又保留 16-bit `-95 dBFS` 与 24-bit `-105 dBFS` 真实轻声停顿）。在 `active_e` 上计算 `p3`、`p5`、`p10`。
   - **缺口悬崖守卫**：仅当 `(p10 - p3) > 6.0 dB` **且不满足** `(p3 < -80.0 dBFS && p10 > -55.0 dBFS)`（拦截 16-bit 1-LSB `-90.3 dBFS` / `-95 dBFS` 抖动静音缺口拉塌高噪底，同时保留真实低噪停顿）时取 `noise_floor_dbfs = p3`；否则若 `voiced_ratio > 0.70` 取 `p5`；否则在无声活跃帧 `unvoiced_active_e` 不少于 `20` 帧时取 `min(p10, percentile_15(unvoiced_active_e))`（不足 20 帧取 `p10`）。
   - `speech_dbfs = median({E_t : t ∈ V_f0})`（`voiced_frames == 0` 时取 `p85(E)`），`snr_db = speech_dbfs - noise_floor_dbfs`。
6. **噪声压垮 F0 优先判定**：若 `voiced_frames < 50` 且 `noise_floor_dbfs > -45.0 dBFS` 且 `snr_db < 10.0 dB` → 优先返回 `InvalidArgument`（`"low SNR (... dB < 10.0 dB, noise_floor=... dBFS)"`）。
7. **有效人声门控**：若 `voiced_frames < 50`（即 `voiced_duration_s < 0.50 s`）→ 返回 `InvalidArgument`（`"insufficient voiced speech (... frames / ...s < 0.50 s)"`）。
8. **低 SNR 门控（含连续清唱条件放宽）**：仅当 `voiced_ratio > 0.90` 且满足（`noise_floor_dbfs <= -40.0 dBFS` 或「高周期性洁净人声：如高周期显著度 / 低周期误差 `cmndf <= 0.08` 且未滤波原始 PCM `noise_floor_dbfs <= -25.0 dBFS`」，防止极低频轰鸣绕过）时，豁免零停顿自举导致的 `< 10.0 dB` 误判；否则只要 `noise_floor_dbfs > -55.0 dBFS` 且 `snr_db < 10.0 dB` → 返回 `InvalidArgument`（`"low SNR (... dB < 10.0 dB, noise_floor=... dBFS)"`）。

### D. 四步闭环校准算法

1. **Step 1 — `pitch_shift`**：计算 `round(12 * log2(target_f0 / user_median_f0))` 并夹紧至 `-12..=12` 整数；按 `interpolate_unvoiced = false` 生成缓存 `(pitch, pitchf)` 供后续步骤复用。
2. **Step 2 — `index_rate`**：无有效 `.index` 时直接置 `index_rate = 0.0` 并跳过检索搜索。存在 `.index` 时，在候选网格 `{0.0, 0.25, 0.50, 0.75, 1.0}` 基于已缓存的 $r = 1.0$ 检索结果计算有声 `50 Hz` 帧内容余弦相似度 $C(r)$、质心距离下降比 $G_{\text{timbre}}(r) = (\bar{d}(0) - \bar{d}(r)) / (\bar{d}(0) + \epsilon)$ 与归一化音色收益 $\hat{G}(r)$，最大化膝点目标：
   $$J_{\text{index}}(r) = \hat{G}(r) - 2.5\,(1 - C(r)) - 0.20\,r^2$$
   安全门：若 $\max G_{\text{timbre}}(r) < 0.05$ 直接置 `0.0`；若最优档位 $C(r^*) < 0.70$，沿网格向低档回退至首个满足 $C(r) \ge 0.70$ 的档位或 `0.0`。
3. **Step 3 — `protect`**：提取无声清辅音帧集合 $U_{\text{cons}} = \{t : f_0[t] = 0 \text{ 且 } E_t > \max(-50.0, \text{noise\_floor\_dbfs} + 6.0)\}$。若无 `.index`、`index_rate == 0.0` 或 $|U_{\text{cons}}| < 5$，直接置 `protect = 0.33` 并跳过搜索。否则在 `{0.0, 0.15, 0.33, 0.50}` 网格合成波形并最小化：
   $$J_{\text{protect}}(p) = 0.50\,\hat{L}_{\text{harm}}(p) + 0.35\,\hat{E}_{\text{HF}}(p) + 0.15\,\hat{\Delta}_{\text{seam}}(p)$$
   其中三项分别度量无声辅音低频（80–1000 Hz）谐波与自相关残留、4–8 kHz 高频清晰度对数误差、清浊接缝 L2 特征连续性（采用绝对参考地板归一化以防微小波动被放大）。**极性硬约束**：本步骤与推荐值输出严格遵循实时路径 `apply_realtime_protect` 极性（`0.0` = 100% 保护未检索原始特征、`0.5` = 0% 保护；**严禁继承离线 `infer_window` 中 `protect == 0.0f` 跳过保护的相反分支**）。
4. **Step 4 — `rms_mix_rate`**：复用 Step 3 最优合成波形 $y_{\text{raw}}$（零额外 GPU 合成），在 `{0.0, 0.25, 0.50, 0.75, 1.0}` 网格执行实时 `apply_realtime_rms_mix_and_limit` 极性（`0.0` = 100% 跟随输入 RMS、`1.0` = 0% 跟随）：
   - 在调用 **`limit_peak(0.99)` 之前**统计削波比例 $P_{\text{clip}}(m) = \text{mean}(|y_{\text{pre}}| \ge 0.989)$，避免 `limit_peak` 全局等比缩放掩盖过载。
   - 按 `30 ms` 网格划分有声区 $G_{\text{voiced}}$（`in_rms >= 0.02` 且重叠有声帧）与自适应静音区 $G_{\text{quiet}}$（`in_rms < 0.015` 或非有声帧满足 `in_rms_db <= max(-36.5, noise_floor_dbfs + 6.0)`；**不设 `< 0.05`（`-26.02 dBFS`）硬上限**，确保 `>= -26 dBFS` 的较高稳态噪底仍能进入 `G_quiet` 惩罚底噪抬升）。
   - 当 `noise_floor_dbfs > -42.0 dBFS` 时取 $w_{\text{noise}} = 1.2$，否则取 `0.8`，最小化：
     $$J_{\text{rms}}(m) = 1.0\,E_{\text{env}}(m) + w_{\text{noise}}\,B_{\text{noise}}(m) + 100.0\,P_{\text{clip}}(m)$$

### E. 控制体契约、错误码、Jetson 算力预算与验收标准

成功响应（`status: "ok"`, `code: "Ok"`, `reason: ""`）`data` JSON 示例（与 `SPEC-04`、`SPEC-06` 1:1 对齐）：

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

| 字段 | 类型 | 约束与语义 |
| --- | --- | --- |
| `pitch_shift` | `int32` | `-12..=12` 半音整数（夹紧） |
| `index_rate` | `float64` | `{0.0, 0.25, 0.50, 0.75, 1.0}` 之一（无 `.index` 时为 `0.0`） |
| `protect` | `float64` | `{0.0, 0.15, 0.33, 0.50}` 之一；实时极性（`0.0` = 100% 保护，`0.5` = 0%；无 `.index` / `index_rate == 0.0` / `< 5` 辅音帧时为 `0.33`） |
| `rms_mix_rate` | `float64` | `{0.0, 0.25, 0.50, 0.75, 1.0}` 之一；实时极性（`0.0` = 100% 原声跟随，`1.0` = 0% 跟随） |
| `diagnostics.user_median_f0_hz` | `float64` | 有效有声帧中位 F0（Hz，`> 0.0`） |
| `diagnostics.target_f0_hz` | `float64` | 来自 `sculptor.json` 的目标 F0（Hz，`> 0.0`） |
| `diagnostics.voiced_frames` | `uint32` | 满足 `f0 > 0` 且 `E_t > -55.0 dBFS` 的 10 ms 帧数（`>= 50`） |
| `diagnostics.voiced_duration_s` | `float64` | `0.01 * voiced_frames`（`>= 0.50 s`） |
| `diagnostics.input_peak_dbfs` | `float64` | 原始输入峰值电平（dBFS） |
| `diagnostics.noise_floor_dbfs` | `float64` | 活跃帧底噪估计（dBFS） |
| `diagnostics.snr_db` | `float64` | `speech_dbfs - noise_floor_dbfs`（dB） |
| `diagnostics.has_index` | `bool` | 当前模型是否具备有效匹配 `.index` |

失败响应（`status: "error"`）须填写具体 `code`、含数值指标的非空 `reason`，且 **`data` 恒为 `null`**：

| 失败条件 | 返回 `code` | `reason` 约定 |
| --- | --- | --- |
| 请求体非 `{}` 或含未知键；采样非有限值 / 长度非 320 倍数 / 时长越界；削波；静音；`< 50` 有声帧；低 SNR（含高噪压垮 F0 优先） | `InvalidArgument` | 含具体数值（如帧数、时长、SNR、底噪 dBFS） |
| 未加载模型（`model_id` 为空） | `NotLoaded` | `"no model loaded"` |
| `sculptor.json` 缺失或不可读 / 含布尔或越界畸形；模型缺少合成引擎；`6,000 ms` 内 `rvc-in.sock` 不足 250 帧 | `NotReady` | `"sculptor.json missing"` / `"sculptor.json malformed: ..."` / 引擎或采帧不足说明 |
| `worker_ != nullptr`（实时流或文件任务运行中） | `Busy` | `"realtime or file worker is active"` |
| RMVPE / HuBERT / Generator 推理异常或未知内部错误 | `InferenceFailed` / `Internal` | 引擎或异常详情 |

**Jetson 算力与超时预算**：依据 `reports/sculptor-golden-parity-20261128/RESULTS.md` FP16 TensorRT 实测口径与 `reports/rvc-calibrate-20261204/RESULTS.md`（仿真工具 `tools/simulate_rvc_calibrate.py`），5.0 s 干声单次特征 + 索引提取加 `8–9` 次局部合成在 Jetson Orin Nano Super 8 GB FP16 TRT 下约 **`0.95–1.10 s`**（动态 ONNX 回退约 **`2.5–3.2 s`**），加上 5.0 s 采音总耗时仍远低于 `daemon` `15,000 ms` 内部调用超时预算。

- [x] `RVC_CALIBRATE`（`0x030A`）主机验收：C++ 单测与控制桩覆盖 `sculptor.json` 缺失/含布尔值畸形返回 `NotReady`（不回退 `228.0f`）、无 `.index` 回退 `0.0 / 0.33`、`protect = 0.0` 保持实时 `apply_realtime_protect` 极性、`rvc-in.sock` 250 帧超时返回 `NotReady`、320 对齐 / 静音 / 削波 / 不足 `0.50 s` / 低 SNR（含数字静音缺口陡降保护、自适应 `G_quiet` 无 `< 0.05` 截断、连续清唱边界与 `limit_peak` 前 `P_clip`）按契约拒绝 `InvalidArgument`（见 `tests/test_rvc_calibrate.cpp`、`tests/test_rvc_control.cpp`）。
- [ ] `RVC_CALIBRATE`（`0x030A`）板端在线闭环验收：Jetson 板端离线 C++ 单测 `rvc_calibrate` 已随 [pipeline-optimization-20261206](../../reports/pipeline-optimization-20261206/RESULTS.md) 通过，但在线 `Broadcast` 模式经 `DAEMON_RVC_CALIBRATE` 的 5.0 s 实机连采音与推理耗时 `< 3.5 s` 尚未完成闭环测时（预算上限 `15 s`）。阻塞原因：缺少板端在线真人干声闭环实测记录；解除条件：切入 `Broadcast` 后实测 `POST /api/v1/rvc/calibrate` 并记录分段耗时。

## 改进点

- [x] 闭环一键试音校准（`RVC_CALIBRATE`，`0x030A`）：完整契约、干声直采、门控阈值与四步闭环评分细则见「闭环一键试音校准（RVC_CALIBRATE）」；离线 21 场景仿真与真实资产量化验证见 `tools/simulate_rvc_calibrate.py` 与 `reports/rvc-calibrate-20261204/RESULTS.md`。

- [x] 校验融合导出后原子发布；约束续窗感受野；实时意图每帧只推进一次；拒绝异常短输出并补边界回归。用例见 `tools/model/test_export_sculptor_onnx.py`、`tests/test_rvc_sculptor.cpp`。

- [x] 文件变声复用定长 L2 塑形器，保持因果网格与实时状态隔离。实时与文件共用备用手动调参开关。本机用例见 `tests/test_rvc_sculptor.cpp` 与 `tests/test_rvc_control.cpp`。

- [x] 数据面 socket 初始化任何失败均释放已取得的描述符；连接失败不留下新输入绑定。 见[本机回归](../../reports/postprocessing-stability-20261124/RESULTS.md)。
- [x] 正常块、跳静音和失败补零均在发布临界区核对代次。重置后的首个推理窗会清掉旧淡化尾和缓存；回归覆盖成功、短输出、异常和并发跳静音。
- [x] 文件结果末帧携带有效样本数；daemon 校验回帧的序号、采样率和有效长度，再发布准确采样长度的 WAV。本机协议桩覆盖有信号的非整帧尾样本。

- [ ] 模型主导参数动态化（多模型适配，总方向）：凡由模型决定的参数（采样率、帧率、hop、特征维度、上采样比、合成帧数 T、音高量化）从模型动态读取，据此推导分窗几何、推理模式（整段/动态/分窗）与重采样，不写死常量。实时形状已改为按 JSON 几何常量加模型采样率与 emb 通道推导，门控不再写字面量（`rvc/src/rvc/pipeline.cpp:211-241@72f2655`）；`W`/`P` 仍是单 profile 自由参数，未由模型能力推导。前置的跨模型实测已覆盖 40k/48k 共 10 个模型（文件链路）。
- [ ] 文件分窗几何动态化：398 只作默认参考；窗长、hop、pad 和超 profile 分块由引擎 min/opt/max、T、采样率与输入时长推导；拟增 `[file].chunk_frames`。验收：10/30/120 s 的 F0、log-mel、内存和延迟，22 s 内整段结果不变。见 `rvc/src/rvc/inferencer.cpp` 的 `RVCInferencer::infer`。
- [ ] 文件链路优先大窗资产：编译时为文件链路提供覆盖目标时长的大窗或动态大 profile；加载器区分实时/文件资产，长文件不默认 T=200。验收：同输入的窗数、F0、log-mel、显存和延迟。
- [ ] 文件小窗质量方向：必须小窗时，先做互相关/SOLA 对齐，再用等功率淡化；评估真实前后文、跨窗 F0 平滑、窗级增益匹配和噪声/相位连续性。验收看 F0 P90、log-mel、边界阶跃、显存与延迟。
- [ ] 实时链路单独优化：实时模型可与文件不同，能力区分仅文件/仅实时/两者；按 240 ms 块、overlap 定值 60 ms、340 ms 启动单独调优；40 kHz 见上方实时原生多采样率条。几何与旋钮契约见实时几何与资产参数节。验收：48 kHz 无回归，具备实时资产的新模型起流、延迟 P95 与连续性。
- [ ] 淡化与 SOLA 真正可调（解耦分析窗与淡化量）：分析窗恒按引擎形状喂帧（16 kHz 侧 280 帧，与采样率无关，`margin_16k` 按最大 overlap 算），实际 `crossfade_ms`/`sola_search_ms` 只用于 overlap-add 与 SOLA 搜索，不再决定分析窗长度（耦合点 `rvc/src/rvc/streaming_pipeline.cpp:40-43@72f2655`）。解耦后入口才放开两键范围；现状锁为定值 60 ms，原因见实时几何与资产参数节。现在不做：引擎形状按最大 overlap 固定，解耦要同时改取窗与拼接两处，且淡化量变化的音质与接缝收益须板端声学对拍才有意义，单独开一轮。解除条件：完成解耦，并通过板端 32k/40k/48k 声学对拍与接缝听感验证（按 [RVC-FILE-BENCHMARK](../RVC-FILE-BENCHMARK.md) 四层适配实时），再放开范围校验、恢复 overlap 的 10 ms 整除校验（锁定期间作为不可达守卫已移除），并扫淡化/SOLA 定值。
- [ ] 板端剩余未验证：延迟 P95/连续性/长跑稳定性、`model use` 与 `SetParams` 在线调参（变调/调检索比/切换 `skip_silence`）期间的接缝声学听感与音质主观评价。阻塞原因：现有套件仅对 Loopback 静音流置 `skip_silence=false` 驱动推理并断言日志计数、块递增、帧守恒与 `last_error=None`，不测延迟 P95 也不做带人声输出的听感评价。解除条件：在 Jetson 上向 Loopback 播放测试人声同时执行在线调参与 `model use`，录制输出音频并按 `reports/` 测量流程做声学波形与主观听感验收。32 kHz 实时冒烟已通过；主观听感仍需同样的人声回录。
- [ ] front/decoder 的 ONNX 实时回退耗时：日常板端使用 TensorRT，没有同设备的 ONNX 测量。解除条件：用同一模型和音频在目标板端对比两个后端的块耗时。
- 板端已实测（2026-11-18，接入 `SetParams` 后）：`tools/jetson-e2e.sh --unit --smoke --preset --realtime-mm --file` 全部通过（设备端 `cargo test` 30 套 647 项、`ctest` 10/10 全部通过；三进程冒烟与 `--file` 通过；`--preset` 8 场景含实时 `preset use` 通过；`--realtime-mm` 10 场景全过，含新增 `SetParams 在线调参不断流` 场景：6 次调参均落入 `rvc.log`、`StartStream` 计数未增、`frames_in` 与 `blocks` 单调递增、`帧守恒=94`、`last_error=None`）。
- 本机已实测（2026-11-18，接入 `SetParams` 后）：`tools/ci-local.sh all` 通过（repo、lint、native、rust 等全部本地检查；含 C++ `RVCInferencer`/`RealRVCPipeline`/`StreamSession` 与 Rust `rvc_params`/`preset` 在线调参用例）。
- [x] Python 镜像单测接入检查入口：`tools/model/test_realtime_chain_params.py` 已接入 `tools/ci-local.sh` 的 `native` 阶段，覆盖 32k/40k 几何与旋钮边界。
- [ ] 长文件改分块，限制内存。（FUTURE）正文已定推迟（分块流式见 FUTURE），本条同步标推迟。
- [x] 离线推理三条路径共用输出增益、重采样和峰值限幅。
- [ ] 多说话人模型缺 per-job 选说话人：`spk_id` 只从 config 读，202 个说话人只用到 0。需每任务参数（与 SetParams 协同）。（`rvc/src/rvc/inferencer.cpp`）
- [ ] 离线文件 `apply_rms_mix` 仍逐样本计算 `std::pow`，可在 RMS 网格计算后插值（实时侧 `apply_realtime_rms_mix_pre_limit` 已改为网格计算后插值）。

## 实时变声衔接自然度与延迟分步优化

本节用直白背景说明实时变声的流水线机制、当前听感瑕疵（咔嗒声、轻微颤动、字头怪音）的根因，以及按步实现、按步验收的待办清单。

### 背景：实时变声流水线是怎么工作的

1. **20 ms 小包收音**：`pre` 每 20 ms（0.02 s）从麦克风采一小包音频（16 kHz 下 320 个采样点）发给 `rvc`，并按 1:1 节拍从 `rvc` 取回一包变声结果播放。
2. **240 ms（约一个字）攒块推理**：模型只看 20 ms 无法识别字音和音调。`rvc` 每攒够 **240 ms（12 包，约一个字的长度）** 触发一次 GPU 推理；每次推理把 **过去 2.5 s 历史声音 + 刚收到的 240 ms 新声音 + 60 ms 重叠余量**（合计 2.8 s = 280 帧）一起喂给模型，最后只取出 **最新 300 ms（240 ms 正文 + 60 ms 重叠区）** 的合成波形。
3. **60 ms 块间重叠拼接（SOLA + 交叉淡化）**：每一块算出 300 ms 后，先播出前 240 ms，把末尾 **50 ms 留作「尾巴」（`tail_`）**。下一块算出来后，先在开头 **10 ms 搜索窗（SOLA）** 内左右微调找到与上一段「尾巴」波形波峰最对齐的位置，再用 **50 ms 交叉淡化**（上一段尾巴渐弱、下一段开头渐强）混合拼成连续声音。

### 衔接自然度四步待办（按步推进、每步独立验收）

- [x] **步骤 1：修复静音跳过（`skip_silence`）硬切尾巴与历史音调记忆错位（解决停顿处咔嗒声与再开口怪音）**
  - **问题根因**：
    1. **停顿硬砍尾巴**：当 240 ms 块内无语音活动（VAD=0，如换气或字间停顿）触发 `skip_silence` 时，代码直接把上一个字留下的 50 ms `tail_` 清零丢弃并输出纯 0（`rvc/src/rvc/streaming_pipeline.cpp:258-268@2ac8de0`），波形从有幅值突然阶跃到 0，产生咔嗒声；停顿结束再开口的首块也直接硬起无淡入。
    2. **历史音调记忆未随静音推进**：模型内部用 `realtime_pitch_cache_`保留过去 2.5 s 的音高曲线。修复前，跳过静音块时未向缓存推进这 240 ms（24 帧）的零音高，导致停顿后再开口时，过去 2.5 s 历史音频已滑过静音区，但配对的历史音高还停留在停顿前的旧字上，音画错位引发字头跑调或突发爆音（实测 `gkw30` 在 `21.46 s` 静音过渡处出现 19 倍跳变峰值）。
  - **改动方案**：
    1. 有声→静音跳过时，若 `tail_valid_` 为真，将残留 50 ms `tail_` 按余弦/线性淡出写入本块输出开头，再补零并置 `tail_valid_ = false`；静音→有声恢复的首块（`!tail_valid_`）对开头做短淡入。
    2. 静音跳过块同步通知 `pipeline` 向 `realtime_pitch_cache_` 推进 `hop`（24 帧）无声帧，保持历史音高缓存与输入音频环的时间轴严格对齐。
  - **独立验收**：C++ 单测验证静音跳过前后 `realtime_pitch_cache_` 帧偏移守恒、有声↔静音边界无单样本阶跃；板端复跑 `gkw30` 并人工试听停顿/起音，确认消除停顿咔嗒声与 `21.46 s` 类过渡爆音。

- [x] **步骤 2：放宽时间戳抖动误重置与加固播放缓冲（解决偶发断音咔嗒声与吞字，跨 SPEC-02）**
  - **问题根因**：
    1. **网络/调度抖动误触发全量清空**：`StreamingRvc::push` 检查相邻两包采集时间戳 `pts_ns` 差值 > 200 ms 即判定断流（`rvc/src/rvc/streaming_pipeline.cpp:124-133@32a0955`）。在 `jetson-audio.py` SSH 桥接或系统调度偶发抖动时，哪怕包序号 `frame_idx` 完全连续、一包没丢，只要单次送达间隔超 200 ms 就会触发 `handle_discontinuity()` 清空 2.5 s 历史、清空输出环并重新沉默等待 **400 ms 启动缓冲 + 240 ms 攒块**，说话中途被硬生生吞掉 0.64 s。
    2. **声卡播放缓冲仅留 1.33 ms 余量**：`pre` 播放侧详见 [SPEC-02 实时播放缓冲余量与欠载平滑](SPEC-02-pre.md#改进点)。
  - **改动方案**：
    1. `StreamingRvc::push` 仅在 `frame_idx` 出现真实缺口/回退（`idx_gap == 0 || idx_gap > kFrameIdxResetGap`）或 `pts_ns` 单调回退时才触发全量重置；`frame_idx` 连续时的单纯送达延迟抖动不重置流状态。
    2. 配合 SPEC-02 加大播放 ALSA 缓冲余量并平滑接收环短时欠载。
  - **独立验收**：C++ 单测验证 `frame_idx` 连续但 `pts_ns` 间隔 > 200 ms 时 `resets` 计数保持 0、输出连续；板端运行 30 s 实时流与 `jetson-audio.py` 对讲，`resets == 0`、`pre.log` 播放 underrun 为 0。

- [ ] **步骤 3：跨块声带初相/气流噪声连续化与 SOLA 弱音防抖（实验后已回滚）**
  - **回滚实测依据（2026-11-25 四相位锁死直驱消融）**：在固定块网格相位（`0/60/120/180 ms` 均值）下，原实时绝对网格初相/噪声与 `3e-3` SOLA 门限均造成真实退化：
    1. 强行向 RVC v2 实时解码器传入非零累计 `source_phase[0]`（训练期基波初相恒 0，且累计周期未耦合 SOLA 偏移）反而破坏 SOLA 对齐（`sola_span 10.94 → 13.61 ms`、`seam_wav 0.7147 → 0.7226`）；
    2. 逐块计算 2.4 万次 `splitmix64 + Box-Muller` 噪声额外增加约 `+4.9 ms` CPU 耗时且 `logmel_l1` 略退 `0.07 dB`；
    3. `3e-3`（-50 dBFS）SOLA 门限误拦可听轻辅音/字尾对齐（`logmel_l1 +0.08 dB`），降至 `1e-3` 亦无净收益。
  - **当前策略**：实时路径保持轻量 `realtime_random_`（基波初相 0）与原 SOLA 归一化相关；后续仅在引入带 SOLA 偏移反馈或独立听感验证的新方案后再重启。

- [x] **步骤 4：实时链路补齐清辅音保护（`protect`）、音量跟随（`rms_mix_rate`）与峰值限幅（解决字头吐字发虚与音量跳变）**
  - **问题根因**：文件链路在特征检索后按 `pitchf` 对清辅音（s / sh / t / k 等无基频帧）保留 `protect` 比例的原始未检索特征，并在输出后按原声 RMS 包络做 `rms_mix_rate` 音量对齐和 `0.99` 限幅；实时链路 `infer_realtime` 目前完全未执行这两步，导致开启 `index_rate` 时字头清辅音被训练集特征覆盖发粘，且字尾呼吸声容易被模型放大。
  - **改动方案**：在 `infer_realtime` 中保存尾部检索前特征副本，对 `return_frames`（或送入 `front` 的新块区间）内 `pitchf <= 0` 的帧按 `protect` 混合原始特征；对 `decoder` 输出的 300 ms 音频与对应的 300 ms 输入音频做块级短窗 `rms_mix_rate` 包络对齐与 `0.99` 峰值限幅。
  - **独立验收**：C++ 单测验证实时模式下 `protect` 与 `rms_mix_rate` 改变输出且边界值（`protect=0.5`、`rms_mix_rate=1.0`）符合契约；板端实测单块推理耗时增量 < 2 ms，对比 `logmel_vs_file` / `rms_vs_file` 指标与字头吐字清晰度。

- [x] **步骤 5：实时音高关闭无声插值（恢复声码器清浊音开关与 `protect` 生效，减轻电音感）**
  - **问题根因**：`f0_to_pitch` 将 RMVPE 检出的无基频帧（`f0 <= 0`）全部线性插值覆盖并同时写入 `pitch` 与 `pitchf`，导致声码器 NSF 激励源在清辅音与停顿帧仍持续注入正弦谐波（产生电音），同时 `apply_realtime_protect` 因 `pitchf > 0` 几乎无法在清辅音触发。
  - **改动方案**：`RVCInferencer::f0_to_pitch` 增加 `interpolate_unvoiced` 开关；实时链路 `infer_realtime` 传入 `false`，保留无基频帧为 `pitch = 1` 且 `pitchf = 0.0f`；非 Sculptor 文件链保留离线对拍的无声插值口径。自动塑形均不插值。
  - **独立验收**：C++ 单测验证 `f0_to_pitch(..., false)` 在混合清浊音序列中保持无声帧 `pitch=1 / pitchf=0`、有声帧正常移调；板端四起点三档对照（`interp` / `pitchf0` / `native`）显示 `native` 静音底噪降 22.5%（`0.0071 → 0.0055`）、人声/背景信噪比升 `+0.95 dB`、停顿跳变降 21%、SOLA 标准差从 `3.62` 降至 `3.39 ms`，实听电音明显减轻。

- [x] **步骤 6：接入 L2 因果意图塑形器**。资产、模式与帧轴见「塑形与备用手动调参」。导出与对拍见 `tools/model/export_sculptor_onnx.py`。板端整体收口见步骤 O4。

---

### 实时延迟拆解与分阶段降延迟调查

板端物理回录实测当前实时变声稳态净延迟约 **500 ms**（`reports/realtime-pipeline-20261112/RESULTS.md`）。按数据流逐站拆解，这 500 ms 的真实去向如下：

| 延迟环节 | 当前耗时 | 为什么会产生这段延迟（大白话解释） | 能否压缩 |
| --- | --- | --- | --- |
| **1. 启动起播水位（`startup_delay_ms`）** | **340 ms**（默认值） | `StreamingRvc::pop_output` 在流启动后先吐 **340 ms（17 包）纯静音**，同时后台攒块推理，倒计时走完才开始从输出环吐真实变声（`rvc/src/rvc/streaming_pipeline.cpp:494-501@4daf2c3`）。因为后面 1 进 1 出，**开头多等的余量会永久变成后续每一句话的排队滞后**。第一块在第 240 ms 收齐、第 ~325 ms（240 + 81 ms 推理）算完入环，340 ms 比首块出炉只多等约 15 ms。 | **已压到默认值**：从 400 ms 降到 340 ms（步骤 A）。再压需重编引擎或改起播判据。 |
| **2. 单块攒音时长（`window_samples`）** | **240 ms** | 必须先收满 240 ms（12 包）新声音才能开始算这一块。这是流式分块的固有节拍下限。 | **需重导/重编引擎**：从 240 ms 缩到 160 ms（8 包）可再省 **80 ms**，前提是单块推理耗时 < 160 ms（当前 81 ms 已满足）。 |
| **3. GPU 单块推理耗时（`infer_ms`）** | **~81 ms**（p95 87 ms） | 攒满 240 ms 后，GPU 跑 HuBERT + RMVPE + front + decoder + SOLA 耗时约 81 ms。在「首块算完即播」机制下，**推理每快 10 ms，总延迟就少 10 ms**。目前 5 个实时引擎均为 **FP32** 编译（`realtime_chain_params.json` 中 `"fp16": false`），且携带跨设备 engine 警告；此外 HuBERT 每次重复重算全部 2.8 s（44800 样本）的卷积特征。 | **重编引擎可压**：板端同机开启 `--fp16` 重编 TensorRT 引擎，预计单块推理可从 ~81 ms 降到 **~45–55 ms**（省 **25~35 ms**）。 |
| **4. 音频进程（`pre`）采集 + DSP + 播放管道** | **~45 ms** | ALSA 采集攒 20 ms 帧 + WOLA 降噪 64 样本（1.33 ms）+ 跨进程 socket + 播放缓冲（约 20 ms）。若开启可选 `UL-UNAS` 神经网络增强，会额外增加 2 帧积攒（40 ms，实测 p50 45.9 ms）。 | 已接近 20 ms 帧契约物理下限，保持不动。 |

#### 降延迟三步待办（按成本从低到高推进）

- [x] **降延迟步骤 A（配置级 `startup_delay_ms` 扫描与下界验证）**：实测验证流式块化启动延迟硬下界满足 $D_{\min} = W + T_{\text{infer,max}}$。原始 FP32 引擎下（大索引 `bocchi-v2-48k` 单块 177 ms，含 88.6 ms 标量索引检索），下调 `startup_delay_ms` 至 `320/280/240/200 ms` 不会降低净延迟（维持 ~582 ms），反而导致 `pre_gap_frames` 线性增至 `6~10`；在完成 `IndexSearch` NEON 向量化 + 质心分块 + 多线程并行优化（单块 177 ms → 101 ms）后，既有 48k/40k FP32 资产在 `startup_delay_ms = 340 ms` 均达零缺帧（净延迟 ~479 ms，较基线降 ~103 ms），已将默认 `startup_delay_ms` 同步更新为 `340`。
- [x] **降延迟步骤 B（同机 `--fp16` 重编实时引擎与索引加速）**：在 Jetson 本机使用 `build_realtime_engines.py --fp16` 重建四引擎并消除跨设备 plan 警告；配合 `IndexSearch` 加速（88.6 ms → 6.0 ms），`bocchi-v2-48k`（`index_rate=0.8`，3561 质心 / 138915 向量）单块推理从 `176.7 ms` 降至 `58.6 ms`（P95 `63.8 ms`，3.0× 提速），声学近无损（vs 文件参考 Log-Mel L1 `4.864` vs FP32 `4.742 dB`，RMS L1 `2.691` vs `2.529 dB`）；`startup_delay_ms = 320 ms` 实测物理回录净延迟 `460.2 ms`（`-122.2 ms`），60 s 连续长跑 253 块零欠载、零缺帧、零重置。已将 `realtime_chain_params.json` 的 `compile.fp16` 默认设为 `true`。
- [x] **降延迟步骤 C（短块 profile 实验：240 ms → 160 ms）**：在隔离目录完成 `window_samples = 2560`（160 ms 块，`front=272`、`decoder=22`、`hubert=43520`、`rmvpe=32`）全套 FP16 资产导出与板端实测：单块推理 `51.3~52.4 ms`（P95 `56.9~62.7 ms`，GPU 占空比 32.8%），`startup_delay_ms = 240 / 220 ms` 均通过 60 s 长跑（378 块零欠载、零缺帧、零重置），物理回录净延迟压至 **`385.6 / 365.6 ms`**（相对 `direct` 纯 RVC 滞后 `292 / 266 ms`，较基线降 **`216.8 ms` / `-37.2%`**）。但 160 ms 块相对 240 ms 存在轻微声学代价（Log-Mel L1 `+0.11~0.23 dB`、RMS L1 `+0.21~0.35 dB`、接缝频率 6.25 vs 4.17 缝/s）且破坏既有 240 ms 资产形状兼容，故**暂不切换主干默认块长**，完整数据归档于 [realtime-quality-latency-20261125/RESULTS.md](../../reports/realtime-quality-latency-20261125/RESULTS.md)。
- [x] **降延迟步骤 D（板端定频 + `TrtEngine` CUDA 锁页缓冲并行）**：板端启用 `jetson_clocks` 锁定 CPU/GPU/EMC 最高频，消除 240 ms 块间隙空闲降频（`1020 → 306 MHz`），单块 FP16 推理从 `56.8 ms` 降至 `32.2 ms`（P95 `32.4 ms`）；随后在 `TrtEngine`（`rvc/include/rvc/trt_engine.hpp`、`rvc/src/rvc/trt_engine.cpp`）为每个张量引入复用 CUDA 锁页缓冲（`cudaMallocHost` / `cudaFreeHost`）消除非锁页 `cudaMemcpyAsync` 的隐式同步，单块推理进一步降至 **`29.89 ms`**（P95 `30.05 ms`，逐位误差 `0.0000000`），240 ms 切块在 `startup_delay_ms = 260 ms` 下零缺帧达成 **`398~405 ms`** 净延迟（较基线降 `~184 ms`）。后续补充锁页缓冲长跑与动态尺寸切换压测，并将开机定频与 `mozart` 启动纳入受控 `systemd` 单元及部署适配。

### L2 实时链路 golden 对齐与推理栈优化（O1–O4，按步推进）

背景：L2 意图塑形器（SPEC-03 步骤 6）已接入实时链并在板端隔离部署（`reports/sculptor-jetson-deploy-20261128`）。本机已产出 L2 离线链 golden：`prosody_sculptor_l2` 塑形 → `frieren-v2-40k` RVC（`eval_l2_en_frieren.wav` / `eval_l2_zh_frieren.wav`，含声学指标）。目标：板端实时输出对齐本机 golden（同精度），在预算内拉高精度或降低耗时（同精度下提速）。逐引擎预算：定频 + FP16 下单块 RVC 实测 `29.89 ms`，sculptr TRT `1.31 ms`（trtexec），块周期 `240 ms`。

- [x] **O1（验收锚点）：建立「板端实时 L2 链 ↔ 本机 golden」对拍口径**
  - 方法：板端 snd-aloop 回灌与本机 golden 同源的 `16 kHz` 输入（`eval_input_20s.wav` / `eval_input_zh_25s.wav` 经 `preprocess_16k`），隔离栈（frieren + sculptr）实时流，回录输出；与本机 golden 波形按相关对齐后用 `tools/model/compare_streaming_quality.py` 指标（Log-Mel L1 / RMS L1 / 接缝）对拍，并记录净延迟（脉冲串法）。
  - 验收：对拍指标阈值与净延迟基线入库 `reports/`，作为 O2/O3 每步的回归门。已完成，基线见 [sculptor-golden-parity-20261128](../../reports/sculptor-golden-parity-20261128/RESULTS.md)：EN/ZH `logmel_corr 0.915/0.913`、`logmel_mae 4.92/5.31 dB`、`voiced_iou 0.924/0.948`、`f0_median_cents +90/+80`；O2 优先归因 f0 偏移。
- [x] **O2（同速拉精度）：逐引擎精度盘点与预算内回退**
  - 盘点结果（`tools/model/gate_compare.py` 对拍门，EN golden）：sculptr ORT fp32 与 TRT fp16 指标逐项相同（cents \|abs\|中位均 90）；rmvpe fp32 引擎 `100`（反而略差）；hubert fp32 引擎 `90`（无变化）。**结论：精度瓶颈不在引擎 fp16，保留全部 fp16 引擎**（同速下无精度可拉）。
  - 逐秒分布：偏差集中在启动段（t=0–2 s，-100~200 cents）与少数重读段（+145~160），多数段 30–100 cents，无八度跳变；对拍指标地板（自对齐 +10 ms 错位）为 10 cents。
  - 遗留归因（结构性，非精度）：a) 实时 RMVPE 逐块 mel 补零口径 vs golden 整段 RMVPE 的帧级差；b) 启动态（意图 EMA 冷启动与历史窗零填充差异）；c) ContentVec 实时导出与 Applio 整段前端的帧对齐差异。列为 O3 前置观察，不影响 O3 提速项的等价性验证方法。
- [x] **O3-a0（同精度提速）：共享前端与 frieren front/decoder 的 FP16 补齐**
  - 11-25 重编只覆盖 bocchi 四引擎，qiqi 共享 hubert/rmvpe 与 frieren front/decoder 仍为 FP32。用 `build_realtime_engines.py --fp16` 重编并换装后，板端单块（frieren + sculptr，定频、canonical 停机）从 `70 ms` 降至 **`26.7 ms`**（f0+hubert 并行窗 `13.5`，sculptr+装配 `2.5`，front+decoder `10.6`），GPU 占空比 `11%`；golden 门 `logmel_mae EN 4.98（+0.2）/ ZH 5.09（-0.2）`，其余指标不变，通过。旧 FP32 引擎备份于设备 `/tmp/engine-backup-fp32/`。
- [x] **O3-a（同精度提速）：sculptr 融合适配特征 + `startup_delay` 回调红利**
  - 导出工具新增 `--fused`：通道 3.. 直接输出适配后特征（hubert+delta 引擎内相加），ORT 对拍 `3.34e-06`；C++ 契约同步更新（`tools/model/export_sculptor_onnx.py`、`rvc/src/rvc/inferencer.cpp`）。融合引擎 TRT 实测 `1.35 ms`，单块总耗时保持 `26.7 ms`（加法本就亚毫秒，收益在契约简化与后续直连可能）。
  - golden 门：EN `logmel_mae 4.81`（优于非融合）、ZH `5.13`，其余指标不变，通过。
  - `startup_delay_ms` 扫描（静音流零缺帧）：300/280/260 均通过；脉冲回录实测净滞后 **`280 → 350 ms`**（对照 320 → `400 ms`），较旧口径净减约 `50 ms`。
- [x] **O3-b：HuBERT 增量缓存——判定不可行，移入 FUTURE**
  - 导出图盘点：hubert-realtime 含全序列位置卷积（k=128 s=1 group=16）与全局注意力（MatMul/Softmax），感受野 `41039/44800` 样本盖满整窗，每帧输出依赖全部输入；逐块增量缓存不可行。流式注意力变体（分块 KV 或限看历史）需重导出并重过 golden 门，移入 [FUTURE](../FUTURE.md)。f0 窗内 HuBERT 的并行墙钟收益维持现状（并行窗 `13.5 ms`，GPU 占空比 `11%`）。
- [x] **O3-c：意图缓存与中间缓冲复用等微优化**
  - 已随 O3-a 契约简化落地（适配后特征直接拷贝替代逐帧加法）；意图信号计算与缓存推进经黄金夹具与板端单测验证无新增开销项，其余候选微优化在 `26.7 ms` 占空比 `11%` 下无收益，不再单列。
- [ ] **O3-d（同精度降内存争抢）：特征与塑形链 GPU 驻留串联（纯 `cudaMemcpy2DAsync`，零 `nvcc`）**
  - 背景与目标：保持现有 ONNX / TensorRT 引擎资产与 CMake 链路不变（不引入 `nvcc`、不重导模型），在 `rvc/include/rvc/trt_engine.hpp`、`rvc/src/rvc/trt_engine.cpp`、`rvc/src/rvc/inferencer.cpp` 打通 `hubert → sculptor / front → decoder` 显存内直连，消除每块约 `840 KB` 内容特征的多次 CPU↔GPU 折返与 `SculptorWindow` 每块堆分配，降低 Jetson `8 GB` 统一内存总线竞争与 CPU L2 缓存冲刷。
  - 方案：1）`hubert` 显存输出 `[1, 139, 768]` 通过跨步 `cudaMemcpy2DAsync`（Device-to-Device）直接在显存内 2 倍上采样并补齐末帧为 `[1, 280, 768]`，不回拷 CPU；2）自动塑形路径中，`sculptor` 输出 `[1, 280, 771]` 经 `cudaMemcpy2DAsync` 仅回拷前 3 列元数据（`3.36 KB`）到锁页内存供 CPU 计算 `f0_to_pitch` 与增益平滑，后 768 列（`840 KB`）在显存内整理为连续 `[1, 280, 768]` 并直绑 `front` 输入；3）手动路径中，`index_rate == 0` 时特征全程驻留 GPU，`index_rate > 0` 时仅回拷新块尾部待检索帧（约 `14` 帧 / `43 KB`）在 CPU 执行 `IndexSearch` 与 `protect` 后写回显存尾部；非 TRT 回退路径沿用原 CPU 实现。
  - 验收：本机 `tools/ci-local.sh all` 通过（覆盖 mock / CPU 回退路径与边界回归）；板端用 `MOZART_RVC_PROFILE=1` 对比改前后单块各阶段耗时（均值 / P95）与并发抖动，并在固定起点直驱下核验与原实现数值等价且通过 golden 门。
- [ ] **O4（板端实测收口）**：本机回归以模拟引擎覆盖这轮改动，不能测真实 TensorRT 性能与听感。解除条件：在 Jetson 用正式资产做净延迟物理回录、60 s 零欠载零缺帧长跑与听感对照。达标后记录报告并向正式模型扩展 Sculptor 资产。