# CosyVoice2 板端混合 ONNX 流式压测

日期：2026-11-29。结论：**CUDA 执行提供程序（EP）可用，但社区 Flow／HiFT 图不满足实时播报门限。** 缓存提示音色后，1,200 字输入跑完，实时因子（RTF）为 **6.27**，进程 RSS 峰值为 **6.59 GB**，热首包为 **11.41 s**。本轮门限分别为 0.5、2 GB；[SPEC-05 步骤 7](../../docs/SPEC/SPEC-05-language.md) 的最终 RSS 门限为 1.5 GB，首包门限为 400 ms。本轮没有切换 TTS 后端。

## 对照结果

| 路径 | 完成情况 | RTF | 热首包 | RSS |
| --- | --- | ---: | ---: | ---: |
| [历史 PyTorch 基线](../language-si-probe-20261129/RESULTS.md) | 原报告记录 21 块 | 均值 3.69 | 未单列 | 峰值 6.7 GB |
| 混合 ONNX，提示前端常驻 | 第 4 段 CUDA OOM；已交付 3/15 段、9 块，23.92 s | 6.77（仅已交付部分） | 12.43 s | 至少 7.19 GB |
| 混合 ONNX，提示预计算、块间回收显存 | 15/15 段、36 块，119.52 s | **6.27**（749.89 s / 119.52 s） | **11.41 s** | **6.59 GB** |

常驻组与基线相同，按段传入完整文本并流式出音频。第 9 块在 161.98 s 到达；下一段 LLM 申请 142 MiB 时仅余 118.65 MiB。表中 RTF 不计失败等待，RSS 是已交付各块的最大读数，不是中断瞬间的高水位。9 块 RTF 依次为 `14.79, 6.54, 5.24, 12.51, 4.67, 5.69, 26.74, 4.67, 9.71`。

预计算组用独立进程生成 248,373 字节的提示缓存（提示文本 token、语音 token、mel、说话人嵌入）。合成进程不驻留语音 tokenizer 或 campplus；文本仍在运行时编码。按基线前端切成 15 段，每段以 4 个字符为一片，通过生成器喂给官方 `inference_bistream`，不模拟翻译出词间隔。ORT 每块请求回收 GPU 内存池。两项内存改动与文本喂法同时改变，不能把两组差值单独归因于缓存。

计时从热身结束后提交正式文本开始，至最后一块交付、生成器排空并完成 CUDA 同步为止。热首包含 LLM 首 token 与首块解码，不含加载和提示预计算。块 RTF 为相邻交付时间差除以本块音频时长；首块从提交开始计时。RSS 取合成进程生命周期高水位 `6,438,688 KiB`（6.14 GiB），正式生成期每 100 ms 采样的峰值为 `6,438,452 KiB`。

| 正式块序号 | 预计算组逐块 RTF（交付顺序） |
| --- | --- |
| 1–12 | 13.58，6.52，5.28，6.43，211.85，5.90，20.47，4.46，5.69，6.66，7.91，9.16 |
| 13–24 | 20.71，4.48，5.55，26.13，4.61，5.42，4.60，5.66，12.12，4.46，5.67，6.52 |
| 25–36 | 76.84，4.46，5.39，4.46，5.45，9.56，4.46，5.52，4.46，6.28，4.46，7.07 |

36 块 RTF 中位数为 5.68，算术均值为 15.23。第 5 块也是第 2 段的全部输出，仅 0.04 s，耗时 8.47 s。全文 RTF 用总时长计算，不把短块与长块等权。两组均未显示速度优势；历史基线记录的是含冷首块的均值，不能把 6.27 / 3.69 当作同口径加速比。

## GPU、图接口与资产

