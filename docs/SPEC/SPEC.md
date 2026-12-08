# SPEC 索引

状态：讨论中。最后更新：2026-12-08。

## 总体

以旧实现的数据流和模块边界为基线，重写并改进。按模块小步推进，每步独立验收。

跨模块分工：

- 运行时用 Rust；推理层保留 C++。
- 旧实现的 Python 服务纳入 Rust 重写范围；模型推理仍归 C++。
- 模块边界按旧实现的数据流划分。
- 每个接口契约写在提供方模块的规格里，本文件不复述。
- 前端保持 TypeScript。
- 离线模型导出也在讨论范围内；导出核心依赖 PyTorch，替代方案待评估。
- 验收评分标准见 [REQUIREMENTS.md](../REQUIREMENTS.md)。
- 第一版之后的提升点见 [FUTURE.md](../FUTURE.md)。

## 模块索引

| 顺序 | 文档 | 对应旧模块 | 状态 |
| --- | --- | --- | --- |
| 1 | [SPEC-01-core.md](SPEC-01-core.md) | IO：契约帧、环形缓冲、传输 | 讨论中 |
| 2 | [SPEC-02-pre.md](SPEC-02-pre.md) | preprocessor：采集、DSP、播放、路由 | 讨论中 |
| 3 | [SPEC-03-rvc.md](SPEC-03-rvc.md) | rvc-backend：推理核心与调度 | 讨论中 |
| 4 | [SPEC-04-daemon.md](SPEC-04-daemon.md) | state、api、monitor：入口与控制面 | 讨论中 |
| 5 | [SPEC-05-language.md](SPEC-05-language.md) | tools：识别、字幕、翻译、翻译播报、投递、变速 | 讨论中 |
| 6 | [SPEC-06-web.md](SPEC-06-web.md) | frontend、HTTP/SSE 适配器 | 首批接口与部署入口已实现，板端局部联调通过，完整验收保留 |
| 7 | [SPEC-07-device.md](SPEC-07-device.md) | usb-audio、usb-gadget | 待定 |
| 8 | [SPEC-08-verification.md](SPEC-08-verification.md) | rvc-golden、reports | 讨论中 |
| 9 | [SPEC-09-pipeline.md](SPEC-09-pipeline.md) | 开发与部署流水线 | 讨论中 |
| 10 | [SPEC-10-env.md](SPEC-10-env.md) | 模型资产与工具链（环境管理） | 讨论中 |
| 11 | [SPEC-11-preset.md](SPEC-11-preset.md) | 模型预设（按模型持久化会话参数） | 已实现 |
| 12 | [SPEC-12-file-chain-params.md](SPEC-12-file-chain-params.md) | 文件链参数与档位单一来源 | 讨论中 |
| 13 | [SPEC-13-model-management.md](SPEC-13-model-management.md) | 模型展示元数据、本地导入转化、注册表热重载与前端展示/定制演示页 | 已实现 |
| 14 | [SPEC-14-weight-finder.md](SPEC-14-weight-finder.md) | AI 开源权重检索、单文件数据源 Skill、原料工作区整理与安装衔接 | 已完成板端单测与线上检索/续流实测，真实 PyTorch/trtexec 编译装机闭环待测 |

阅读顺序按数据流：core → pre → rvc → daemon。语言、前端、设备、验证按需插入。

## 待办清单记法

本文件与各模块规格的待办清单是当前工作的唯一事实源，完成一项勾选 `[x]`。
`FUTURE.md` 只是暂存区，不是待办；从中取出条目先讨论确认，再写入对应模块待办。

各模块规格已于 2026-11-15 按规格-代码对照审查改为待办清单：

- `[x]` 已实现；`[ ]` 未实现或待定。未实现项附证据（文件:行号，审查时点快照，动手前先复核）。
- 标注"待决策"：规格之间或规格与实现不一致，先定方向再动手。
- 标注"存疑"：审查中不确定，需人工核实。
- 标注"（文档）"：只改文档或注释，不改行为。
- 标注 FUTURE / 条件项：有意推迟，不算欠账。
- `[x]` 只表示「现行且已实现」；已完成的验收数字与实现叙述不入本目录。

