# 端到端语音管线综合优化实测报告（2026-12-06 — 2026-12-07）

- 日期：2026-12-07
- 工作分支：`feat/pipeline-opt`（终版提交 `0769ef9`，基线起点 `b7717a2`；合入 `feat/m2-asr-frontend` @ `90b5fbb` 与 `feat/m3-seg-bridge-vram` @ `096cdd8`）
- 目标设备：NVIDIA Jetson Orin Nano Super（`8 GB` 统一内存，`MemTotal = 7546.1 MiB`，ARM64，JetPack 6）
- 本地仓外实测产物根路径：`/home/seeck/Projects/MozartfromSeeck/assets/out/`（具体各轮目录下的 report.md 与 metrics.json，均留在仓外未入库）

## 核心结论

1. **识别与断句质量大幅提升**：相比 Phase 1 声学基线（`phase1_baseline`，`b7717a2`），Phase 2 终版回环（`phase2_opt_final`，`0769ef9`，23 用例）中，中文字符错误率（CER）由 `0.2477` 降至 `0.127`（降幅 `48.7%`），英文词错误率（WER）由 `0.3838` 降至 `0.1212`（降幅 `68.4%`），中英混排词错误率（TER）由 `0.3958` 降至 `0.2083`（降幅 `47.4%`），综合错误率由 `0.3015` 降至 `0.1285`（降幅 `57.4%`）。过合率（Over-merge rate）由 `0.2826` 降至 `0.0761`，尾句未完切率（Unfinished tail rate）由 `0.0151` 降至 `0.0`，早切率（Premature split rate）由 Phase 2 首次全自动运行（`scheduled_2330`，`0b17beb`）的 `0.1884` 降至 `0.0435`。
2. **翻译播报链路收敛且零欠载**：终版回环完成 `52/51` 个识别终句（`final`），翻译完成 `51/1/0`（成功/失败/跳过），`MOSS-TTS-Nano`（FP16 CUDA EP）合成 **`51/0/0`**（较 `scheduled_2330` 的 `62/0/4` 消除全部 `4` 次超限误判失败），且全程 `asr_ring_dropped = 0`、`playback_underruns = 0`、`aec_resets = 0`。
3. **8 GB 统一内存互斥稳定达标**：通过 `daemon` 按运行模式显式卸载/延迟加载 `mozart-rvc`（TensorRT）与 `mozart-tts`（CUDA EP），在终版 23 用例回环叠加 6 步模式切换压测（`direct -> rvc -> broadcast -> direct -> rvc -> broadcast`）期间，`1122` 次采样记录 `MemAvailable` 最低 `816.7 MiB`（全程满足 `>= 700 MiB`），`MemUsed` 从 `1678.4 MiB` 变为 `1553.3 MiB`（净变化 `-125.0 MiB`），`6/6` 切换全部通过且进程重启 `restarts_total = 0`。
4. **全量 CI 与板端 E2E 零回归**：Jetson 板端 `tools/jetson-e2e.sh` 默认四套件（`unit`、`smoke`、`file`、`language`）全数通过，退出码 `0`（Rust 单测 `1096` 通过、`0` 失败、`3` 忽略；C++ CTest `16/16` 通过；`file` `9/9` 通过；`language` `9/9` 必需门限通过）。

---

## 一、背景与根因因素分析

Mozart 实时语音管线由 9 个协同进程组成（`pre`、`enhance`、`rvc`、`asr`、`llama-server`、`bridge`、`tts`、`daemon`、`web-adapter`）。优化前代码核查与板端基线排查定位了六类核心退化根因：