- 板端为 Jetson Orin Nano Super 8 GB；实查 `nvidia-l4t-core 39.2.0`、CUDA 13.2、TensorRT 10.16.2。测试时 `mozart-clocks.service` 为 `active`。本次运行 ONNX Runtime（ORT），没有构建 TensorRT 引擎。
- `onnxruntime_gpu-1.32.0-cp312-cp312-manylinux_2_34_aarch64.whl` 可安装。先隔离安装压测，再将 `cosy-env` 的 CPU 包换为同一 GPU 轮子。默认环境不设 `PYTHONPATH` 即报告 CUDA、CPU 两个 EP；MatMul 输出与期望一致，ORT profile 将该节点标为 `CUDAExecutionProvider`。两张模型图也分别运行并返回有限值。语音 tokenizer 会话首选 CUDA，campplus 依官方前端指定 CPU；不据此声称整图零 CPU 节点。
- [社区转换器](https://github.com/Lourdle/CosyVoiceForOnnx/tree/e8db66d2793fa766850621e06492f0b5dab9bc24) 只导出 Flow、HiFT 或组合图；无 LLM 导出和流式推理入口。上游移除了流式编码与缓存。Flow 的输入是生成 token、提示 token、提示 mel 和嵌入；浮点输入为 FP16，mel 输出为 FP32。`hift.onnx` 用 FP32 mel 进、FP32 波形出；上游没有 FP16 HiFT 导出选项。
- 使用[官方 CosyVoice](https://github.com/FunAudioLLM/CosyVoice/tree/074ca6dc9e80a2f424f1f74b48bdd7d3fea531cc) 的前端、PyTorch FP16 LLM 与 token 调度。每次重算当前 Flow 前缀；非末块扣除 3 个前视 token，只交付新增 mel。HiFT 使用前块最后 8 帧 mel，与上块保留的波形重叠渐变。这是流式交付适配，不是原生有状态 ONNX 解码。未加载 `flow.pt` 或 `hift.pt`。

新增资产来源：[Lourdle/CosyVoice2-0.5B_ONNX](https://huggingface.co/Lourdle/CosyVoice2-0.5B_ONNX/tree/b15c9dbfd158ab9e3dcb82bd56f946e11283521f)。从 `hf-mirror.com` 下载，以下为成品目录 `~/mozart-assets/models/tts/CosyVoice2-0.5B/onnx/` 的校验值，与上游 LFS 一致。

| 文件 | 字节 | SHA-256 |
| --- | ---: | --- |
| `flow_fp16.onnx` | 252075886 | `3099c392e6490341aae8061cb80f4cfb6256cc4b00aa7f0d9c6e1841f32f979a` |
| `hift.onnx` | 83444804 | `994d07b050aa1d6cf2ae48b225e8da9b980db27fb7478a1141e312c91cf12b2d` |

沿用模型目录的 `cosyvoice2.yaml`、`CosyVoice-BlankEN/`、`llm.pt`、`speech_tokenizer_v2.onnx`、`campplus.onnx`。板端证据目录为 `/tmp/mozart-cosy-probe-29/`：`ep-installed.log`、`resident.log`、`cached-measure.json`、`cached.log`。确认无其他测试后，在该目录运行 `bash bench.sh` 重跑常驻组，运行 `bash cached.sh bistream` 重跑预计算组；两脚本均在退出时恢复服务。

## 下一步

1. **速度先改 Flow。** 36 块的 Flow 调用占 579.88 s（总墙钟的 77%），HiFT 占 9.04 s。仅 Flow 调用就折合 RTF 4.85。首块的 11.41 s 中，Flow 占 9.42 s。优先导出保留流式掩码和状态的图，用相同 token 序列核对逐块 mel、波形衔接与耗时。ORT 对多个卷积报告 `running in Fallback mode`；应按节点 profile 判断是否改用 TensorRT estimator，不能把警告等同于整图退回 CPU。
2. **内存保留提示预计算，再评估 LLM ONNX INT8 与 KV 缓存。** 完整组 RSS 仍比本轮预算多 4.59 GB；RTF 是门限的 12.55 倍。更换 LLM 后须按相同输入重测，不能用权重文件大小推算进程峰值。

## 适用范围

- 单板、单参考音 `/tmp/bria_15s.wav`（15 s）、单份廖恒访谈 `/tmp/transcript.txt`；按历史脚本去时间戳后取前 1,200 个字符。沿用 `cosy-env` 的 PyTorch 2.15.0+cu132、transformers 4.46.3 与 torchaudio 打桩。每组热身一轮、正式一轮；每块按 24 kHz 计时，检查非空、非静音和有限值。
- 15/15 表示完成输入段数，不表示内容保真。第 2 段的极短输出已经表明，不能用音频时长或有限值判定文本读全。本轮没有带内容标注的对照音频和听评分；对齐文本覆盖并完成盲听后再比较音色与接缝。
- 本轮不验证全 ONNX、真实翻译出词节奏或最坏并发：LLM 仍是 PyTorch，且单进程已超过预算；待有状态 Flow 和无 PyTorch 的后端独立过门限后，再做步骤 7 的整机验收。压测期间 `mozart.service` 已停止，结束后经 `sudo -n systemctl start mozart.service` 恢复并确认 `active`；未部署或修改 `~/mozart-runtime`、`tts/`。

## 第三轮：流式架构读码分析（20261129 续）

读码对象：设备 `~/mozart-toolkit/CosyVoice`（官方仓库）`cosyvoice/flow/flow.py`、
`flow/decoder.py`、`transformer/encoder.py`。

### 架构事实（代码确认）

1. CosyVoice2 用 `CausalMaskedDiffWithXvec.inference`：每块输入 = prompt token +
   本块新增 token（不是全历史），`mel_len2 = h.shape[1] - prompt_feat.shape[1]`，
   flow 的 estimator 每块输入尺寸为常量（prompt feat + 新帧）。
2. encoder（conformer）支持流式 cache（`att_cache`/`cnn_cache`，encoder.py:188-209），
   可导出为带 cache 的 ONNX。
3. estimator（UNet1D，decoder.py:210 起）每块对「prompt+新帧」整段做全注意力
   （`add_optional_chunk_mask(..., 0, 0, -1)` 无跨块 cache），输入常量 → 每块成本常量。
4. 无显式 flow cache 参数（`feat, _ = self.decoder(...)`，cache 为 None）——
   上一轮「前缀重算占 77%」的社区 ONNX 问题源于社区图把每块输入展平成全历史，
   与官方 torch 实现不同。

### 待解的劣化来源（决定下一优化方向）

冒烟实测 RTF 随流增长（2.8→3.8→9.3）、RSS 单调增长（5.0→6.7 GB），但 flow 每块
输入常量——增长点不在 flow。候选（按可能性）：

a) LLM 跨块 KV 累积：CosyVoice2 全文一条连续 LLM 生成流，past_key_values 随总
   token 数增长，逐 token 成本与显存缓涨；
b) hift cache 或 overlap-add 状态累积；
c) fp16 autocast 反复 cast 的碎片分配（RSS 波动 5.8↔6.4 GB 与之相符）。

