# Mozart

面向角色声音还原的全本地 AI 声卡，运行于 NVIDIA Jetson Orin Nano Super 8 GB。

所有实时音频采集、降噪、变声、识别与合成均在设备本地离线完成，不上传音频、不占用宿主机算力。

![Mozart 主控制台演示](docs/images/console-live.gif)

<sub>实机前端录制（高松灯示例）：实时变声、双语字幕与文件队列 → 麦克风调校与 UL-UNAS 降噪 / AEC3 回声消除 → 一键试音校准与四参推荐 → 翻译播报切换 → 点击头像快切角色联动动态主题 → 暗色模式。</sub>

## 核心功能

- **端侧实时变声与离线转换**：在 8 GB 边缘板上本地运行 RVC（基于检索的语音转换），支持实时热切角色音色，同时提供离线音频文件转换队列。
- **前端降噪与防回声**：音频前端支持热切换神经降噪（UL-UNAS）与 WebRTC 在线声学回声消除（AEC3），在进入变声前压掉环境底噪并抵消随身外放回声。
- **AI 权重检索与一键安装**：内置基于 Rust 的轻量化 Agent（按需拉起、用完释放内存），组合分站点纯文本 Skill 与 8 个专用工具；平台不托管模型，经白名单下载至隔离区、验包配图与用户合规确认后，在本地一键编译并热重载。
- **自动塑形与一键试音校准**：针对外部开源模型提供一键试音校准，录制数秒干声即可在本地约 1 s 内算出匹配参数并拦截高噪或爆音；同时支持自研轻量化自动塑形模型（Sculptor，编译后小于 10 MB，单块推理 1.35 ms），说话时实时跟随语气动态调整声线与起伏。
- **双语字幕与离线翻译播报**：同一路麦克风采集并行输出中英实时双语字幕；切换模式即可使用参考音色在本地离线播报译文。

![Mozart AI 找音色与模型工作区演示](docs/images/model-workspace.gif)

<sub>模型工作区录制：一句话输入需求 → 流式跨站检索与萌娘百科配图 → 候选卡片与合规勾选确认 → 本地分阶段编译并热重载完成 → 角色切换与本地导入。</sub>

## 核心技术与架构

```text
麦克风 (48 kHz) ─► 前端清洗 (UL-UNAS 降噪 / WebRTC AEC3 回声消除)
                        │
        ┌───────────────┴───────────────┐
        ▼ 常驻并行                       ▼ 显存互斥（8 GB 按需让位）
  流式识别 + 本地翻译             ├─ 实时变声 (RVC + Sculptor) ──► 48 kHz 扬声器
        │                        ├─ 翻译播报 (本地参考音色 TTS) ──► 48 kHz 扬声器
        ▼                        └─ 离线文件变声 (串行队列)
  实时双语字幕
```

- **去 Python 端侧推理优化**：运行时由 Rust 负责采播与控制、C++ 独立进程负责推理。通过 TensorRT 半精度（FP16）、ARM NEON 向量指令重写特征索引检索、CUDA 锁页内存与定频，将单块 RVC 推理耗时压至 30 ms 以内；听感上补齐清辅音保护与音量跟随，并关闭无声段插值消除机械电音。
- **模块化隔离与显存互斥**：采集、增强、推理、识别、翻译、合成拆分为独立进程，通过本机 Unix Socket 通信，单进程异常可自动拉起；实时变声、翻译播报与离线文件任务按租约互斥并自动卸载对侧模型，确保 8 GB 统一内存稳定运行。
- **开放可扩展与多端接入**：降噪后端、断句模型、翻译与语音合成引擎均支持配置切换；站点检索策略拆为无脚本纯文本 Skill，改版可即时更新、接新站无需改固件。控制面先收口于 `mozart-ctl` 命令行，再经独立 Rust 适配器为 Vue/TypeScript 控制台提供 HTTP/SSE 接口。

## 实测对比与端侧适配

以下指标均在 NVIDIA Jetson Orin Nano Super 8 GB（JetPack 6、TensorRT 10.16、`jetson_clocks` 定频）实机测得：

### 关键优化对比