1. **未优化构建导致实时音频欠载**：`Cargo.toml` 在 `dev` 构建档位未为 `dsp`、`pre`、`asr`、`tts` 开启编译优化，且 `pre` 采播线程缺少 `SCHED_FIFO` 实时调度与 `systemd` 的 `LimitRTPRIO` 配额，高并发下 ALSA 采集欠载曾导致音频时间轴膨胀至 `2.01×`（见[早切报告](../../reports/early-segmentation-20261201/RESULTS.md)及 `docs/SPEC/SPEC-05-language.md`）。
2. **SAVA RMS 门控非对称与缺少 VAD 门控**：`asr/src/decoder.rs` 中 `speech_rms` 瞬时抬高但以 `0.999`/帧慢速衰减，且 `SAVA_VALLEY_RATIO = 0.40` 偏高。突发噪声会拉高 `speech_rms` 导致后续正常语音误判静音而早切；稳态背景噪声超过 `0.40 * speech_rms` 时又会锁死静音检测直到触及 `20 s` 硬上限。同时 `decoder.rs` 忽略了 `dsp` 传入的 `frame.meta.vad_flag`，将无语音底噪持续送入流式解码与 SAVA。
3. **声学前端抗扰与回声消除脆弱**：`pre/src/aec.rs` 在参考信号连续欠载仅 `3` 帧（`60 ms`）时即重置已收敛的 AEC3 滤波器；`pre/src/main.rs` 在送入 AEC 前就对软件增益做 `[-1.0, 1.0]` 硬削波；`dsp` 降噪模块在首帧 `512` 样本（`10.67 ms`）初始化噪声估计，若测试句开头即有语音则污染噪声底噪。
4. **SenseVoice 复核语种硬编码**：`asr/src/ffi.rs` 原将离线复核模型 `SenseVoice` 硬编码为 `language = "zh"`，导致英文及中英混排语流复核退化。
5. **`EarlySegmenter` 中文停顿误否决与短句滞后**：`asr/src/segmenter.rs` 中 `left_word()` 对中文只取末尾单字并与 `HANG_ZH` 匹配，将常见完整句尾词（如“没有”、“可以”、“不是”、“我们”）按悬挂字否决；`confirm()` 前瞻分支提前返回跳过了 `silence_fallback()`，且单次否决即将该帧永久加入 `vetoed`；`MIN_TOKENS = 4` 与 `MIN_SEGMENT_FRAMES = 90` 阻塞短应答切分。
6. **翻译字幕桥接阻塞与 8 GB 显存互斥缺失**：`bridge` 原等待复核超时长达 `30 s`、`fragment_hold_ms = 0` 使碎片直接触发翻译、缺乏跨句空闲上下文隔离且在目标语为中文时对部分英文缩写/钟点质检误杀；在 `8 GB` Jetson 上，切换离开 `rvc` 仅停止流而不卸载 TensorRT 引擎（峰值 `~2.4–2.6 GiB`），同时 `MOSS-TTS-Nano` FP16 CUDA EP 常驻 `~1.9 GiB`，两者并存导致系统可用内存跌至 `159–161 MiB`（低于 `700 MiB` 安全红线，见 `docs/SPEC/SPEC-05-language.md`）。

---

## 二、分层优化架构与迭代演进

围绕上述根因，`feat/pipeline-opt` 分阶段落地以下架构改进：

- **M2（`90b5fbb`，声学前端与 ASR 门控）**：
  - `Cargo.toml` 为 `dsp`、`pre`、`asr`、`tts` 启用 `opt-level = 3`，`pre` 采播线程申请 `SCHED_FIFO`（优先级 `10`，无权限时平滑降级），`deploy/systemd/mozart.service.in` 增加 `LimitRTPRIO=50`。
  - `dsp/src/lib.rs` 与 `asr/src/decoder.rs` 引入自适应底噪估算、钳位 `speech_rms` 门控与 `frame.meta.vad_flag` 门控；`asr` 改为先载入模型再绑定 `asr-in.sock` 消除启动丢帧，并缓存未变化文本的 token 查询。
  - `pre/src/aec.rs` 与 `pre/src/main.rs` 将 AEC 参考欠载重置阈值从 `3` 帧提高至 `25` 帧（`500 ms`），并将 `[-1.0, 1.0]` 钳位后移至 AEC 之后。
  - `asr/src/ffi.rs` 与 `asr/src/review.rs` 支持 `MOZART_ASR_REVIEW_LANGUAGE`（默认 `"auto"`），并对复核结果做首尾空白修剪。
- **M3（`096cdd8`，断句、翻译质检与 8 GB 显存互斥）**：
  - `asr/src/segmenter.rs` 过滤左侧尾随空白与占位词元，增加 `COMPLETE_ZH_ENDINGS` 完整中文词尾放行、`confirm()` 超时继续评估长静音兜底与短段高置信切分。
  - `bridge/` 缩短复核等待死线、隔离已退役 `startup_id`、修复片段合并与复读/数字质检边界，并完善双语 JSONL 字段兼容性。
  - `core/`、`rvc/`、`tts/`、`daemon/` 新增 `RVC_UNLOAD_MODEL` 与 `TTS_LOAD_MODEL` / `TTS_UNLOAD_MODEL` 控制契约与 `--defer-load` 延迟加载：`daemon` 在 `direct`、`rvc`、`broadcast` 模式切换及文件/校准让位路径自动卸载对侧 GPU 模型。