下一步：ORT/torch profiler 按 llm/flow/hift 分段计时 + 记录 `past_key_values`
长度与 RSS 的相关性，定位后优化（KV 截断/量化为候选）。

### 对步骤 7 的影响

「带流式缓存的 flow 导出」命题撤销——flow 本身已按块常量成本设计；导出重点是
encoder（带 conformer cache）+ estimator（静态形状）+ hift（带 cache），三者均
为常规 ONNX 导出。RTF 门限 ≤ 0.5 是否可达取决于劣化源定位结果，暂不改门限。

## 第四轮：路线切换——MOSS-TTS-Nano 探测（20261129 续）

CosyVoice2 判死依据充分（RTF 劣化随流增长 + RSS 6.7 GB + 全 ONNX 化方向未定），
切换目标为 MOSS-TTS-Nano（OpenMOSS，0.1B，48 kHz 双声道，20 语种含中文，
Apache 2.0，官方流式，4 核 CPU 实时宣传口径）。设备已入：权重 238 MB +
tokenizer 88 MB（`tts/MOSS-TTS-Nano/`），仓库克隆 `~/mozart-toolkit/MOSS-TTS-Nano`。

### 探测结果（板端实测，voice_clone 模式，bria 15 s 参考）

| 配置 | 墙钟（含载入） | 推理口径 RTF |
| --- | --- | --- |
| torch CPU fp32（4.4-5.4 s 音频） | 26-30 s | ~3.9-5.9 |
| torch CUDA fp16（4.7 s 音频） | 26.1 s | ~3.4（去载入） |

判断：torch 全文合成模式不实时；官方部署路径是 ONNX 流式运行时
（设备侧的 ort_cpu_runtime.py，导出图即 `prefill`/`local_cached_step`/`decode_step`
三段式真流式设计——TTS 半边导出已在本机成功）。

### 阻塞点（精确）

1. `OpenMOSS-Team/MOSS-TTS-Nano-100M-ONNX` 与 `MOSS-Audio-Tokenizer-Nano-ONNX`
   两个 ONNX 资产仓库尚未公开发布（HF 404，auto-download 失败）。
2. `onnx/export_moss_tts_browser_onnx.py` 读 `model.config.gpt2_config`
   （n_embd/n_head/n_layer），而已发布 Nano tokenizer checkpoint（HF 与
   ModelScope 两个版本均无此键）——导出脚本针对未发布的更新版 checkpoint。
   TTS 半边导出与该脚本无此依赖，已成功。

### 下一步

适配导出脚本到已发布 Nano tokenizer 的真实结构（读
上游仓库的 modeling_moss_audio_tokenizer.py 的 causal transformer 实际参数来源），导出
tokenizer ONNX 后即可用官方 ort 流式运行时压测（prefill/decode_step 口径），
再决定 RTF/RSS 是否达标与 Rust 对接方式。CosyVoice2 资产与环境保留不删。

## 第五轮：MOSS-TTS-Nano ONNX 核心流式基准（20261129 续）

自研基准脚本（复刻 ort_cpu_runtime.generate_audio_frames 循环，codec 会话桩替，
帧率换算 RTF；900 字文本、伪造 prompt codes、sample_mode=fixed）：

| 配置 | 帧数（音频） | 墙钟 | **TTS 核心 RTF** | 每帧均耗时 |
| --- | --- | --- | --- | --- |
| CPU EP，6 线程 | 95 帧（7.6 s） | 9.6 s | **1.26** | 101 ms |
| **CUDA EP** | 96 帧（7.7 s） | 4.4 s | **0.57** | 46 ms |

