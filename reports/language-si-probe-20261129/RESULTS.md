# 同传链路探测：双语 ASR、双向翻译词级时刻、CosyVoice2 冒烟

日期：2026-11-29。设备：Jetson Orin Nano Super 8 GB（jetson-wg）。目的：为 SPEC-05
「同传改造步骤 5–8」提供立项依据，全部数字为当日板端实测。

## 结论

1. 翻译引擎（Hy-MT3-1.8B）两个方向都达标，瓶颈全部在链路层：英文原文被
   `is_target_language` 直通不过 LLM；质检层对中文输出 100% 误杀；ASR 碎片句
   （56%）主导中→英译文质量。
2. 双语流式 ASR（bilingual-zh-en-2023-02-20 int8）在英文音频上消除全部
   zh 模型伪影：短碎句 22.4%→0%、复核失败 3%→0%、final 数 67→34。
3. CosyVoice2-0.5B PyTorch eager 路线判死：RTF 均值 3.69、RSS 峰值 6.7 GB；
   全 ONNX + int8 + 提示音色预计算是唯一合规路径。

## 实测一：英文音频过实时链（双语 ASR，5 min 样本）

配置：`ASR_MODEL_DIR=bilingual-zh-en-2023-02-20`，TTS/翻译默认。
对照（zh 模型同音频）：finals 67、短碎 22.4%、复核失败 3.0%、qc 拒 1.5%。

| 指标 | 双语模型 | zh 模型（对照） |
| --- | --- | --- |
| ASR finals | 34 | 67 |
| 短碎句率 | 0.0% | 22.4% |
| 复核失败率 | 0.0% | 3.0% |
| mt p50/p95 | 657/946 ms | 150/303 ms |
| 翻译成功 | 34/34 | 66/67 |

mt 变慢的原因：英文 final 经 passthrough 不走 LLM（`is_target_language`），
mt 口径差异由复核链路主导；对照也确认 single-language online/final 语言突变
（online 出中文乱码、final 出英文）。

## 实测二：词级时刻（env 门控流式插桩，`MOZART_BRIDGE_TOKEN_LOG`）

英文音频 300 s，Hy-MT + 英→中系统提示（`LLAMA_PROFILE=qwen_chat` +
`LLAMA_SYSTEM_PROMPT`，设备脚本新增透传）：

- LLM 请求 32 次（32 final 全成功），首词延迟 median **62 ms** / p95 72 ms；
- 出词速率 median **33 词/s**；整句生成窗 median 797 ms；
- SI 口径（说话结束→首译词）median **0.82 s** / p95 1.01 s；
- 译文质量抽样：人名地名年份型号否定全保住，无幻觉扩写；
- 质检拒绝 32/32：qc 规则按英文输出设计，`no alphanumeric content` 全杀中文。

## 实测三：廖恒访谈 5 min 过完整链（zh 模型，原生中→英方向）

- 104 final → 翻译 102、失败 0、qc 拒 2（拦住 ASR 数字听写错误）；
- **碎片句（<12 字）占 56%**，短碎 19.2%、句尾未完切 25.9%——碎片译文无意义，
  完整长句（9 句）译文自然流畅；
- 词级：首词 64 ms / 35 词/s。

## 实测四：CosyVoice2-0.5B PyTorch 冒烟压测（1200 字文本流、bria 15 s 克隆）

环境：`mozart-toolkit/cosy-env`（torch 2.15.0+cu132）+ 官方仓库克隆 +
torchaudio 打桩（aarch64 无 2.15 轮子；librosa 实现 load/fbank/Resample）。

| 指标 | 实测 |
| --- | --- |
| 模型加载 | 17 s |
| 流式输出 | 21 块音频连续 yield，全链跑通 |
| RTF | 均值 **3.69**（首块 12.5 含 triton 编译，稳态 ~3.1） |
| RSS 峰值 | **6.7 GB**（含 CUDA 统一内存） |
| GPU（GR3D） | 66–99% |
| onnxruntime | 无 CUDA EP（tokenizer 退化 CPU） |

判读：PyTorch eager 双杀（慢 + 大）；全 ONNX + int8 + 提示音色预计算
（内存 6.7→~1.5 GB，RTF 目标 ≤ 0.5）为唯一合规路径，对应 SPEC-05 步骤 7。

## 决策记录

- SPEC-05 新增步骤 5–8 四项待办（同传状态机、双语 ASR 上岗、CosyVoice2 ONNX
  移植、双向质检），验收口径见 SPEC。
- `translate_with_timings` 词级插桩转为 bridge 内建能力前的过渡实现入库
  （env 门控，默认路径零行为变化，reviewer 审查后修复 7 项）。

## 适用范围

- 配置：见各实测小节；单轮板端实测，未跨设备外推。
- 样本数：英文样本 300 s 一条（Macintosh IIfx 修复视频）、廖恒访谈 300 s
  一条（10 min 处截取）、CosyVoice2 单轮 1200 字文本流。
- 未验证项 1：CosyVoice2 ONNX 化后的 RTF/RSS（阻塞原因：导出管线未建；
  解除条件：步骤 7 实施后按同口径复测）。
- 未验证项 2：PocketTTS 中文输出音质（阻塞原因：本轮未做主观听测；
  解除条件：接物理声卡试听）。
- 未验证项 3：同传状态机端到端延迟（阻塞原因：状态机未实现；解除条件：
  步骤 5 实施后按 tokens.jsonl 契约复测）。

## 中文链路定向压测：逐跳诊断（20261129 20:5x，廖恒访谈 600-1200 s）

输入：访谈 600 s（zh 模型 canonical 口径）；标准答案：云端 XingChen 转写
（cloud-asr/runs/liaoheng/transcript.txt）。

| 跳 | 指标 | 判定 |
| --- | --- | --- |
| ASR | 204 final，碎片句（<12 字）52%，句尾未完切 25.5%；对照云端：切进词中（「天生」腰斩）、丢字（「前途的」丢失、「至少」→「少要」）、错字（「我们」→「这个」）、数字漂移（「10到15年」→「1010年」） | **主要污染源** |
| 翻译 | 长句译文准确；**碎片触发幻觉补全**——「如果你完全听客户的是没有。」译为 "if you completely ignore what the client says"（原意「听客户没前途」，语义反转且被播报）；数字漂移句被 qc 拦截（3 句） | 碎片引发幻觉 |
| TTS | 201 投递 / 0 异常 / 合成 200+1 skip | 无辜 |

结论：问题在 ASR 切分 + 碎片直译，不在翻译/TTS 引擎。修复序：同传状态机
（碎片挂起等上下文，步骤 5.2）→ 切分升级（步骤 4）→ 数字等价板端部署
（a32ca3c）。附带观察：utterance_id 词序混排（030:10 vs 30:100 字典序），
展示侧排序需按数值。