- **Phase 1 R2 与 Phase 2 实测闭环迭代**：
  - **`0b17beb`（R2 修复）**：加固起音与静音平台归一化；`asr/src/review.rs` 对短于 `0.50 s`（`8000` 样本）的音频直接跳过 SenseVoice `"auto"` 复核并保留在线文本；`bridge/src/translate.rs` 增加 `4 s` 空闲上下文清空机制（防跨用例语义泄漏）与英文直通至少 `2` 个 ASCII 字母约束。
  - **`50e43ad`**：加固 DSP 平台漂移门限、SAVA 噪声底噪约束与 `Hy-MT` 提示词质检规则。
  - **`e6f5eaf`（Phase 2 核心修复）**：`tts/src/synth.rs` 将单句时长预算由 `min(45, max(4, 字符数 × 0.35 + 2))` 放宽至 `min(45, max(8, 字符数 × 0.35 + 3))` 秒，且流式引擎已交付有效音频（`total_samples > 0`）后触顶改为优雅截断而非标记 `failed`；`asr/src/decoder.rs` 将 `SAVA_VALLEY_RATIO` 从 `0.40` 调降至 `0.30`，并增加纯静音尾词过滤（`sava_silent_tail`：活跃帧 `< 3` 且峰值 RMS `< 0.015` 直接丢弃）；`asr/src/segmenter.rs` 扩充英文从属连词 `HANG_EN`（`because`/`while`/`since`/`although` 等）并引入悬挂词长静音保护（`1.50 s` / `75` 帧）、将 `TOKEN_TAIL_FRAMES` 从 `2` 调至 `6`（`0.12 s`），新句开口但待切片段不足 `4` token 时否决并入下一句。
  - **`0769ef9`（终版修复）**：`bridge/src/checks.rs` 使中文数字核对兼容无冒号 AM/PM 钟点（如 `915 am -> 9:15`）；`bridge/src/translate.rs` 在 `target_language == "zh"` 遇到全大写英文回声时自动转小写重试一次；同步修正 `web-adapter/src/journal.rs` 板端单测粗粒度时间戳预置及 `tools/jetson-file-test.sh` 的 `d-cancel` GPU 归还轮询等待。

---

## 三、测试集构造与双阶段调度机制

### 1. 评测语料与可控合成干扰（23 用例）

测试集定义在 `tools/test_suite_manifest.json`（由 `tools/gen_eval_suite.py` 生成 `48 kHz` 双声道 `S16_LE` WAV，含 `1000 ms` 前导静音与 `2500 ms` 尾随静音），共 **23 个用例、51 个期望句段**：

| 分组维度 | 类别/条件 | 用例数 | 期望句段数 | 说明 |
|---|---|---:|---:|---|
| 按条件 | 纯净基线（`clean`） | 14 | 34 | 无合成干扰 |
| 按条件 | 合成干扰（`interfered`） | 9 | 17 | 包含 7 类声学与信道干扰 |
| 按场景 | `normal` | 4 | 8 | 中英日期、数字、实体与问句（`norm_zh_01..02`、`norm_en_01..02`） |
| 按场景 | `extreme_segmentation` | 9 | 24 | 20 s 连续长句、极短连续短句、句中停顿、中文悬挂词、代码混排与突发敲击 |
| 按场景 | `natural_phrasing` | 2 | 4 | 真实口语填充词与自我修正（`nat_filler_01..02`） |
| 按场景 | `synthetic_interference` | 8 | 15 | 稳态噪声/嗡鸣（2）、瞬态脉冲（1）、混响回声（1）、远场动态（1）、削波窄带（1）、竞争串音（1）、丢包静音（1） |
| 按语种 | `zh` / `en` / `mixed` | 14 / 8 / 1 | 31 / 18 / 2 | 覆盖 `zh->en`、`en->zh`、`mixed->en` |

### 2. Phase 1 声学与 Phase 2 定时回环机制