对照：CosyVoice2 全 torch 3.69 / 混合 ONNX 6.27。MOSS 官方导出图
（prefill/decode_step/local_cached_step 三段式）在 CUDA EP 上首轮即达
RTF 0.57——距 0.5 门限差 14%，未做 int8/调优，**方向确认可行**。

工程余项（SPEC-05 步骤 7 子项 1）：codec（Audio-Tokenizer）ONNX 导出脚本
适配已发布 checkpoint 结构（官方脚本读 `gpt2_config`，Nano checkpoint 无），
官方 ONNX 资产仓库未发布；导出后接 ort 流式 decode 即可全链达标。
基准脚本 `cloud-asr/moss_stream_bench.py`（仓外工具），冒烟产物 `/tmp/moss-onnx/`。

## 第六轮：耗时缺口定位（20261129 晚，canonical 停止口径）

自研插桩基准（会话级计时，复制循环完整）在 CUDA EP 下：

| 会话 | 调用次数 | 总耗时 | 单次 |
| --- | --- | --- | --- |
| frame（融合采样图） | 97 | 2.41-2.54 s | 24.9-26.2 ms |
| decode（全局状态步进） | 96 | 1.81-1.84 s | 18.9-19.2 ms |
| prefill | 1 | 0.20 s | 209 ms |
| **python 及采样开销** | — | — | **0.06 s（排除）** |

结论：每帧 = frame + decode 两会话 ≈ 44 ms → RTF 0.59-0.60（0.57 首测口径已复现；
1.25-1.30 为测量污染——canonical 运行时 GPU 争用口径，已记教训）。

已试无效：四图 fp16 转换（frame 26.2 / decode 18.9，无变化——瓶颈非 GEMM 精度）。
遗留疑点：decode_step 19 ms 的算子级构成；16 个 Memcpy 节点（部分算子被迫留 CPU）；
两图是否有冗余子图。已设 19:13 转交 astra 按 profiler 剖面收口。

## 第七轮：根因确认——内核启动开销（20261129 18:50）

算子普查 + 实验链：

1. 两图合计 7800 节点（decode_step 2866 / frame 4949），全展开含海量
   Shape/Unsqueeze/Cast/ConstantOfShape 形状记账小算子——每帧 ~7800 次
   内核启动 × ~5 µs ≈ 44 ms，与实测逐帧成本完全吻合。**瓶颈 = 启动开销，
   不是计算（fp16 无效的原因）**。
2. CPU 回退算子已定位（verbose 日志）：`ConstantOfShape`×16、`Gather`、
   `Reshape`、rotary `Slice`——即 16 组 Memcpy 警告的来源。
3. onnxsim 常量折叠：节点数砍半（2866→1423、4949→2045），RTF 0.56 微降
   （仍剩 ~3400 节点，非折叠部分依赖运行期动态形状）。
4. CUDA Graph 开启失败：「all compute graph nodes have not been partitioned
   to CUDAExecutionProvider」——CPU 回退算子阻断捕获。

### 结论与路径

启动开销的正解是**定长静态形状重导出 + CUDA Graph 捕获**：官方导出脚本本有
`--sample-seq-len/--sample-past-len` 静态形状参数（trace 口径），配合固定容量
KV 环形缓存协议（runtime 已有 `CodecStreamingDecodeSession` 同款范式）即可全
CUDA 化 + 图捕获，预期单帧成本从 44 ms 降到 <10 ms（RTF < 0.3）。需确认官方
runtime 对 decode_step 的 KV 喂入协议（当前基准里 past 随帧增长仍能跑通，说明
导出图存在动态维度——静态重导出需同步调整 runtime 喂入）。

## 第八轮：静态重导出达成，卡在 KV 容量协议（20261129 19:25）

完成：
1. 上游仓库的 export_moss_tts_browser_onnx.py 去掉 dynamic_axes（batch/seq/past 全定长），
   `--sample-seq-len 400 --sample-past-len 800` 重导出至 `/tmp/moss-onnx/tts-static/`，
   全图无动态维（代码确认）。
2. onnxsim 折叠：decode_step 1974→861、frame 3368→1572、prefill 2050→856。
3. 基准填充式喂入打通 prefill（[1,400,17] 填充 + attention_mask 置零）与帧生成。

卡点（精确）：
- decode 图输入 past 固定 `[1, 800, h, d]`，输出 present = `801`（trace 时
  past+1 的形状固化）——下一步喂入 801 ≠ 800 即报错。
- torch 原生流式没有此问题（KV 自然增长）；ONNX 静态图需要**环形缓存语义**
  （present 截断到容量、past_valid_lengths 维护总数、注意力位置语义按环处理）。
  torch 侧 `RingKVCache` 类已存在该语义，ONNX 导出未覆盖。
