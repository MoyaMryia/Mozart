# environment：环境管理（模型资产与工具链）

状态：讨论中。最后更新：2026-12-10。待办记法见 [SPEC.md](SPEC.md)。

## 目的

把模型资产的分层、命名、生命周期，以及导出/编译工具链收进统一规范。
设备目录总览与部署、测试操作见 [SETUP.md](../SETUP.md)；本规格只定义资产分层与命名。
工具链是仓库内的 Python 脚本，直接调用，不做 CLI 封装。
解决资产散落、命名不一、编译产出无配置的问题。

## 边界

- 本规格 owns：模型资产分层与命名、模型生命周期、导出/编译工具链、资产配置。
- 运行时模型注册与加载契约归 [SPEC-03-rvc.md](SPEC-03-rvc.md)，本规格只引用。
- golden 验收门槛与记录归 [SPEC-08-verification.md](SPEC-08-verification.md)；对拍工具的实现归本规格。
- 代码构建与部署流水线归 [SPEC-09-pipeline.md](SPEC-09-pipeline.md)，不复述部署。
- 模型、音频、权重在仓外，不进仓库与流水线产物。

## 已确认决策（摘要）


- 模型存在性报错统一归推理层：daemon 不做存在预检，入队原样收模型 id，执行时 LoadModel 失败标 failed 带原因、队列继续。

## 资产分层与命名

两层分离：原料层放待处理内容，成品层放可直接推理的整套资产。

- 原料层 `~/rvc-pth/`：原始权重与下载后待本地处理的内容，按 `<id>.pth` 命名，可选配 `<id>.index`。
- 成品层 `~/mozart-assets/models/rvc/<id>/`：目录名 = 模型 id = 文件前缀，不带 `-run` 后缀。
- 成品目录契约：`config.json` + `<id>.onnx`/`.engine`（离线生成器）+ `<id>-front.*`/`<id>-decoder.*`（实时，可选）+ `<id>.index`（可选）+ `presets/default.toml`（daemon 写入，可选）+ `meta/`（展示元数据与头像，daemon 写入，可选，见 [SPEC-13](SPEC-13-model-management.md)）。加载器按 `<id>` 前缀找生成器和索引（`rvc/src/rvc/model_loader.cpp`）。可选 Sculptor 资产见 [SPEC-03](SPEC-03-rvc.md#塑形与备用手动调参)。
- 资产树默认只读；`presets/`（SPEC-11）与 `meta/`（SPEC-13）由 daemon 原子写入，`models/rvc/<id>/` 随模型导入/删除受管增删（SPEC-13），`finder/skills/` 与 `finder/staging/` 由检索服务管理（SPEC-14），以上均为受管可写例外。首次加载模型时自动创建 `presets/default.toml`。
- 引擎优先：同名 `.engine` 存在则优先于 `.onnx`。
- 共享特征引擎（HuBERT/RMVPE）放一处，各模型引用，不每份复制；`[rvc]` 全局路径显式指向共享目录（`rvc/config/rvc_config.cpp:112-116@5c302cf`）。
- 成品层资产自包含，不依赖旧仓库符号链接。

设备上现有模型以 `mozart-ctl model list --available` 为准，不在文档中维护清单。

命名统一用小写连字符（`qiqi-zh`、`de-narrator`）。

## 工具链脚本

Python 脚本，居 `tools/model/`，直接调用。导出依赖 PyTorch，不能用 Rust 重写；编译是 trtexec 包装。

- 导出 pth→onnx：`export_generator_onnx.py`、`export_generator_split_onnx.py`、`export_hubert_onnx.py`、`export_rmvpe_onnx.py`、`export_sculptor_onnx.py`、`export_moss_codec_onnx.py`。`--rvc-source` 必填，指向 RVC 源码树。
- 编译 onnx→engine：`build_dynamic_engines.py`、`build_realtime_engines.py`，trtexec 包装为 `trtexec.py`。trtexec 须在目标设备执行，引擎绑设备；路径可用 `TRTEXEC` 或 `--trtexec` 指定。
- golden 对拍：`run_reference.py`、`run_streaming_reference.py`、`verify_golden.py`、`compare_streaming_quality.py`、`gate_compare.py`。`RVC_SOURCE` 环境变量必填。
- 参数单一来源与档位：`realtime_chain_params.py` 及其自测 `test_realtime_chain_params.py` 读写 `realtime_chain_params.json`；文件链档位在 `file_chain_tiers.json`。
- 导出环境与探针：`setup-export-env.sh` 装 PyTorch ARM64 与 trtexec 依赖；`moss_probe/` 放 MOSS 流式基准脚本，不入部署路径。
- 资产路径全部参数化：RVC 源码树（`--rvc-source`/`RVC_SOURCE`）、基础特征模型（`--hubert-path`/`--rmvpe-path`）、目标权重、golden 参考均由调用方注入，脚本不写死。外部依赖清单见 [SETUP](../SETUP.md)。
- 一键导入单入口脚本 `tools/model/import_model.py`（整合安全校验、生成 `config.json` 与离线/实时导出编译，供 `daemon` 与命令行复用）契约见 [SPEC-13](SPEC-13-model-management.md)。

每模型只需编译自己的生成器（离线 1 个，实时再加 front/decoder 2 个）。特征引擎编译一次共享。

## 模型生命周期

下载 → 导出 → 编译 → 登记 → 测试。

- [ ] 下载：权重落入原料层 `~/rvc-pth/<id>.pth`。
- [ ] 导出：设备上运行导出脚本（PyTorch ARM64），产出 onnx。
- [ ] 编译：设备上运行编译脚本，产出生成器 engine。
- [ ] 登记：编辑 `[[models]]` 注册表（id、type=rvc、path），复用现有加载路径解析（`rvc/src/rvc/model_loader.cpp`）。
- [ ] 测试：`file submit --model <id>`，按需 golden 对拍（SPEC-08 验收）。
- 预设：首次加载自动创建 `presets/default.toml`；运行时调参用 `preset save` 写回该模型（SPEC-11）。

## 配置

- 加载注册表优先，入口不硬拼 `models_dir/<id>`（`rvc/control/stream_session.cpp`，提交 09e396c）。
- LoadModel 三态枚举：NotFound / Failed / Ok（`rvc/control/stream_session.h`）。
- model not found 只在推理层运行时报错：NotFound → InvalidArgument（`rvc/control/stream_session.cpp`），不做复杂回退。
- model list 可选自动过滤资产缺失的模型（滤空）：CLI `model list --available` 只列 exists=true，缺省列全部；CLI 侧过滤，不改 ListModels 协议（`ctl/src/main.rs`）。运行时请求缺失模型再报错。
- [ ] 资产根与编译产出路径：资产根由 runtime 配置 `models_dir` 给定，编译输出走脚本参数。

## 待决策

- 无。导出与编译均在 Jetson 上执行（PyTorch ARM64 JetPack 轮子 + trtexec），无跨机编排。golden 对拍工具实现归本规格，验收门槛归 SPEC-08（边界节已定）。

## 验收

- [ ] 新增一个音色：按生命周期导出、编译、登记，`model list` 可见，`file submit --model` 可转换。
- [ ] 原料层与成品层命名一致，成品目录自包含。
- [ ] 未知模型与加载失败分别回 InvalidArgument 与 InferenceFailed。