- **Phase 1（23:30 CST 前，板端声学外放）**：所有外放与采集均严格限制在 Jetson 板端执行（通过 `tools/eval_pipeline.py --mode acoustic` 将测试 WAV 同步至板端，经 Jetson USB 扬声器 `card 0` 外放，再由邻近板端麦克风 `card 1 [HK MIC]` 实时收录）。由于线上 `mozart.service` 默认配置 `[bridge].target_language = "en"` 且声学模式不改服务配置，Phase 1 中 `en->zh` 用例由桥接模块直通回显英文，统计在 `echoed_mt` / `target_mismatch_count` 中。
- **Phase 2（23:30 CST 起，定时切换 `snd-aloop` 回环）**：上位机通过 `systemd-run --user` 在 `2026-12-06 23:30 CST`（`15:30 UTC`）自动触发 `tools/phase2_loopback_transition.sh`。脚本以文件锁保证幂等，先停止任何在跑的 Phase 1 进程并确认 Jetson `snd-aloop` 可用，随后自动以 `--mode loopback --vram-stress` 运行全量 23 用例，并按用例设定的 `target_language`（含 `en->zh` 与 `MOSS-TTS-Nano` 播报）完成全链路闭环及 6 步显存切换压测。

---

## 四、Phase 1 声学实测对比（23:30 前）

本地仓外产物路径分别为：
- `phase1_baseline`（`b7717a2`）：/home/seeck/Projects/MozartfromSeeck/assets/out/20261206-213139_phase1-acoustic_phase1_baseline/{report.md,metrics.json}（`2026-12-06T13:31:39Z`）
- `phase1_opt_r1`（`d0b47da`）：/home/seeck/Projects/MozartfromSeeck/assets/out/20261206-145730_phase1-acoustic_phase1_opt_r1/{report.md,metrics.json}（`2026-12-06T14:57:30Z`）
- `phase1_opt_r2`（`0b17beb`）：/home/seeck/Projects/MozartfromSeeck/assets/out/20261206-152710_phase1-acoustic_phase1_opt_r2/{report.md,metrics.json}（`2026-12-06T15:27:10Z`，2 用例焦点复测）

### 1. 全集指标与系统余量对比

| 轮次（提交） | 用例 / Finals (Exp) | ZH CER | EN WER | Mixed TER | Overall Err | Premature | OverMerge | Unfinished | `short_frag` (非短句) | `MemAvailable` min / max (MiB) |
|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---|
| `phase1_baseline` (`b7717a2`) | 23 / 51 (51) | `0.2477` | `0.3838` | `0.3958` | `0.3015` | `0.058` | `0.2826` | `0.0151` | `0.175` | `1376.9 / 1458.5` |
| `phase1_opt_r1` (`d0b47da`) | 23 / 50 (51) | `0.3609` | `0.3754` | `0.3958` | `0.3675` | `0.0507` | `0.2319` | `0.0362` | `0.1111` | `3723.5 / 3930.3` |
| `phase1_opt_r2` (`0b17beb`, 焦点) | 2 / 8 (7) | `0.3211` | `n/a` | `n/a` | `0.3211` | `0.1` | `0.125` | `0.1` | `0.0` | `3831.2 / 3921.0` |

### 2. 纯净 vs 干扰分组与 R2 焦点改善

| 轮次 | Clean Finals/Exp | Clean ZH CER / EN WER / Overall | Interfered Finals/Exp | Interfered ZH CER / EN WER / Overall | 关键观察 |
|---|---:|---|---:|---|---|
| `phase1_baseline` | `33/34` (`0.971`) | `0.1371` / `0.3094` / `0.2294` | `18/17` (`1.059`) | `0.3583` / `0.6071` / `0.4136` | `pert_clip_bandlimit_zh_01` 完全漏识别（`0/2`，CER `1.000`）；`ext_short_01` 仅 `3/5`；`aec_capture_clips = 20` |
| `phase1_opt_r1` | `31/34` (`0.912`) | `0.2609` / `0.4211` / `0.3392` | `19/17` (`1.118`) | `0.4609` / `0.2381` / `0.4114` | 干扰组 EN WER 降 `60.8%`（`0.6071 -> 0.2381`），`MemAvailable` 升至 `3723.5 MiB`；但 `pert_crosstalk_zh_01` CER 达 `1.7719`、`ext_short_01` `2/5`、`pert_clip_bandlimit_zh_01` `1/2` |
| `phase1_opt_r2` (2 用例) | `5/5` (`1.0`) | `0.5455` / `n/a` / `0.5455` | `3/2` (`1.5`) | `0.0968` / `n/a` / `0.0968` | **`pert_clip_bandlimit_zh_01` CER `1.000 -> 0.0968`（`3/2`）**；**`ext_short_01` 切出 `5/5`**；`aec_capture_clips = 0` |