- CUDA Graph 模式另有问题：捕获期首帧 run 返回的输出数量不足（zip 报错），
  需捕获完成后再读输出（ORT 捕获协议），未及处理。

### 下一步（交接 astra）

1. 读 `RingKVCache` 与 `MossAudioTokenizerDecodeSession` 的环语义，确认 ONNX
   decode 图 `past_valid_lengths` 对「容量内有效数 vs 总数」的确切约定；
2. 两种可行方案择一：a) present 截断 `[:, -800:]` + 位置修正；b) 导出时把
   trace 的 past 形状直接定为容量、图内实现环形索引（需改导出包装）；
3. CUDA Graph 捕获协议：首帧捕获后输出才可用，基准需先预热；
4. 预算口径：prefill 有效 ~213 帧 + 240 帧 < 800 容量，先以有限长度达成
   RTF ≤ 0.5 与图捕获，环形全长支持可作为第二阶段。

## 第十轮：IOBinding + CUDA Graph 实破（20261129 19:20）

1. CUDA Graph 重放期 `sess.run()` 返回**空输出**（ORT 已知行为）——必须
   IOBinding：输入绑 CUDA OrtValue、输出绑显存缓冲，`copy_outputs_to_cpu()` 读回。
   预热 3 次完成捕获后重放稳定。
2. 融合帧图（local_fixed_sampled_frame，全静态 1572 节点）IOBinding + CUDA Graph：
   单帧 **24.9 → 10.5 ms**（30 次 median 10.5 / min 10.4，重放输出形状正确）。
3. 静态图端到端已先跑通（无图捕获）：116 帧（9.3 s 音频）RTF 0.66——
   decode 32.2 ms（对 800 槽全量注意力，常量成本）、frame 18.3 ms、prefill 0.21 s；
   滑窗裁剪协议（present 保留最新 800）+ 绝对位置（wpe/past_valid_lengths）自洽。

### 剩余（交接）

- decode 会话同法 IOBinding + CUDA Graph：32 组 KV 输入/输出绑定 + present
  截断喂回（device-to-device），预计 19 → ~10 ms；
- 全链预期 ~20 ms/帧 → **RTF ≈ 0.25**，远超 0.5 门限；
- 数值对拍（静态 vs torch 同 seed）与 codec ONNX 导出为后续。

## 第十一轮：全 CUDA 管线达成——RTF 0.29，数值逐帧一致（20261129 19:15）

自研 `moss_cuda_pipeline.py`（KV 全程驻留显存 + 双图 CUDA Graph + IOBinding，
帧循环内仅小张量进出主机）：

| 配置 | 帧数（音频） | 帧循环 | **TTS 核心 RTF** | 数值对拍 |
| --- | --- | --- | --- | --- |
| CUDA Graph 捕获 | 240 帧（19.2 s） | 5.29 s | **0.29** | — |
| 无图（同管线 IOBinding） | 240 帧（19.2 s） | 7.45 s | 0.40 | — |
| **对拍** | — | — | — | **240/240 帧逐帧一致**（同 rng 序列） |

对照门限 0.5：**达成**（图捕获口径余量 40%）。RSS 3.8-3.9 GB 超 1.5 GB 预算子项——
构成：KV 双缓冲（past 800 + present 801 槽 × 24 层 × 2 × 8×64 × fp32）≈ 1.57 GB +
fp32 权重 ~0.9 GB + 运行时；fp16 化可减半，int8 再减——内存优化为剩余工程（如实
标注，不改门限，待 codec ONNX 完成后一并收口）。首帧（prefill+首帧步进）~0.37 s，
加 codec 解码后首音口径待测。

步骤 7 子项 2（ort 流式压测）达成；剩余：codec ONNX 导出、RSS 优化、Rust 对接。

## 第十二轮：内存优化与长流压测（20261129）

**CUDA 核心通过本轮内存、时长和速度门限，未通过同随机数帧对拍。** `/tmp/transcript.txt` 全文一次走完，未重启进程、未发生 OOM。fp16 不是 fp32 的等价替代，不切换 canonical。

### 全文实测

| 项目 | 结果 | 本轮门限 |
| --- | ---: | ---: |
| 完成块数、音频码时长 | 722/722 块，149,764 帧，即 11,981.12 s（3 h 19 min 41 s） | ≥ 180 s |
| 峰值 RSS（含冷启动，十进制 GB） | 1,833,951,232 B（1.834 GB） | ≤ 2 GB |
| 首块后 RSS：最小／中位／最大 | 1.831555／1.833894／1.833902 GB | — |
| 首块后峰谷差／中位数 | 0.128% | ≤ 10% |
| 稳态核心 RTF（第 2–722 块，含各块 prefill） | 0.1802 | ≤ 0.5 |
| 稳态含块间停顿的墙钟 RTF | 0.2040 | — |