| 维度 | 优化前 / 对照基线 | 当前实测 | 依据 |
| --- | --- | --- | --- |
| 实时变声单块推理（240 ms 块） | 176.7 ms（FP32 + 标量检索） | **29.9 ms**（常规大索引）/ **26.7 ms**（带 Sculptor，GPU 占空比 11%） | [延迟报告](reports/realtime-quality-latency-20261125/RESULTS.md)、[FP16 对拍](reports/sculptor-golden-parity-20261128/RESULTS.md) |
| 特征索引检索（13.9 万向量） | 88.6 ms（CPU 单线程） | **6.0 ms**（ARM NEON + 4 线程，提速 14.8×） | [延迟报告](reports/realtime-quality-latency-20261125/RESULTS.md) |
| 端到端净延迟（物理回录） | 582 ms（基线） | 实时变声 **350–405 ms**（纯 RVC 滞后约 305 ms）；音频直出 **45 ms** | [延迟报告](reports/realtime-quality-latency-20261125/RESULTS.md)、[首轮实测](reports/realtime-pipeline-20261112/RESULTS.md) |
| 板端 vs PyTorch 参考对拍 | 桌面 PyTorch 参考 | Log-Mel 相关 **0.9930**，基频中位偏差 **10 音分**（离线 40 kHz） | [多模型对拍](reports/multi-model-file-20261115/RESULTS.md) |
| 回声消除（WebRTC AEC3） | 未开启回声消除 | 回环衰减 **32.3 dB**；外放物理声学远端单讲 ERLE **18.7 dB** | [AEC 实录](reports/aec-verify-20261128/RESULTS.md) |
| 双语识别与播报管线（23 用例） | 综合错误率 30.2%；PocketTTS 首声 1.1–4.2 s | 综合错误率 **12.9%**（降 57.4%）；MOSS-TTS 首声 **61–70 ms** | [管线优化](reports/pipeline-optimization-20261206/RESULTS.md)、[SPEC-05](docs/SPEC/SPEC-05-language.md) |
| 8 GB 多模式并发余量 | RVC + TTS 并存最低 159 MiB | 显存互斥 6 步连切全程可用内存 **≥ 816 MiB**，零重启、零欠载 | [管线优化](reports/pipeline-optimization-20261206/RESULTS.md) |

### 端侧适配参数

| 项目 | 规格与约束 |
| --- | --- |
| 目标平台 | NVIDIA Jetson Orin Nano Super 8 GB（ARM64、JetPack 6），TensorRT / ONNX Runtime，无常驻 Python |
| 音频采样率与帧长 | ALSA 采集与播放固定 `48 kHz` / `20 ms` 帧；前端共享增强与识别 `16 kHz`；RVC 原生输出 `32 / 40 / 48 kHz` |
| 实时变声窗口几何 | 默认切块 `240 ms`（`2.5 s` 历史上下文）；淡化 `50 ms` + SOLA 搜索 `10 ms` 定值；启动缓冲默认 `340 ms`（定频 FP16 实测可压至 `260–280 ms`） |
| 变声模型与校准 | 兼容 RVC v2（`f0` + RMVPE），共享 HuBERT / RMVPE 特征引擎；一键校准采音 `5 s`、本地推理约 `1 s`；可选 Sculptor 模型 `< 10 MB` / `1.35 ms` |
| 离线文件转换 | 支持 `.wav`、`.mp3`、`.m4a`、`.aac`、`.flac`、`.ogg`，默认单文件上限 `100 MiB` / `300 s`，输出 `48 kHz` WAV |

## 文档

| 文档 | 内容 |
| --- | --- |
| [docs/GUIDE.md](docs/GUIDE.md) | 配置概念与 CLI 操作 |
| [docs/SETUP.md](docs/SETUP.md) | 设备目录规范、资产、部署与板端测试 |
| [docs/config.md](docs/config.md) | TOML 配置 schema |
| [docs/SPEC/SPEC.md](docs/SPEC/SPEC.md) | 模块规格索引与跨模块分工 |
| [docs/ARCHITECTURE-HIGHLIGHTS.md](docs/ARCHITECTURE-HIGHLIGHTS.md) | 代码架构、开发流程与运维体系 |
| [TARGET.md](TARGET.md) | 产品目标与验收原则 |
| [docs/FUTURE.md](docs/FUTURE.md) | 后续演进方向 |
| [web/README.md](web/README.md) | Vue/TypeScript 前端控制台说明 |
| [web-adapter/README.md](web-adapter/README.md) | HTTP/SSE 适配器说明 |
| [AGENTS.md](AGENTS.md) | 仓库工程约束与提交约定 |

## 许可

MIT，见 [LICENSE](LICENSE)。