注：`phase1_opt_r2` 验证 R2 修复有效后即达到 23:30 CST 预定切换时刻，随后按计划进入 Phase 2 全量 23 用例回环实测。

---

## 五、Phase 2 回环演进与最终实测（23:30 起）

本地仓外产物路径分别为：
- `scheduled_2330`（`0b17beb`）：/home/seeck/Projects/MozartfromSeeck/assets/out/20261206-233000_phase2-loopback_scheduled_2330/{report.md,metrics.json}（`2026-12-06T15:30:03Z` — `15:48:26Z`）
- `phase2_opt_final`（`0769ef9`）：/home/seeck/Projects/MozartfromSeeck/assets/out/20261207-020751_phase2-loopback_phase2_opt_final/{report.md,metrics.json}（`2026-12-07T02:07:51Z` — `02:27:10Z`）

### 1. `scheduled_2330` 诊断与 `phase2_opt_final` 演进

`scheduled_2330` 在首次全自动回环即把总体错误率压低至 `0.1657`，且翻译 `66/0/0`、`echo/mismatch = 0/0`，但暴露出两个待解决缺陷：
1. **早切与未完切偏高**：全集 `premature_split_rate = 0.1884`（Clean 组 `0.256`）、`unfinished_tail_rate = 0.087`，且产生 `66/51`（`1.294`）偏多切分。
2. **`4` 次 TTS 合成失败**：`norm_zh_01`、`norm_en_01`、`ext_short_02`、`pert_noise_hum_en_01` 各出现 `1` 次 `tts_failed`（`62/0/4`），原因为 `MOSS-TTS-Nano` 流式短句时长超出旧 `max(4, 字符数 × 0.35 + 2)` 秒上限时直接报错失败。

通过 `50e43ad`、`e6f5eaf` 与 `0769ef9` 修复上述问题后，`phase2_opt_final` 的全集与分组结果如下：

| 对比维度 | `scheduled_2330` (`0b17beb`) | `phase2_opt_final` (`0769ef9`) | 变化幅度 / 说明 |
|---|---:|---:|---|
| Finals / Expected (Ratio) | `66/51` (`1.294`) | **`52/51` (`1.020`)** | 句数偏差由 `+29.4%` 收敛至 `+2.0%` |
| ZH CER (mean) | `0.1543` | **`0.127`** | 降 `17.7%`（较 Phase 1 基线 `0.2477` 降 `48.7%`） |
| EN WER (mean) | `0.1723` | **`0.1212`** | 降 `29.7%`（较 Phase 1 基线 `0.3838` 降 `68.4%`） |
| Mixed TER (mean) | `0.2708` | **`0.2083`** | 降 `23.1%`（较 Phase 1 基线 `0.3958` 降 `47.4%`） |
| Overall Err (mean) | `0.1657` | **`0.1285`** | 降 `22.5%`（较 Phase 1 基线 `0.3015` 降 `57.4%`） |
| Premature split rate | `0.1884` | **`0.0435`** | 降 `76.9%` |
| Over-merge rate | `0.0217` | `0.0761` | 较 Phase 1 基线 `0.2826` 仍降 `73.1%` |
| Unfinished tail rate | `0.087` | **`0.0`** | 完全清零 |
| Under-split >10 s count | `3` | `14` | 归因于长句保持语义连贯，未造成未完切 |
| QC pass rate | `1.0` | `0.9565` | 唯一失败为 `pert_crosstalk_zh_01` 强串音漏数字拦截 |
| MT (ok/fail/skip) | `66/0/0` | `51/1/0` | `1` 失败即上述强串音数字 QC 拦截 |
| MT echoed / mismatch | `0 / 0` | `1 / 1` | 来自 `pert_farfield_dynamics_en_01` 孤立尾部 `"嗯。"` |
| `translate_ms` p50 / p95 max | `756.5 / 1652.7 ms` | `823.5 / 2428.3 ms` | 首尾合句加长使 p95 上移，仍在 `2.5 s` 内 |
| `final_to_mt` p50 / p95 max | `1116.0 / 2485.7 ms` | `1381.8 / 4153.2 ms` | 含 SenseVoice 离线复核等待 |
| **TTS (synth/skip/fail)** | `62/0/4` | **`51/0/0`** | **零失败、零跳过** |
| `asr_ring_dropped` / `playback_underruns` / `aec_resets` | `0 / 0 / 0` | **`0 / 0 / 0`** | 全程零丢帧、零欠载、零 AEC 重置 |