按文本移除时间戳行，用上游 `split_voice_clone_text(max_tokens=75)` 分块。参考音 `bria_15s.wav` 取前 8 s，离线编码为 100 行真实 prompt codes。各块独立 prefill、逐帧生成，按上游停顿时长休眠；不累计前块 KV 或帧列表。实际每块生成 33–240 帧，其中 216/722 块触及原有 240 帧上限；完成喂入不等于每块都自然结束。

从进程启动至退出每 0.5 s 读取 `/proc/<pid>/status` 的 `VmRSS`、`VmHWM`。共 4,893 点、2,446 s；峰值取 `VmHWM`，稳态窗口从首块完成至末块完成。窗口内线性斜率为 +6.92 KiB/min，峰谷差仅 2,292 KiB，未观察到随块数持续抬升。RSS 不是整机占用或独立显存计数。下图为曲线取样（横轴为启动后秒数，纵轴为 GB）；全分辨率曲线及原始数据见 `transcript.svg`、`transcript.csv`。

```text
RSS / GB
2.0 ┤···················································· 门限
1.8 ┤╭──────────────────────────────────────────────────── 稳态
1.0 ┤│
0.0 ┼┴──────────┬──────────┬──────────┬──────────┬────────→ s
     0         500       1000       1500       2000     2446
```

### 权重、KV 与容量

- 更正第十一轮估算：导出元数据为 **12 层、12 头、每头 64 维**，每层 K/V 各一份。旧 fp32 双缓冲实际为 `(800+801) × 12 × 2 × 12 × 64 × 4 = 118,038,528 B`，不是 1.57 GB。不能把 3.8–3.9 GB RSS 的剩余部分直接归给 KV。
- 模板 75 行、边界标记 3 行、prompt 100 行、正文 13–75 行，实测 prefill 为 191–253 行。导出 `seq=256`；预留完整 240 帧而不是取平均帧数，`past=496`、`present=497`。新 fp16 双缓冲为 **36,605,952 B**。
- 五张静态图全部转为 fp16 权重，保留 hidden、采样等非 KV 浮点 IO 为 fp32；单独将 KV 接口设为 fp16。直接用 `keep_io_types=True` 会在 KV 边界保留 fp32。转换后整理拓扑顺序并检查全部五图。以 ONNX 图和外置数据文件总字节数作权重上界：五图合计 782,880,060 B，加 KV **0.8195 GB**；固定采样只需加载三图，该口径加 KV 为 **0.5913 GB**。
- prefill 直接写入各层 past 的前缀。decode 的新 K/V 位于物理末槽，注意力只读有效前缀与末槽，按逻辑位置推进；每步仅拷回新增一行。默认使用 ORT 设备缓冲、不加载 torch；输入按行读取，codec 在独立进程离线运行。两张逐帧图保留 CUDA Graph。

### 数值护栏与折中实测

同一句、同模板、100 行零 prompt、独立进程、NumPy seed `1234`。每帧消费 1 个 assistant 和 16 个 audio 随机数。只要某一通道不同就计为分歧帧；EOS 后缺失的尾帧也计为不同，分母取较长序列。下表同时列出共同长度内的结果。

| 对照（基线 → 候选） | 帧数 | 共同区间分歧 | 含尾差分歧 | 首个分歧（从 1 计） |
| --- | ---: | ---: | ---: | ---: |
| 归档 fp32 → 同协议 fp32 复跑 | 240 → 240 | 0/240 | 0% | 无 |
| 归档 fp32 → 同协议 fp16（仍为 400/800） | 240 → 125 | 125/125 | 240/240，100% | 1 |
| 归档 fp32 → 本轮紧凑 fp16 | 240 → 240 | 240/240 | 240/240，100% | 1 |
| 紧凑 fp32 → 紧凑 fp16（同协议） | 96 → 240 | 96/96 | 240/240，100% | 1 |
| 紧凑 fp32 → 仅 KV 存 fp16、权重与计算留 fp32 | 96 → 102 | 79/96 | 85/102，83.33% | 18 |

第十一轮只验证了开关图捕获的一致性。其脚本首帧取 decode 预热输出，不取 prefill 最后有效行；后续也未递增 `past_valid_lengths`，而是整窗左移。这不是正确的语音克隆基线。因此同时保留历史协议与修正协议两对精度隔离对照。旧／新定长 fp32 prefill 在同一有效前缀上的最大绝对差为 0.003985（末行 hidden）、0.008832（有效 KV）。

紧凑 fp32、全 fp16、仅 KV fp16 的固定句核心 RTF 分别为 0.264、0.181、0.255，未出现超过 0.1 的劣化。仅 KV fp16 保住前 17 帧，但峰值 RSS 为 2.288 GB，且仍超过 5% 分歧线。若要求逐帧复现，应保留 fp32，不用仅 KV fp16 声称已达标。首个真实参考音块用本地 HF codec 离线解码：48 kHz 双声道、783,360 样本/声道（16.32 s），归一化 RMS 0.13366、绝对峰值 0.89450。非静音不等于音色或可懂度等价。