跨模块的待决策项集中在本文件"跨模块冲突"一节；模块内事项在各模块文件。
`[x]` 的处置与历史查法见下方「历史」一节。

## 历史

本目录只写现行。被取代的方向从源文件删除，不标 `[~]`、不留归档副本：标记挡不住误读，
只有一种状态的目录才挡得住。

- 取代的动作：同一提交内删旧写新，并在本文件变更记录追加一行。旧内容由 git 保留。
- `[x]` 只表示「现行且已实现」。实现叙述、已完成的验收数字与测试清单删除，契约、边界、
  未验证项与限制保留——前者是历史，后者是现行状态。
- 变更记录只做索引：一行写日期、对象与动词，不复述旧方案内容；换掉的方案名与理由写在
  提交说明正文里。
- 本规则只约束 `docs/SPEC/`。`reports/` 是实测证据，提到旧候选属事实记录，不受约束。

翻历史用两条命令：

```sh
git log --follow docs/SPEC/SPEC-05-language.md      # 某模块的改动史
git log -S <已换掉的方案名> --oneline               # 该方案的来龙去脉
```


## 跨模块冲突

1. **播报链路文档残留**（已实现）：SPEC-03 边界已指向 SPEC-05 扬声器分时直播，文档与实现一致。
2. **运行时状态归属**（已实现）：daemon 统一管运行时状态文件 `state.json`，桥不再自写 `bridge-state.json`。
3. **对外控制面**（已定）：Rust 独立适配器进程，全包静态文件 + REST + SSE + 文件上传下载。进程生命周期已按方案 1 归 `daemon` 监管（与业务子进程同级），控制面角色与 `mozart-ctl` 同级——一切控制读写均经 `daemon.sock` 单一权威，不直控业务子进程（仅字幕流只读 `subtitles.jsonl`）。循环等待已破。
4. **部署布局**（已定）：固定运行位 `~/mozart-runtime/bin` 为唯一部署目录，子进程同目录解析不变。releases 版本目录 + 原子切换为后续增强（SPEC-09 待办），不破坏同目录前提。
5. **pre 分发消费者**（已实现）：配置化，允许多支路，按统一规范声明消费者（`[[pre.consumers]]`，见 `core/src/config.rs` 与 `pre/src/ai.rs`）。
6. **控制信封对齐**（已实现）：TTS 任务应答改标准信封，type 回显请求号、体 `status`/`code`/`reason`/`data`，`utterance_id` 放 `data`。