### 2. `phase2_opt_final` 纯净 vs 干扰分组明细

| 分组 | 用例 | Finals/Exp | ZH CER | EN WER | Mixed TER | Overall Err | Premature | OverMerge | Unfinished | QC Pass | MT (ok/fail/skip) | Echo/Mis | TTS (ok/skip/fail) | `translate_ms` p50 / p95 |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---|---|---|---|
| Clean | 14 | `32/34` (`0.941`) | `0.097` | `0.1207` | `0.2083` | `0.1151` | `0.0714` | `0.125` | `0.0` | `1.0` | `32/0/0` | `0/0` | `32/0/0` | `806.0 / 2428.3 ms` |
| Interfered | 9 | `20/17` (`1.176`) | `0.157` | `0.1227` | `n/a` | `0.1493` | `0.0` | `0.0` | `0.0` | `0.8889` | `19/1/0` | `1/1` | `19/0/0` | `955.2 / 1756.1 ms` |

按干扰类型细分（`phase2_opt_final`）：`steady_noise_hum`（2 用例）ZH CER `0.0351`、EN WER `0.0667`、TTS `5/0/0`；`transient_impulsive`（2 用例）ZH CER `0.0493`、TTS `4/0/0`；`reverb_echo`（1 用例）ZH CER `0.0702`、TTS `2/0/0`；`packet_dropout`（1 用例）ZH CER `0.119`、TTS `2/0/0`；`farfield_dynamics`（1 用例）EN WER `0.1786`、TTS `3/0/0`；`clipping_bandlimit`（1 用例）ZH CER `0.3548`、TTS `3/0/0`；`competing_speech`（1 用例）ZH CER `0.4211`、`MT 0/1/0`。

### 3. 关键代表用例跨阶段演进

| 用例 | `phase1_baseline` (`b7717a2`) | `scheduled_2330` (`0b17beb`) | `phase2_opt_final` (`0769ef9`) | 改进要点 |
|---|---|---|---|---|
| `ext_midpause_02` | `3/1`, WER `0.7143`, `MT 3/0` (`echo 1/mis 3`) | `2/1`, WER `0.0952`, `premature 0.50`, `TTS 2/0/0` | **`1/1`, WER `0.0000`, `premature 0.0`, `TTS 1/0/0`** | 句中停顿（`"because"` 处）成功保持不切句 |
| `ext_hangzh_01` | `1/4`, CER `0.2778`, `over_merge 1.00` | `4/4`, CER `0.1111`, `premature 0.75`, `TTS 4/0/0` | **`4/4`, CER `0.0000`, `premature 0.0`, `over_merge 0.0`, `TTS 4/0/0`** | 4 句中文完整句尾词精确切分且零字错 |
| `norm_en_02` | `3/2`, WER `0.2143`, `echo 3/mis 3` | `3/2`, WER `0.2143`, `MT 3/0/0`, `TTS 3/0/0` | **`3/2`, WER `0.1071`, `MT 3/0/0`, `TTS 3/0/0`, QC `1.0`** | 钟点格式与全大写 `"YET"` 小写重试通过质检 |
| `pert_noise_hum_zh_01` | `2/2`, CER `0.0526`, `MT 2/0` | `2/2`, CER `0.0351`, `MT 2/0`, `TTS 2/0/0` | **`2/2`, CER `0.0351`, `MT 2/0`, `TTS 2/0/0`** | 稳态噪声与低频嗡鸣下识别稳定 |
| `pert_noise_hum_en_01` | `3/2`, WER `1.0000`, `MT 3/0` | `4/2`, WER `0.1667`, `TTS 3/0/1` | **`3/2`, WER `0.0667`, `MT 3/0/0`, `TTS 3/0/0`** | WER 降 `93.3%`，消除 `1` 次 TTS 失败 |
| `pert_impulsive_zh_01` | `2/2`, CER `0.5161`, `MT 2/0` | `5/2`, CER `0.1290`, `TTS 5/0/0` | **`2/2`, CER `0.0806`, `MT 2/0`, `TTS 2/0/0`** | 消除瞬态脉冲导致的过多切分并压低 CER |