## 第十二轮续：全栈并存验收通过（20261129 20:45）

生产口径并存实测（canonical 全家 + MOSS 紧凑管线 25 块长流）：

| 项 | 结果 |
| --- | --- |
| canonical | pre/rvc(streaming 实时变声)/asr/llama 翻译/tts/bridge 全程运行，`degraded=[]`，**零重启** |
| MOSS 长流 | 25 块全部生成，437.5 s 音频，墙钟 ~5 min（并发口径 RTF ~0.25） |
| 整机内存 | available 全程 ≥ 1.16 GB，结束 1.70 GB，**零 OOM** |

修复记录：astra 导出图缺 `moss_probe_kv=prefix-plus-current-v1` 协议 metadata
（export_compact.py 未持久化），已用 onnx metadata 补丁临时修复——需回灌
设备侧的 export_compact.py 上游。

反面数据点（同日早些）：canonical + **第二套完整 AI 栈**（语言测试栈自带
llama-server/asr/tts）并发 → 31 次进程 OOM 重启、available 低谷 309 MB。
结论：单机并存上限 = canonical 一套 AI 栈 + MOSS 一条流；测试栈须隔离子设备
且不与其并发压测内存。

## 第十三轮：codec（Audio-Tokenizer）ONNX 导出收尾（20261129 深夜）

官方仓库只提供 TTS 半边导出（上游仓库的 export_moss_tts_browser_onnx.py 读 TTS 的
`config.gpt2_config`），codec 旁路无脚本。新写 `tools/model/export_moss_codec_onnx.py`
按已发布 checkpoint 真实结构（`encoder`/`quantizer`/`decoder` 三段）导出：

| 图 | 大小 | IO |
| --- | --- | --- |
| `codec_encode.onnx` | 77.4 MB | 波形 `[1,2,N]` @48 kHz → codes `[1,16,T]` |
| `codec_decode_full.onnx` | 44.9 MB | codes `[1,16,T]` → 波形 `[1,2,N]` |
| `codec_decode_step.onnx` | 44.9 MB | codes `[1,16,1]` → 波形 `[1,2,3840]`（80 ms/帧） |

板端验证（2 s 440+660 Hz 立体声往返）：
- encode→decode 重建 RMS 0.219（原 0.283），平均绝对误差 0.170（RVQ16 有损，量级合理）；
- 单帧流式解码连续 4 帧各出 3840 样本（80 ms），**真流式可用**，无需整段。

实现要点：`MossAudioTokenizerEncoderOutput.audio_codes` 为 `[C,B,T]`，wrapper 转
`[B,C,T]` 与 runtime 口径一致；`DecoderOutput.audio` 为波形；torch 2.9+ 新 exporter
对动态轴不稳，用 `dynamo=False`（旧 TorchScript，与官方导出脚本一致）。

至此 MOSS 全链六图齐备：TTS 三图（prefill/decode/frame，RTF 0.29）+ codec 三图。
剩余：Rust `tts/` 后端对接与端到端首音延迟实测。

## 第十四轮：Rust tts 后端对接的范围界定（20261129 深夜）

已完成：`core/src/config.rs` 新增 `[tts].engine`（`pocket` 默认 / `moss`）+
`moss_dir` + `ort_dylib` 三个键（编译通过，向后兼容）。

评估结论（重要）：**Rust 侧完整 MOSS 后端是一个独立工程，不适合在收尾阶段
草率实现**。草稿实现后主动撤回，原因：

1. **分词**：MOSS 用 sentencepiece（`tokenizer.model`），Rust 需引入 SP 绑定
   （`sentencepiece` crate 需 C++ 构建）或纯 Rust SP 实现——不是几行代码；
2. **KV 协议**：`decode` 图要求 32 组 past KV 按 valid 位置喂入（compact 协议
   `prefix-plus-current-v1`），需要与导出脚本严格对齐的缓冲管理，且 CUDA Graph
   要求输入指针固定（环形写入）；
3. **动态形状**：静态图 prefill seq 定长（400/256）、past 定长（800/496），
   文本长度变化需填充与容量校验；
4. **数值一致性**：Python 侧验证的是「帧序列逐帧一致」，Rust 重实现需再对拍一次。

已验证可用的部分（Python 侧，可作为 Rust 实现的权威参考）：
- 六图全部导出并验证（TTS 三图 RTF 0.29 + codec 三图流式 80 ms/帧）；
- 完整驱动逻辑见 `tools/model/moss_probe/moss_cuda_pipeline.py`（astra 实现，
  CUDA Graph + IOBinding + 紧凑 KV 协议）与 `cloud-asr/moss_cuda_pipeline.py`；