- [x] 实时与文件变声统一选择自动塑形或备用手动调参；保留五键模型预设，贯通配置、状态与控制台（[SPEC-03](SPEC-03-rvc.md#塑形与备用手动调参)、[SPEC-04](SPEC-04-daemon.md)、[SPEC-06](SPEC-06-web.md)、[SPEC-11](SPEC-11-preset.md)）。
- [x] 修复默认塑形复审项：资产发布、实时参数对账、意图帧轴及控制台切换竞态（[SPEC-03](SPEC-03-rvc.md)、[SPEC-04](SPEC-04-daemon.md)、[SPEC-06](SPEC-06-web.md)）。
- [x] 本机 `all` 检查显式运行独立的 `adapter` 阶段（`tools/ci-local.sh`）。
- [x] 变声手动参数正向百分比滑块交互与 5 s 闭环一键试音校准（[SPEC-03](SPEC-03-rvc.md)、[SPEC-04](SPEC-04-daemon.md)、[SPEC-06](SPEC-06-web.md)）：`DAEMON_RVC_CALIBRATE`（`0x012E`，控制面总预算 `>= 20_000 ms`）经 `PRE_SET_MUTE` 停输出不停进程（不改 `State::mute`，无论成功、报错或超时均无条件恢复），由 `rvc` 的 `RVC_CALIBRATE`（`0x030A`，`daemon` 内部超时 `15_000 ms`）直绑 `rvc-in.sock` 采集 250 帧（5.0 s）16 kHz 干声闭环评分并返回推荐四参数与 8 项诊断摘要，不改 [SPEC-02](SPEC-02-pre.md) 协议、不写回 TOML/预设；前端仅在用户点击「应用推荐参数」后先写四参数再置 `manual_params = true`（不自动保存预设）；多预设继续归 [SPEC-11](SPEC-11-preset.md) 独立后续项（不阻塞主线）。
- [x] AI 找音色全栈可靠性与国内外数据源升级（[SPEC-04](SPEC-04-daemon.md)、[SPEC-06](SPEC-06-web.md)、[SPEC-13](SPEC-13-model-management.md)、[SPEC-14](SPEC-14-weight-finder.md)、[config.md](../config.md)）：导入编译期保留 `mozart-finder` 在线（仅停重型推理/音频服务、不拦截 `DAEMON_FINDER_WAKE`），新增持久化有界导入历史（`DAEMON_MODEL_IMPORT_HISTORY` `0x0131`）与保注释 `[finder]` 配置写回（`DAEMON_FINDER_CONFIG_SET` `0x0132`），修复装后 `rvc` 就绪及目标 `model_id` 校验与前端退避刷新；`max_tool_steps` 默认改为 `0`（不限制，软预算 `1..=200` 强制终结汇总轮），补齐 8 站独立国内外数据源/头像 Skill 与短超时熔断、并发只读工具、后端解耦执行（`ActiveRunManager`）与增量落盘/断点续流、后端驱动卡片确认自动续跑、工作区硬链接去重与孤儿清理、安全 Markdown 渲染以及自动恢复活跃会话。
- [x] 模型导入与找音色 Sculptor 自动装配（[SPEC-13](SPEC-13-model-management.md)、[SPEC-14](SPEC-14-weight-finder.md)）：`ModelImportSubmitRequest` 与找音色工作区/Agent 贯通可选四维 `sculptor_params`，未自带成对资产时按 `sculptor_params` 或 `meta.voice_hint`（含 `female`/`male`/`child`/`neutral`）单一来源基线写入 `sculptor.json` 并按 `--final-dir` 相对符号链接兼容共享 `sculptor.onnx`/`sculptor.engine`（零额外 GPU 编译，两者均未提供时不编造）。

### 输出模式转换研究

- [x] 编制 [daemon／pre／ASR／bridge／TTS 输出模式转移表](../MODE-TRANSITIONS.md)，区分可逆配置、需确认的资源归还、不可撤回的外部效果与需要收尾的句子。以规格原有字幕常驻要求为准，不把语言链编排并入 RVC 资源枚举。

## 讨论与记录方式

- 一次只讨论一个点，确认后再进下一个。
- 只记录边界、已确认决定、改进点和待讨论项，不搬运旧实现细节。
- 需要对照旧实现时按需查阅，不整段复制到规格或对话里。
- 改进点记在对应模块文件中，不集中堆一张大表。
- 每个细节只写在一处：跨模块信息放本文件，模块行为放模块文件，接口契约放提供方模块。

## 变更记录

只做索引：一行写日期、对象与动词，不复述方案内容；换方案的理由写在提交说明正文里。
取全文用 `git log -S <关键词>`，按日取用 `git log --grep=2026-11-12`。

- 2026-12-08：完成模型导入与找音色 Sculptor 自动装配（`ModelImportSubmitRequest.sculptor_params`、`voice_hint` 四声线基线派生、按 `--final-dir` 相对符号链接共享 `sculptor.onnx`/`sculptor.engine` 与无参数不编造不变量；SPEC-13、SPEC-14）。
- 2026-12-08：精简主控制台交互并接入头像主色动态主题（横向模式与调参分段栏、变声参数置顶、点击头像切角、校准全卡接管、头像 WCAG AA 27 项主题变量与舞台动态流光），同时补齐找音色下载衔接结果追踪、`raw_files`/失败历史上下文与 `.is-conversing` 条件雾色舞台（SPEC-06、SPEC-13、SPEC-14）。
- 2026-12-08：完成 AI 找音色全栈可靠性、国内外 8 源独立 Skill、编译期保活、导入历史（`0x0131`）、保注释 `[finder]` 配置写回（`0x0132`）与后端解耦断点续流/自动续跑升级（SPEC-04、SPEC-06、SPEC-13、SPEC-14、config）。
- 2026-12-08：同步全仓文档、配置规范、规格待办与架构图以对齐最新代码与实测状态（补齐 `[finder]`、`[process].finder_bin`、`[pre.aec]` 新键及 `SPEC-01/02/03/04/05/06/08/09/10/13/14` 更新；全局）。
- 2026-12-08：精简前端冗余 `.chip` 徽章，将全站 Toast 与告警横幅统一为无亮边高对比实心表面，去掉内嵌填充框多余边框，并将 Toast 提至 `body` 最顶层补强移动端避让与滑动关闭（SPEC-06）。
- 2026-12-07：优化前端提示体系与文案，分离系统常驻状态横幅与过程性 M3 Snackbar，并统一全站告警横幅与线形进度条（SPEC-06）。
- 2026-12-07：修复 Broadcast 防自激（新增 `[pre.aec]` 物理延时补偿、闭环延时微调与播报活跃窗残余抑制）、卸载 TTS 后进程回收释放显存，以及按发音单元估算时长与静音早停（SPEC-02、SPEC-04、SPEC-05）。
- 2026-12-07：归档双阶段端到端管线优化实测与全量验收结果（23 用例回环、6 步显存互斥与板端 4 套件 E2E；SPEC-04、SPEC-05、SPEC-09）。
- 2026-12-06：合入 M2/M3 优化：启用 `dsp`/`pre`/`asr`/`tts` 局部 `opt-level = 3` 与 `SCHED_FIFO`、SAVA 自适应底噪与 VAD 门控、中英文断句/质检修复，以及 `RVC_UNLOAD_MODEL`/`TTS_LOAD_MODEL`/`TTS_UNLOAD_MODEL` 8 GB 显存互斥（SPEC-02、SPEC-03、SPEC-04、SPEC-05、SPEC-09）。
- 2026-12-06：完成 SPEC-14 全栈实现与主机协议桩闭环验收（`mozart-finder`、`daemon` 批编译与按需监管、`ctl`、`web-adapter` 与前端「AI 找音色」页；SPEC-14）。
- 2026-12-06：定稿 AI 权重检索与原料工作区规格（基于 rig-core 的独立子进程 mozart-finder、单文件 Skill 域名策略注入、7 个正交工具、原料工作区解析整理、单次停服批编译安装与极简 AI 质感前端；SPEC-14）。
- 2026-12-06：精简前端控制台冗余小字、重复模型徽章与常驻设备/技术标签（SPEC-06）。
- 2026-12-06：前端修复手动调参开关未启用态外观，新增主页「快速切换」选角弹窗并升级角色舞台头像与名称视觉层级（SPEC-06、SPEC-13）。
- 2026-12-06：立项实时变声链路两项无损提效待办：`pre` / `dsp` 局部 `opt-level = 3` 与采播线程实时调度（SPEC-02、SPEC-09），以及 RVC 特征与塑形链 `cudaMemcpy2DAsync` GPU 驻留串联（SPEC-03）。
- 2026-12-05：实现并完成变声参数正向百分比滑块与 5 s 闭环一键试音校准本机全链验收（SPEC-03、SPEC-04、SPEC-06）。
- 2026-12-04：定稿变声参数正向百分比滑块交互与 5 s 闭环一键试音校准规格（SPEC-03、SPEC-04、SPEC-06；`RVC_CALIBRATE` `0x030A`、`DAEMON_RVC_CALIBRATE` `0x012E` 与 `rvc-in.sock` 干声直采）。
- 2026-12-04：新增模型资产管理规格（`meta/` 元数据与头像、`.pth`/`.zip` 导入转化流水线、`RVC_RELOAD_REGISTRY` 热重载、左侧模型区与线上训练演示页边界；SPEC-13、SPEC-03、SPEC-04、SPEC-06、SPEC-10、config）。
- 2026-12-02：统一实时与文件变声的塑形和备用手动调参路径（SPEC-03、SPEC-04、SPEC-06、SPEC-11）。复审后仅发布通过对拍的融合资产，并按应答状态补发实时参数。
- 2026-12-01：双后端压测与互补性对照后，ASR 默认切句后端切换为 SAVA 联合软切（SPEC-05）。
- 2026-12-01：SAVA 路径升级为声学-文本联合提前软切并补齐离线 FFI 尾字段（SPEC-05）。
- 2026-12-01：统一「推荐切」与「可切」的翻译提交口径（SPEC-05）。
- 2026-12-01：ASR 新增默认关闭的 SAVA 轮次结束后端（SPEC-05）。
- 2026-11-30：取消 SPEC 归档副本与 `[~]` 标记，本目录只写现行；查法见「历史」。
- 2026-11-30：TTS 接入纯 Rust MOSS 合成后端（`git log -S moss_dir`）。
- 2026-11-30：翻译新增暂定翻译与碎片合并，两个 S 类键入 `[bridge]`（`git log -S fragment_hold_ms`）。
- 2026-11-30：ASR 接入 Smart Turn v3 轮次结束模型（`git log -S smart_turn`）。
- 2026-11-29：TTS 引擎换型定在 MOSS-TTS-Nano（`git log -S MOSS-TTS-Nano`）。
- 2026-11-27：同层降噪模块化，新增 `[pre.dsp].backend` 与 `PRE_SET_DENOISE` 热切换（SPEC-02、SPEC-04、SPEC-06）。
- 2026-11-27：新增麦克风增益与前端「麦克风调校」，硬件混音器与软件前级增益（SPEC-02、SPEC-04、SPEC-06）。
- 2026-11-27：`pre` 启动允许缺失采集或播放设备降级待机，双侧活跃后清除启动报错（SPEC-02）。
- 2026-11-27：TTS 合成与播放双线程解耦，`PrefetchSlot` 预合成下一句（SPEC-05）。
- 2026-11-27：语言链路补纯标点与无字母数字内容处理，译文长度比上限 5.0 → 6.5（SPEC-05）。
- 2026-11-26：接入 WebRTC AEC3 在线回声消除（SPEC-02）。
- 2026-11-26：默认启动模式收敛为 `direct`，新增播报清队列命令（SPEC-04、SPEC-05、SPEC-06）。
- 2026-11-25：语言链路可扩展多翻译模型，新增 `[[bridge.models]]` 与提示词策略（SPEC-05）。
- 2026-11-25：Jetson 开机定频与 `systemd` 自启模板，部署与 e2e 适配（SPEC-09）。
- 2026-11-25：实时变声衔接自然度与降延迟优化，默认 `startup_delay_ms` 降到 340 ms（SPEC-03）。
- 2026-11-24：Web 生命周期收口到 `daemon` 监管，新增子服务组启停命令（SPEC-04、SPEC-06、SPEC-09）。
- 2026-11-24：Web 默认监听改为 `0.0.0.0:8080`（SPEC-04、SPEC-06、SPEC-09）。
- 2026-11-24：停服与文件任务边界定稿，补停服超时收尾与 `transition` 锁内校验（SPEC-04、SPEC-06、SPEC-09）。
- 2026-11-24：输出帧保持固定尺寸，显式区分有效样本与补零（SPEC-01）。
- 2026-11-24：板端 Rust 构建保持 debug（用户决定：release 编译过慢）（SPEC-09）。
- 2026-11-23：直通下发与实时 RVC 租约归还分开，统一输出模式命令（SPEC-02、SPEC-03）。
- 2026-11-22：确认复核后再翻译播报，三主模式互斥加常驻字幕（SPEC-02、SPEC-04、SPEC-05）。
- 2026-11-22：音频设备热切换 `device use`（SPEC-02、SPEC-04）。
- 2026-11-22：本机 ↔ Jetson SSH 音频桥接工具（SPEC-09）。
- 2026-11-18：播报链路四项修复：状态归属统一、TTS 发帧节拍与句内增益、pre 取帧（SPEC-02、SPEC-04、SPEC-05）。
- 2026-11-18：在线参数调整 `SetParams` 无中断生效（SPEC-03、SPEC-04、SPEC-11）。
- 2026-11-17：接入 UL-UNAS 增强进程 `enhance/`（SPEC-02）。
- 2026-11-17：输出帧扩为 3868 B，新增 `sample_rate` 与 `valid_samples`（SPEC-01）。
- 2026-11-17：实时链路原生多采样率 32k/40k/48k，播放侧固定 48 kHz（SPEC-02、SPEC-03）。
- 2026-11-17：新增 `model use` 断流切换与 `[rvc].model_id` 写回边界（SPEC-03、SPEC-04、SPEC-11）。
- 2026-11-17：`[rvc.realtime]` 四旋钮热更新与整除约束，`crossfade + sola` 锁为定值 60 ms（SPEC-03、SPEC-04）。
- 2026-11-17：实时几何单一来源扩到旋钮默认值与上限（SPEC-03）。
- 2026-11-17：新旧进程混跑不加版本协商，尺寸不符只计数并记可查询原因（SPEC-01）。
- 2026-11-17：新增板端套件 `tools/jetson-realtime-mm.sh`（SPEC-03、SPEC-11）。
- 2026-11-16：新增 SPEC-11 模型预设与 SPEC-12 文件链参数（SPEC-11、SPEC-12）。
- 2026-11-16：实时几何与资产参数单一来源入 SPEC-03（SPEC-03、SPEC-12）。
- 2026-11-16：SPEC 待办清单定为唯一事实源，FUTURE 只作暂存区（全局）。
- 2026-11-16：待重启显示扩到键级（SPEC-04）。
- 2026-11-16：定义 v1 HTTP/SSE 适配器契约（SPEC-06）。
- 2026-11-13：音频设备枚举归 daemon，CLI `device list`（SPEC-02、SPEC-04）。
- 2026-11-13：新增 `[process.env]` 段，spawn 子进程时注入（SPEC-04）。
- 2026-11-13：模型注册表 `[[models]]` 定稿，特征引擎四路径改可选（SPEC-03）。
- 2026-11-12：控制面命令覆盖字幕链路，字幕链路控制与收尾定稿（SPEC-04、SPEC-05）。
- 2026-11-12：`[pre]`、`[pre.dsp]` 配置键与 WOLA 流式合同定稿（SPEC-02）。
- 2026-11-12：pre AI 支路、rvc 六命令、daemon 接线定稿（SPEC-02、SPEC-03、SPEC-04）。
- 2026-11-12：文件链七点定稿：入队、取消、结果生命周期、状态与进度、数据面、离线推理、按任务选模型（SPEC-03、SPEC-04）。
- 2026-11-12：配置分类与写回定稿：按机制与切换成本分运行时和重启（SPEC-04）。
- 2026-11-12：播报定稿：TTS 合成后直出，不走变声（SPEC-05）。
- 2026-11-12：板端实测 60 s 长跑零掉帧、49.86 帧/s 1:1（SPEC-03）。
- 2026-11-12：路由切换淡变双向对称化（SPEC-02）。
- 2026-11-11：控制面、数据面与 socket 布局定稿（全局）。
- 2026-11-11：CLI 范式、命令面与退出码定稿（SPEC-04）。
- 2026-11-11：播报投递队列与 TTS 独立进程定稿（SPEC-05）。
- 2026-11-11：同音字纠错保留并与旧实现对拍；提前断句与灵活变速推迟（SPEC-05）。
- 2026-11-11：pre 控制面、路由切换顺序与轮询对账定稿（SPEC-02、SPEC-04）。
- 2026-11-10：建立模块化规格，旧 Python 服务用 Rust 重写（全局）。
- 2026-11-10：赛题评分标准迁入 `docs/REQUIREMENTS.md`，功能验收入 SPEC-08（SPEC-08）。
- 2026-11-10：新增开发与部署流水线规格（SPEC-09）。