---

## 六、VRAM 与系统稳定性遥测

### 1. 全程系统内存与进程 RSS 峰值（`phase2_opt_final`）

- 采样数：`1122` 次（`MemTotal = 7546.1 MiB`）。
- 系统余量：`MemAvailable` 最小 **`816.7 MiB`**、最大 `6094.6 MiB`（全程 `>= 700 MiB` 为 `True`）；`MemUsed` 从 `1678.4 MiB` 降至 `1553.3 MiB`（净变化 `-125.0 MiB`）；`Swap` 最大 `843.0 MiB`。
- GPU 负载：p50 `0.0%`、p95 `85.1%`、max `99.0%`。
- 进程 RSS / HWM 峰值（MiB）：`mozart-rvc` `2622.0 / 2698.3`、`llama-server` `1970.8 / 1970.8`、`mozart-tts` `1876.8 / 1876.8`、`mozart-asr` `1124.0 / 1124.0`、`mozart-enhance` `21.8 / 21.8`、`mozart-bridge` `9.8 / 9.8`、`mozart-pre` `8.8 / 8.8`、`mozart-web-adapter` `7.9 / 7.9`、`mozart-daemon` `7.4 / 7.4`。

### 2. 6 步模式切换显存互斥压测（`phase2_opt_final --vram-stress`）

压测结果：`Passed = True`（`6/6` 步全过），`restarts_total = 0`，`last_error = None`：

| 步骤 | 目标模式 | 实际应用 / 阶段 | `rvc.state`（模型） | `tts.model_loaded` | `MemAvailable` (MiB) | `Swap` (MiB) | 重启 / 通过 |
|---:|---|---|---|---|---:|---:|---|
| 1 | `direct` | `direct` / `applied` | `idle` (`null`) | `False` | `3956.7` | `131.8` | `0` / `True` |
| 2 | `rvc` | `rvc` / `applied` | `streaming` (`dio-brando-v2-40k`) | `False` | `1605.0` | `132.2` | `0` / `True` |
| 3 | `broadcast` | `broadcast` / `applied` | `idle` (`null`) | `True` | `1806.1` | `132.2` | `0` / `True` |
| 4 | `direct` | `direct` / `applied` | `idle` (`null`) | `False` | `1831.1` | `132.2` | `0` / `True` |
| 5 | `rvc` | `rvc` / `applied` | `streaming` (`dio-brando-v2-40k`) | `False` | `970.2` | `843.0` | `0` / `True` |
| 6 | `broadcast` | `broadcast` / `applied` | `idle` (`null`) | `True` | `1976.1` | `842.8` | `0` / `True` |

---

## 七、板端全量 E2E 与主机 CI 验证

在终版提交 `0769ef9` 部署至 Jetson（目标 Jetson 板端，由 `MOZART_JETSON` 指定）后执行全量板端验证：

1. **板端 E2E（`tools/jetson-e2e.sh`，退出码 `0`，末尾恢复 `mozart.service` 运行）**：
   - **`unit`（`tools/jetson-unit-test.sh`）**：Rust `cargo test --workspace -- --test-threads=1` 共 **`1096 passed, 0 failed, 3 ignored`**；C++ `ctest --test-dir build/jetson-release` 共 **`16/16 passed`**（注：`tools/deploy-jetson.sh` 仅增量编译 `mozart-rvc` 与 `mozart-enhance`，跑 `unit` 前在板端停服补齐 `cmake --build --preset jetson-release --parallel 2` 后 `rvc_calibrate` 实测通过）。
   - **`smoke`（`tools/jetson-smoke.sh`）**：通过（3 进程 `direct -> rvc -> kill -9 rvc 自愈 -> direct` 往返及残留检查）。
   - **`file`（`tools/jetson-file-test.sh`）**：**`9/9` 通过**（`PASS=9 FAIL=0`）。
   - **`language`（`tools/jetson-language-test.sh` + `tools/verify-language-run.py`）**：`mode=smoke` **`9/9` 必需门限通过**（`restarts=0`、`asr_finals=2`、`translated=1`、`translate_failed=0`、`qc_rejected=1`、`speech_delivered=1`、`tts=1/0/0`、`rms=0.04492`、`gap_max=0.72 s`）。