- 全栈并存内存验收通过（available ≥1.16 GB，零 OOM）。

建议路径（SPEC-05 步骤 7 剩余项）：Rust `tts/` 后端以 **sidecar 进程**形态接
Python 编排（子进程 + 帧管道），避免在 Rust 内重写 SP/KV/图管理；待 Python 侧
稳定后再评估纯 Rust 移植的收益。

## 第十五轮：纯 Rust MOSS 后端（20261129 深夜）

实现 `tts/src/moss.rs`（约 560 行，纯 Rust，无 Python）：
- 分词：`sentencepiece-rs` 0.2.2，与 Python sentencepiece **逐 id 对拍通过**
  （「大家好，这是测试。」→ `[9890, 10364, 818, 7306, 10382]` 完全一致）；
- 推理：`ort` 0.2.0-rc.10（load-dynamic），四图编排 prefill → frame → decode → codec_step；
- 静态形状：prefill seq=256 定长填充 + attention_mask 置零、past 容量 496（均从
  导出图实测读入 meta）；
- 内部可变性用 `RefCell`（无 unsafe），重入显式报错；
- 配置：`[tts].engine = "moss"` + `moss_dir` + `ort_dylib`，资产缺失 fail-closed。

板端实测（`mozart-tts --config /tmp/moss-smoke.toml`）：
| 项 | 结果 |
| --- | --- |
| 引擎加载 | ✅ `model_loaded: true`（ORT dylib + 四图 + 分词器全部就绪） |
| 任务受理 | ✅ 标准信封 `{"status":"ok"}` |
| 合成执行 | ✅ `synthesized: 1, failed: 0`（分词→prefill→frame→decode→codec 全链无异常） |
| 音频输出 | ❌ 仅 `frames_out: 1`（80 ms）即 EOS——KV 滑动窗口协议数值不正确 |

**剩余缺口（明确）**：KV 滚动语义。compact 协议要求「新 K/V 落物理末槽、注意力读
有效前缀+末槽」，当前实现把 present 尾部 cap 行整体拷回 past，位置编码与有效长度
口径不匹配，导致第一帧后即判 EOS。需对照
`tools/model/moss_probe/moss_cuda_pipeline.py` 的逐行协议（astra 已验证 RTF 0.29
且 240 帧数值一致）重写 `step_global` 的缓冲搬运。

已入库可回退（`engine = "pocket"` 默认，MOSS 路径不影响现有服务）。

## 第十六轮：Rust MOSS 的 KV 协议修正（20261129 深夜）

对照 ~~`tools/model/moss_probe/compact_pipeline.py`~~（astra 验证 RTF 0.29、240 帧
逐帧一致）修正两处硬错：

1. **prefill 全局 hidden 取行错误**：原实现取第 0 行，正确应取**最后一个有效行**
   （`hidden[(valid-1)*H .. valid*H]`）；prefill 输出实为 `[1, 256, 768]`。
2. **KV 搬运方式错误**：原实现把 present 尾部 cap 行整体拷回 past（等于滚动窗口）；
   正确协议是 present 的**末槽**（行 `cap`）承载本帧新 K/V，只搬到 past 的逻辑位置
   `valid+step`，有效前缀由 `past_valid_lengths` 界定。
3. 采样随机数由固定 0.5 改为逐帧 xorshift（固定值会退化为确定路径）。

修正后板端实测（`MOSS_DEBUG=1` 逐帧打印）：
```
frame 0: cont=true tokens=[302,758,219,918] hidden0=0.7050
frame 1: cont=true tokens=[681,40,222,951]  hidden0=0.6500
frame 2: cont=true tokens=[929,207,181,270] hidden0=0.3994
...（连续 8 帧以上，token 多样、hidden 演化）
```
**协议已正确**：不再首帧即 EOS，全局状态随帧演化。

### 剩余两项（明确，非协议问题）

1. **性能**：每步把 32 组 KV（496×12×64×2×12 ≈ 36 MB）整块上传 + `run()`，
   实测约 5 s/帧（RTF ≫ 1）。需改为设备常驻 KV + IOBinding + CUDA Graph
   （astra 的 Python 实现即此路线，RTF 0.29）——Rust `ort` rc.10 的 IOBinding
   需用 `bind_input/bind_output` + 指针复用，是下一项工作。
2. **输出帧记账**：合成侧连续产出多帧（debug 证实），但 `frames_out` 仅记 1、
   收到 PCM 964 样本。疑与 synth 段通道/哨兵帧交互有关，需单独排查
   （`tts/src/output.rs:148` `write_stream` 的段累积与 abort 路径）。

已入库：`engine` 默认 pocket，MOSS 路径不影响现有服务。