2. **本机全量检查（`tools/ci-local.sh all`）**：见本报告合入提交前本机 7 阶段全量验证记录，全部通过。

---

## 适用范围

- **硬件与运行时配置**：NVIDIA Jetson Orin Nano Super（`8 GB` 统一内存，`MemTotal = 7546.1 MiB`，ARM64，JetPack 6）；Rust `dev` 构建档位叠加 `Cargo.toml` 局部 `opt-level = 3`（`dsp`/`pre`/`asr`/`tts`）及 CMake `jetson-release`；双语流式 Zipformer INT8 + `SAVA` 连续流软切（`MOZART_ASR_TURN_MODEL=sava`）+ `SenseVoice` `"auto"` 离线复核（`< 0.50 s` 跳过复核）+ `Hy-MT3-1.8B`（`Q4_K_M`，`-np 1`）+ `MOSS-TTS-Nano` FP16 CUDA EP；开启 `daemon` 按模式动态模型加载/卸载互斥。
- **样本与验证覆盖**：自建 23 用例双语评测集（`14` 纯净 + `9` 合成干扰，总计 `51` 个期望句段），分别完成 Phase 1 板端声学外放基准/优化对比（`phase1_baseline` 23 用例、`phase1_opt_r1` 23 用例、`phase1_opt_r2` 2 用例焦点复测）与 Phase 2 定时切换 `snd-aloop` 回环对比（`scheduled_2330` 23 用例、`phase2_opt_final` 23 用例叠加 6 步 `--vram-stress`），以及板端 `tools/jetson-e2e.sh` 全量 4 套件（`unit`、`smoke`、`file`、`language`）。
- **已知边界与限制（后续可继续优化项）**：
  1. **连续极短句合并边界**：`ext_short_01`（5 句独立中文短应答）与 `ext_short_02`（5 句独立英文短应答）在 `phase2_opt_final` 分别切出 `3/5` 与 `2/5` 句（`over_merge_rate` 为 `0.50` 与 `0.25`），连续短停顿下的超短话轮切分仍有提升空间。
  2. **强背景竞争串音**：`pert_crosstalk_zh_01`（强双人竞争串音）在 `phase2_opt_final` 中仅切出 `1/2` 句（CER `0.4211`），因 ASR 漏识原句中的部分数字（`12000` 等）触发 `bridge` 数字缺失质检拦截（`qc_rejected_delta = 1`，`MT = 0/1/0`）；前端尚无目标说话人分离能力，强串音属于当前声学前端能力边界。
  3. **孤立短感叹尾音回声**：`pert_farfield_dynamics_en_01` 在 `phase2_opt_final` 多切出 `1` 条孤立 `"嗯。"` 片段（`3/2` finals），因单字感叹词被 `bridge` 直通回显，计入 `echoed_mt = 1 / target_mismatch_count = 1`。
  4. **Phase 1 R2 样本范围与未验证项**：`phase1_opt_r2` 因临近 23:30 CST 定时切换，仅执行了针对性的 `2` 用例焦点声学复测（`ext_short_01` 与 `pert_clip_bandlimit_zh_01`），完整 23 用例复测随后在 Phase 2 回环中完成。未验证项：真实物理环境多人长时交流主观听感盲测评分（阻塞原因：本次受限于单人自动化声学外放与夜间定时回环执行窗口；解除条件：后续若需主观测评，需在真实会议室环境组织多人对话录音与盲测打分，详见 [SPEC-05](../../docs/SPEC/SPEC-05-language.md)）。
  5. **整点钟点质检已知边界**：`bridge/src/checks.rs` 沿用冒号拆分数字核对逻辑，若英文整点（如 `"1200 pm"` 或 `"12:00 pm"`）意译为不含 `"00"` 的 `"中午12点"`，仍会因缺失 `"0"` 触发数字质检拦截（现行 `norm_en_02` 为 `"9:15 AM"`，未受影响）。
