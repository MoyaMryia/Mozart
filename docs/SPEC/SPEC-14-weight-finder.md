# AI 权重检索与原料工作区（Weight Finder）

状态：已完成主机与板端全量单测及线上检索/续流实测，真实 PyTorch/trtexec 编译装机闭环待测。2026-12-06 起为待办清单，记法见 [SPEC.md](SPEC.md)。最后更新：2026-12-10。

## 目的、范围与合规边界

在 Mozart 设备上提供直接面向前端的 AI 开源权重检索、原料工作区解析整理、头像配图与一键安装能力，作为 [SPEC-13](SPEC-13-model-management.md) 下游本地导入编译底座的上游入口。

- 本规格 owns：基于 `rig-core` 的独立子进程 `mozart-finder`、单文件声明式数据源 Skill 与域名策略注入、六阶段操作范式与 8 个正交 Agent 工具、四级权限模型、后端解耦执行与断点续流、后端驱动的卡片确认续跑、原料工作区解析整理、`daemon` 批编译与档位扩展契约、凭据隔离、历史会话持久化以及极简 AI 质感前端交互边界。
- 与现有规格分工：原料层与成品层资产分层遵循 [SPEC-10](SPEC-10-env.md)；文件链编译档位引用 [SPEC-12](SPEC-12-file-chain-params.md) 的 `tools/model/file_chain_tiers.json`；本地 `.pth`/`.zip` 安全预检、ONNX 导出、TensorRT 编译、注册表热重载与停服恢复完全复用 [SPEC-13](SPEC-13-model-management.md)；对外 HTTP/SSE 通用信封与错误码映射遵循 [SPEC-06](SPEC-06-web.md)；进程监管与控制面权威遵循 [SPEC-04](SPEC-04-daemon.md)。
- 合规与中立边界：
  - 产品与内置 Skill 保持通用检索工具定位，不托管、不打包、不内置具体版权音色的下载清单或直链，不替用户绕过目标站点的登录、付费墙或反爬限制。
  - 检索用大模型默认采用用户自带密钥（BYOK，即用户自填云端 OpenAI 兼容应用程序编程接口 API）；权重与头像的来源链接、作者及开源协议须明确展示，下载与安装均需用户显式勾选来源合规与个人设备自用声明后触发，法律与版权责任归用户自行承担。
- 不在本轮范围：第三方 Skill 压缩包上传商店（后期按需扩展）；浏览器自动化抓取或任意可执行脚本插件；绕过 `daemon` 的离线编译路径。

## 领域术语

| 术语 | 定义 |
| --- | --- |
| `mozart-finder` | 基于 Rust `rig-core` 构建的独立按需子进程，负责 AI 检索编排、域名策略执行与原料工作区整理 |
| 单文件数据源 Skill | 单个 `<source_id>/SKILL.md` 文件，由 YAML 策略头与 Markdown 检索指南构成，零可执行脚本 |
| 域名策略表（`DomainPolicy`） | 宿主解析已启用 Skill 策略头后在内存中编译出的只读域名白名单与 Token 槽位映射表 |
| 原料工作区 | 位于 `~/mozart-assets/finder/staging/` 的受管目录，承接 [SPEC-10](SPEC-10-env.md) 原料层定位，保存原始下载件与已整理的待编译条目 |
| 候选令牌（`candidate_id`） | 服务端校验远端下载链接命中白名单后签发的一次性句柄，前端下载按钮仅传此令牌、不传任意 URL |
| 确认提案（`action_proposal`） | AI 发起跨边界写操作时生成的结构化待确认卡片（带一次性 `proposal_id`），须用户点击确认后才由宿主执行 |

## 一、架构与独立子进程生命周期

运行时保持纯 Rust 技术栈，不引入 Node.js 或常驻 Python Agent 框架，契合 Jetson Orin Nano Super 8 GB 统一内存约束。

```text
浏览器（Vue 控制台）
  └─ mozart-web-adapter（0.0.0.0:8080，统一对外 REST + SSE）
       ├─ /api/v1/finder/* ──→ finder.sock ──→ mozart-finder（rig-core 独立子进程）
       │                                          ├─ 出口 HTTPS（DomainPolicy + 防 SSRF）→ 云端 LLM / 权重源 / 头像源
       │                                          ├─ 原料工作区（~/mozart-assets/finder/staging/ + --check-only 预检）
       │                                          └─ daemon.sock（读整机状态 / 确认后提交安装或二期子服务命令）
       └─ 其余接口与编译进度 SSE ──→ daemon.sock ──→ mozart-daemon（唯一编译与服务监管权威）
```

- **进程落位与通信**：`mozart-finder` 纳入 Cargo workspace，绑定 `run_dir/finder.sock`；`mozart-web-adapter` 经 `finder.sock` 代理 `/api/v1/finder/*` 请求与服务器发送事件（SSE）流（透传 `Cache-Control: no-store` 且关闭缓冲），浏览器不新增暴露端口。
- **按需拉起与空闲回收**：由 `daemon` 按需拉起（前端首次访问 `/api/v1/finder/*` 或 CLI 调用时唤醒）；在无活跃对话、无活跃下载且无在途安装监听的状态下，空闲超过配置阈值（默认 `300 s`）后自动退出释放内存。
- **编译期保活与并发冻结**：用户确认安装并由 `daemon` 进入停服编译阶段时，`daemon` 仅停止重型推理与音频业务服务（`pre`、`enhance`、`rvc`、`asr`、`tts`、`bridge`、`llama-server`），保持 `mozart-finder` 与 `mozart-web-adapter` 在线且不阻塞 `DAEMON_FINDER_WAKE`（`0x012F`）；导入活跃期间 `mozart-finder` 冻结新的权重下载与并发安装提交，用户仍可继续与 AI 对话检索、查阅会话历史与安装记录；前端同时通过 `daemon` 既有状态流与导入取消接口跟踪编译进度。
- **后端解耦执行与断点续流（`ActiveRunManager`）**：Agent 对话轮次由后端独立任务持有，与单次 HTTP SSE 连接解耦；前端切换分页、返回控制台、跨端口/跨标签页访问或临时断网绝不中断后端运行。每条 SSE 事件携带递增序号 `id: <seq>`，运行过程对会话文件持续做增量检查点落盘（文本片段、状态提示、候选卡片、提案卡片、终态与错误均原子写入，绝不丢失半途结果）；客户端可通过 `GET /api/v1/finder/sessions/{id}/stream?after=<seq>`（或 `Last-Event-ID`）无缝回放漏收事件并接续实时流，仅在显式调用 `POST /api/v1/finder/sessions/{id}/cancel` 时取消后端执行并保存部分输出与 `cancelled` 状态。

## 二、单文件数据源 Skill 与域名策略注入

为避免为每个网站编写专用工具或维护脆弱的自定义 JSONPath 映射引擎，每个数据源统一收敛为单一声明式文件 `<source_id>/SKILL.md`，**严禁包含或执行任何脚本（`.py`/`.sh`/`.js`/`.wasm` 一律忽略拒绝）**。

### 文件结构与字段契约

`<source_id>/SKILL.md` 由 YAML Frontmatter（机器策略头）与 Markdown 正文（AI 检索指南，上限 `6 KB`）组成，兼容通用 Agent Skill 规范：

```yaml
---
name: huggingface
display_name: Hugging Face
priority: 20
default_enabled: true
region: domestic
asset_kinds:
  - rvc
api_hosts:
  - hf-mirror.com
  - huggingface.co
download_hosts:
  - hf-mirror.com
  - "*.hf-mirror.com"
  - huggingface.co
  - "*.huggingface.co"
  - "*.hf.co"
  - cas-bridge.xethub.hf.co
token_slot: hf_token
rate_limit_rpm: 60
---
```

| 字段 | 约束 | 说明 |
| --- | --- | --- |
| `name` | `^[a-z0-9][a-z0-9-]{0,31}$` | 唯一数据源标识，与所在目录名一致 |
| `display_name` | ≤ 48 字符 | 面向用户的站点显示名称 |
| `priority` | 可选正整数，默认 `50` | 优先级权重；数值越小越优先，按 `(priority, name)` 升序加载并注入提示词 |
| `default_enabled` | 可选布尔，默认 `true` | `enabled_sources` 未配置或为空时是否默认启用 |
| `region` | 可选枚举字符串（`domestic` / `global`） | 网络区域提示，随数据源摘要返回供前端分组展示 |
| `user_agent` | 可选字符串（如 `browser`） | 声明为 `browser` 时，宿主出口 HTTP 层对该源域名自动使用标准桌面浏览器 `User-Agent` |
| `asset_kinds` | 非空枚举数组：`rvc` / `avatar` | 区分开源语音转换（RVC）权重源与头像图源，未来可扩展其他资产类型 |
| `api_hosts` | 域名数组（支持精确主机名） | 允许 `http_read` 访问的只读接口域名，含备用镜像域 |
| `download_hosts` | 域名数组（支持前缀通配符如 `*.hf.co`） | 允许 `ws_fetch` 首跳及 `302` 重定向落地的下载与内容分发网络（CDN）域名 |
| `token_slot` | 可选字符串 | 指向独立密钥文件中的凭据槽位名（如 `hf_token`、`github_token`），严禁写入明文密钥 |
| `rate_limit_rpm` | 可选正整数 | 单源每分钟请求上限，默认 `30` |

### 域名白名单注入与短超时熔断机制

1. **双层受管目录扫描**：`mozart-finder` 启动或触发刷新时，仅扫描两处受管目录——随固件/部署发布的只读内置 Skill 目录与设备资产扩展目录 `~/mozart-assets/finder/skills/`（后者同名可覆写或新增）。
2. **宿主编译不可变策略表**：宿主按 `(priority, name)` 升序解析已启用 `<source_id>/SKILL.md` 的 YAML 策略头，校验 schema 合法性后在内存编译为只读 `DomainPolicy`（含域名白名单、凭据槽位与域名级 `user_agent` 映射），直接注入底层出口 HTTP 客户端中间件。
3. **权限与知识隔离**：Markdown 正文按「权重源」与「头像源」分组注入 LLM 上下文，教 AI 构造每站专有请求、应对多镜像切换与子目录钻取；Agent 进程内没有任何写 Skill 目录的工具，无法修改或扩张 `DomainPolicy`。
4. **短连接超时与不可达熔断**：出口 HTTP 客户端采用较短 TCP 连接超时（`5 s`），读超时与流式大文件下载超时分开设置；当目标主机出现连接超时、DNS 解析失败或连接被拒时，在内存对该主机短时熔断（`60 s`），后续命中熔断的请求立即返回可执行的 `SourceUnavailable` 提示，引导 Agent 快速切换其他可用数据源，不再浪费检索步数；所有请求与重定向均维持原有 HTTPS、白名单与防 SSRF 校验。
5. **首版分发方式**：新网站按「一站一 Skill」随固件内置或放入用户资产目录载入，仅提供轻量的启用/禁用开关与刷新接口，不设压缩包商店。

### 数据源与头像源覆盖（一站一 Skill，国内外全适配）

- **权重源（`asset_kinds: [rvc]`）**：
  - **ModelScope（`modelscope`，国内首选，`priority: 10`，`default_enabled: true`，`region: domestic`）**：使用 `PUT /api/v1/dolphin/models` JSON 请求体搜索（控制 `PageSize ≤ 6` 避免超过 `64 KB` 截断上限）、`Recursive=False` 分层目录钻取与 `*.modelscope.cn` 直接下载，指南同时覆盖中文/英文/罗马音多别名检索与筛除过大未压缩 `.index` / 过早 epoch 权重。
  - **Hugging Face（`huggingface`，`priority: 20`，`default_enabled: true`，`region: domestic` 镜像优先兼顾国际回退）**：以 `hf-mirror.com` 为主站接口、以 `huggingface.co` 为回退，指南强调使用 1–2 个短词查询避免多词 AND 匹配为空；`download_hosts` 覆盖 `hf-mirror.com`、`*.hf-mirror.com`、`huggingface.co`、`*.huggingface.co`、`*.hf.co` 及 `cas-bridge.xethub.hf.co`。
  - **GitHub（`github`，`priority: 30`，`default_enabled: true`，`region: global`）**：支持仓库搜索、Release 附件与标签包探查，覆盖 `objects.githubusercontent.com` 与 `codeload.github.com` 跳转下载，并提示匿名限流与 `github_token` 槽位。
- **人物情报与头像源分级（复用同一套工具与策略，不新增专用工具）**：
  1. **开局轻量人物确认（可与首轮权重检索并行）**：面对具体角色或人物需求，优先利用已启用的免密钥公开百科做 1–2 轮快查，提取标准中文名、外文/罗马音、别名、所属作品、配音（CV）与性别/声线特征，再用于精准检索权重源与后续填写元数据及 `sculptor_params`；远端候选卡片不强求慢等出图，若开局已顺带拿到白名单合规头像则附入候选数据以便下载时一并拉取，最终入库与安装前由 AI 接力兜底补齐。
  2. **权重仓库与压缩包自带图片（头像最优先）**：查文件树或解包时直接发现并提取同源预览/封面图。
  3. **内置免密钥公开百科与图源 Skill（`asset_kinds: [avatar]`）**：
     - **萌娘百科（`moegirl`，国内二次元/游戏/虚拟主播首选，`priority: 10`，`default_enabled: true`，`region: domestic`）**：以 `action=opensearch` 加 `action=query&prop=pageimages|extracts|categories&pithumbsize=512` 两步获取 480–512 px 方形角色图、一句话导语与作品/属性分类（禁用返回 `action-notallowed` 的 `list=search` 与 `prop=revisions`），下载域覆盖 `storage.moegirl.org.cn`、`img.moegirl.org.cn`、`commons.moegirl.org.cn`，跳过 SVG。
     - **百度百科（`baike`，国内真人/影视/历史及通用人物情报首选，`priority: 20`，`default_enabled: true`，`region: domestic`，`user_agent: browser`）**：通过 `BaikeLemmaCardApi` 一次获取 `title`、`desc`、`abstract`、结构化信息栏 `card[]`（含外文名、别名、性别、配音、登场作品）与词条主图 `image`，下载域覆盖 `bkimg.cdn.bcebos.com` 与 `*.bcebos.com`（URL 无扩展名，由宿主按 `Content-Type` 与魔数校验）。
     - **AniList（`anilist`，国际二次元人物情报与头像回退，`priority: 30`，`default_enabled: true`，`region: global`）**：使用 GraphQL 接口按英文/罗马音一次获取全名、日文原名、别名、性别、年龄、简介、关联作品名与角色图，下载域覆盖 `s4.anilist.co`。
     - **Bangumi（`bangumi`，`priority: 80`，`default_enabled: false`，`region: global`）** 与 **Wikimedia（`wikimedia`，`priority: 90`，`default_enabled: false`，`region: global`）**：默认关闭，在具备国际网络或代理环境时可在设置中按需启用，提供 Bangumi 角色 `gender`/`infobox`/简介与方图，以及 Wikipedia 摘要与 Wikimedia Commons 位图检索。
  4. **本地手动上传与优雅留空**：沿用 [SPEC-13](SPEC-13-model-management.md) 随时上传/替换本地头像能力，未匹配到合适图片时留空展示无图态。

## 三、六阶段操作范式与 8 个正交 Agent 工具

### 六阶段端到端范式

```text
1. 远端探查（http_read + DomainPolicy，多镜像与跨源切换）
     ↓
2. 安全拉取（ws_fetch → 进受管原料工作区，单角色或合集包均可，不停服）
     ↓
3. 本地解析与筛选组装（ws_inspect 查包/验 v2+f0 → ws_curate 拆合集、配对 .pth/.index/头像与元数据，ws_update_meta 按需就地微调，不停服）
     ↓
4. 委托安装（propose_action(install_models) → 一次停服确认 → daemon 唯一权威单条/顺次批编译）
     ↓
5. 闭环收尾（成功 → 热重载、引导一键切换与 5 s 试音校准；失败 → 结构化归因、建议降档重装或换源）
     ↓
6. 原料管理（原件默认保留在原料区，前端按钮与 Agent 提案双入口清理）
```

### 四级权限模型

- **1 级（只读，AI 自由调用）**：远端白名单只读查询、工作区目录/压缩包/权重安全解析、本机 Mozart 状态与已装模型/导入历史查询、输出前端卡片。
- **2 级（受控工作区写）**：白名单域名下载落盘至原料工作区、工作区内选择性解包与组装标准待安装条目、就地更新条目展示元数据与头像，全程不触碰工作区外路径、不中断实时音频服务。
- **3 级（跨边界/破坏性动作，唯一确认闸门）**：统一通过 `propose_action` 生成带自然语言影响说明与一次性 `proposal_id` 的确认卡片，**必须经用户显式点击确认才由宿主执行**。首版开放 `install_models`（单装/批装）与 `delete_staging`（清理原件）；第二批在同一闸门挂载 `service_control`（暂停/重启 Mozart 子服务）。
- **4 级（永久禁止）**：进程内不注册 Shell 执行、工作区外任意文件读写、修改 Skill 或密钥目录、修改系统网络以及访问内网地址的工具。

### 暴露给 `rig-core` 的 8 个正交工具

| 层级 | 工具名 | 核心输入 | 核心输出 | 权限与硬约束 |
| --- | --- | --- | --- | --- |
| 远端只读 | `http_read` | `method`（`GET`/`POST`/`PUT`）、`url`、可选 `headers` / `json_body`（兼容 `body` 别名及字符串化 JSON 自动解析） | HTTP 状态码 + 截断正文（JSON ≤ `64 KB`、纯文本 ≤ `8 KB`，包在不可信数据隔离块） | 1 级；显式输出合法 OpenAI 兼容 JSON Schema；域名须命中 `DomainPolicy.api_hosts`；禁私网 IP；按 `token_slot` 自动注头并按源策略自动附加浏览器 `User-Agent` |
| 工作区入库 | `ws_fetch` | `url`（单个或同批文件列表）、目标子目录 | 落盘相对路径、字节数、`sha256` | 2 级；首跳与每跳重定向均校验 `download_hosts` + 禁私网 IP；权重限 `.pth`/`.index`/`.zip`，头像按响应 `Content-Type` 与魔数校验（不再受 URL 扩展名限制）；单条 ≤ `512 MiB`、工作区 ≤ `2 GiB` |
| 工作区解析 | `ws_inspect` | 工作区相对路径 `path` | 自动按类型返回：① 目录文件与体积；② 压缩包内部文件树与解压总字节（只读不落盘）；③ `.pth` 探针结果（`version`/`f0`/`sample_rate`/是否兼容）或图片魔数校验结果 | 1 级；路径锁死在原料工作区内，拒绝 `..` 与符号链接；`.pth` 强制经 `tools/model/import_model.py --check-only` 低权限子进程解析 |
| 工作区整理 | `ws_curate` | 选定源路径或包内路径（1 `.pth`、可选 `≤ 1` `.index`、可选头像）+ 建议元数据（`model_id`、`display_name`、`tags`、`note`、`voice_hint`、`source`、`license`）+ 可选四维 `sculptor_params` | 标准化待安装条目 `item_id` 与预检就绪状态 | 2 级；按指定内部路径安全提取（防路径穿越与压缩包炸弹），优先采用硬链接或原子移动避免约 `300 MB` 文件双倍复制并在成功后清理源下载目录；校验可选 `sculptor_params` 并由 Agent 结合角色声线与 `voice_hint` 一并填写；改进 `model_id` slug 生成避免无意义回退名并自动避重 |
| 工作区元信息修改 | `ws_update_meta` | `item_id` + 可选 `display_name`、`tags`、`note`、`voice_hint`、`avatar_path`、`sculptor_params` | 更新后的条目元数据摘要 | 2 级；就地原子更新 `manifest.json`（含校验后的 `sculptor_params`）与已校验头像，不重拆权重包、不触碰工作区外路径 |
| 本机感知 | `mozart_status` | 可选查询范围 | 整机运行态、当前安装进度与结构化失败归因、最近持久化安装历史（经 `DAEMON_MODEL_IMPORT_HISTORY`）、已装模型清单、动态对账后的原料区状态（含 `downloads/` 下未整理 `raw_files` 与带 `handoff_status`/`handoff_error` 的下载进度）与磁盘余量 | 1 级；经 `daemon.sock` 读取只读快照，不暴露密钥与本机绝对路径 |
| 前端呈现 | `present_cards` | 远端候选列表或工作区已整理条目（含来源页、协议、体积、预览图引用） | 渲染到前端主交互区的结构化卡片 | 1 级；远端下载链接须命中 `download_hosts`，服务端签发并持久化绑定 `session_id` 的 `candidate_id` |
| 唯一写闸门 | `propose_action` | `action_type`、目标参数、自然语言影响摘要 | 一次性持久化 `proposal_id`（绑定 `session_id`）与确认卡片（不直接执行） | 3 级；首版支持 `install_models`（单条或批安装，带可选 `tier`）与 `delete_staging`；二期预留 `service_control` |

**宿主托管、不暴露给 LLM 的两项能力**：① 域名白名单、浏览器 UA、熔断与凭据注头中间件完全由宿主传输层强控；② 真正的停服导出、编译、原子发布与注册表热重载完全由 `daemon` 单一权威执行。

### 并发调度、步数预算与回复质量规范

- **只读工具同轮有界并发**：单轮模型响应返回多个工具调用时，只读工具（`http_read`、`ws_inspect`、`mozart_status` 等）按有界并发（如并发上限 `4`）并行执行，并严格按原 `tool_call_id` 顺序拼回结果；写工具按序串行执行。
- **默认不限步数 + 软预算终结轮**：`max_tool_steps` 默认为 `0`（不限制步数；内置重复相同工具与参数循环检测及温和提醒，并随时响应显式取消），支持配置 `0` 或 `1..=200` 软预算；达到软预算时不再发起新工具调用，改为注入提示并执行一次终结汇总/发卡轮次，确保给出清晰结论与候选卡片而不突然报错中止。
- **回复排版、具体化提示与可执行错误分类**：允许助手使用简洁、安全的 Markdown（标题、段落、加粗、行内代码、列表与 `https://` 链接）；工具调用期间发射针对具体站点与动作的去重 `status_hint`（避免连续重复文案）；错误统一归类为可操作的中文诊断提示（清晰区分模型接口鉴权/额度/超时、站点不可达、权重不兼容、磁盘配额、显存降档建议等）。

## 四、安全边界、凭据隔离与历史会话

### 网络、文件与头像安全底线

- **防服务端请求伪造（SSRF）与恶意跳转**：出口 HTTP 客户端强制使用 `https://`；初始请求与每次 `301`/`302`/`307`/`308` 重定向（上限 `5` 跳）均双重校验主机名命中对应白名单且 DNS 解析后的全部目标 IP 不属于环回（`127.0.0.0/8`、`::1`）、私网（`10/8`、`172.16/12`、`192.168/16`、`fc00::/7`）、链路本地（`169.254/16`、`fe80::/10`）及保留段。
- **防提示词注入**：所有来自外部网页、接口与 README 的内容均硬截断后包裹为不可信数据块；LLM 无任何无确认写权限，即使被注入诱导也无法突破域名白名单或绕过 `proposal_id` / `candidate_id` 人工确认。
- **下载流控与格式限制**：同一时刻最多允许 `1` 个活跃下载任务，支持取消与实时进度上报；下载过程按流式字节计数，超出 `[model_import].max_upload_bytes`（默认 `512 MiB`）立即断流并删除临时文件。
- **头像专项防线**：下载头像时不再以 URL 路径扩展名拦截无后缀图床地址（如百度百科 `bkimg.cdn.bcebos.com` 或萌娘百科缩略图），改为依据 HTTP 响应 `Content-Type` 与落盘后真实文件头魔数双重校验，仅允许 PNG / JPEG / WebP 且单张 `≤ 2 MiB`，**明确拒绝可缩放矢量图形（SVG）以防内嵌脚本风险**；前端预览统一经 `mozart-web-adapter` 读取工作区本地已校验图片，不让浏览器直接外链第三方图床。

### 凭据隔离（BYOK）与配置持久化

- **配置与密钥分离**：非敏感配置写入 `mozart.toml` 的 `[finder]` 段（共 14 项：`enabled`、`socket`、`idle_timeout_secs`、`builtin_skills_dir`、`user_skills_dir`、`staging_dir`、`sessions_dir`、`secrets_path`、`max_staging_bytes`、`max_tool_steps`、`max_sessions`、`llm_base_url`、`llm_model`、`enabled_sources`，完整定义见 [config.md](../config.md#finder可选)）；运行中更新非敏感配置时经由 `DAEMON_FINDER_CONFIG_SET`（`0x0132`）提交给 `daemon`，在 `daemon` 的 `toml_lock` 下以保留注释的方式原子写回 `mozart.toml`，避免剥离注释或与 `[[models]]` 写回竞态；敏感凭据（云端大模型 `api_key` 与可选站点只读 Token）独立存放在 `~/.local/state/mozart/finder-secrets.json`（由 `secrets_path` 配置），文件权限强制 `0600`（仅运行用户读写），**严禁写入 `mozart.toml`**。
- **只写不回读，绝不进上下文**：配置写入接口接受更新或清除密钥；配置查询接口永不返回明文密钥，只返回已配置状态与尾号脱敏提示（如 `sk-...8a2f`）。凭据仅在宿主发 HTTP 请求时注入请求头，绝不进入 LLM 对话上下文、日志、`GetStatus` 或 `manifest.json`。

### 历史会话、注册表持久化与自动恢复

- **会话增量落盘与真实历史上下文**：对话记录（去除任何密钥与敏感头信息）落盘保存在 `~/.local/state/mozart/finder/sessions/`，进程内写入经互斥串行化防并发覆盖，采用有界保留策略（默认保留最近 `20` 个会话，超限淘汰最旧）。每条助手消息持久化 `status`（`running` / `completed` / `failed` / `cancelled`）、`error`、`status_hints` 及卡片与提案的最新状态（如 `confirmed` / `rejected`），执行过程增量落盘，确保断连或异常时绝不丢失已有输出。向大模型拼装历史上下文（`build_chat_history`）时，不再静默忽略正文为空的 `failed` / `cancelled` 或遗留 `running` 助手轮次，而是注入明确的状态摘要（含脱敏失败原因），避免后续对话误判自动整理仍在运行。
- **候选与提案注册表持久化**：`CandidateRegistry` 与 `ProposalRegistry` 原子持久化至受管状态文件（权限 `0600`，有界保留如最近 `200` 条）并在启动时恢复，每条候选与提案均绑定来源 `session_id`，确保空闲回收、进程重启或打开历史会话后卡片操作与确认仍有效。
- **自动恢复活跃会话**：`GET /api/v1/finder/sessions` 返回会话摘要列表（附 `running` 标记）及 `active_session_id`（优先当前运行中会话，否则最近活跃会话）。用户切换回「AI 找音色」、刷新页面或跨端口打开时，自动恢复该活跃会话并自动挂载实时 SSE 流，不再强制空白起步；界面保留「新对话」按钮供用户显式开启全新空白对话，顶角「历史」轻弹层支持随时切换、查阅或删除历史记录。

## 五、原料工作区、编译安装衔接与生命周期闭环

### 原料工作区契约

- 位置：`~/mozart-assets/finder/staging/`，区分下载缓存 `downloads/` 与经 `ws_curate` 整理的标准化待安装条目 `~/mozart-assets/finder/staging/items/<item_id>/`。
- 每条整理后的条目目录自包含目标文件（1 个 `.pth` + 至多 1 个 `.index` + 可选预览头像）与原子写入的 `manifest.json`（记录 `item_id`、建议 `model_id`、`display_name`、`source_id`、`repo_id`、`page_url`、`license`、可选四维 `sculptor_params`、文件清单与 `sha256`、总字节数、预检状态、已安装标志、下载时间）。
- **无重复拷贝与孤儿下载清理**：`ws_curate` 优先采用硬链接或原子移动将下载件移入条目目录，避免约 `300 MB` 权重文件双倍占盘，并在整理成功后清理源 `downloads/` 子目录；删除工作区条目同步清理匹配下载缓存；`GET /api/v1/finder/staging` 上报 `orphan_download_bytes`、`import_active` 与 `active_session_id`，并提供 `POST /api/v1/finder/staging/cleanup-orphans` 清理不属于活跃下载任务的孤儿缓存目录。
- **移除过早 `installed = true` 与动态对账**：提交安装时不再提前标记 `installed = true`；仅当导入任务进入 `completed` 且经 `daemon` 核验目标 `model_id` 确实存在于已装模型清单时才置为已安装；每次查询 `GET /api/v1/finder/staging` 时对照 `daemon` 真实已装模型列表动态对账 `installed` / `installed_model_id` 并修正陈旧清单。
- 容量防爆盘：工作区总配额由 `[finder].max_staging_bytes` 控制（默认 `2 GiB`）；资产目标盘剩余空间 `< 2 GiB` 时拒绝新下载。
- **原件保留与双入口清理**：原料成功安装转化为成品模型资产后，**默认保留原始权重在原料工作区**（便于后续换档重编或备份），同时提供前端清理按钮与 Agent `propose_action(delete_staging)` 双入口按需删除。

### 后端驱动的卡片确认与自动续跑

- **统一绑定 `session_id`**：下载（`staging/download`）、安装（`staging/{item_id}/install`、`staging/install-batch`）以及提案确认/拒绝（`proposals/{proposal_id}/confirm`、`proposals/{proposal_id}/reject`）均接受可选 `session_id`（缺省时回退到持久化注册表中绑定的来源 `session_id`），并将卡片与提案状态更新原子持久化到对应会话 JSON（确认/拒绝后不再停留在 `pending`）。
- **自动触发后端 Agent 续跑（不依赖前端存活）**：
  - 提案确认执行 `delete_staging` 或任意提案被拒绝时，后端立即在 `session_id` 上启动新一轮 Agent 续跑（汇报释放空间/删除结果或响应用户取消），HTTP 响应返回 `session_id`、`continuation_started` 与 `run_id`。
  - 候选下载开启 `handoff_to_agent` 时，下载完成（成功或失败）后由后端直接发起续跑轮次（执行 `ws_inspect`、补配国内头像、`ws_curate` 并在 `auto_install` 且预检通过时自动衔接提交安装），并在 `DownloadProgress` 上报 `session_id`、`handoff_started`、`handoff_run_id`、`handoff_status`（`running` / `completed` / `failed` / `cancelled`）与脱敏 `handoff_error`；启动续跑前同步置 `running`，续跑到达终态或启动失败时同步写回最终状态与错误原因，后续无论自动还是手动经 `ws_curate` 成功整理该下载文件时同步将 `handoff_status` 置为 `completed` 并清空 `handoff_error`。
  - 安装提交后由后端监听 `daemon.model_import_status()` 直至终态（`completed` / `failed` / `cancelled`）：成功且核验目标模型存在后再标记已安装并解冻新下载，随后在 `session_id` 上自动启动续跑轮次（结合 `DAEMON_MODEL_IMPORT_HISTORY` 给出切换/试音引导或失败降档/换源建议），任意已连接前端即刻附着至 `/sessions/{id}/stream` 观看后续回复。

### 与 `daemon` 编译安装流水线的增量衔接

全部停服编译与注册表发布继续收口到 `daemon` 的 `ModelImportManager`（`daemon/src/model_import.rs`），在 [SPEC-13](SPEC-13-model-management.md) 基础上补齐 5 项增量能力：

1. **受管原料来源信任、`item_id` 与 `sculptor_params` 透传**：允许 `DAEMON_MODEL_IMPORT_SUBMIT`（`0x0128`）直接接收位于 `~/mozart-assets/finder/staging/` 内的已整理条目路径（入口严格校验规范化路径、拒绝符号链接与穿越）及可选 `item_id` 与 `sculptor_params`，自动把来源站点、仓库与协议写入 `meta.source`，并按 [SPEC-13](SPEC-13-model-management.md) 自动装配 `sculptor.json` 与共享 `sculptor.onnx`/`sculptor.engine` 相对符号链接（未显式填写 `sculptor_params` 时由 `daemon` 按 `voice_hint` 派生）。
2. **可选文件链编译档位（`tier`）**：扩展导入请求支持可选 `tier` 参数（合法值唯一引用 `tools/model/file_chain_tiers.json`，省略时默认 `large`）；平时对普通用户隐藏，仅在显存吃紧失败后由 AI 引导降档（如 `balanced` / `compact`）重装时使用。
3. **单次停服顺序批编译队列（保留 `mozart-finder` 在线）**：支持一次提交 `1` 个或多个已整理原料条目；用户确认停服 `1` 次后，`daemon` 仅停止重型推理与音频业务服务并按序逐个导出、编译、原子发布与追加注册表（单项失败记录原因并清其构建临时目录，不影响队列前后已成功或待编译模型），整批结束后统一按原状恢复 `1` 次业务服务并完成 `rvc` 就绪与目标 `model_id` 存在性核验。
4. **持久化导入历史（`DAEMON_MODEL_IMPORT_HISTORY`，`0x0131`）**：每个终态导入任务（含批编译逐项）均落盘保留最近 `50` 条记录与脱敏 `log_tail`，供 `mozart_status` 与前端「最近安装记录」跨重启查询。
5. **结构化结果归因与装后闭环**：
   - 失败归因分为三类结构化错误码/类别（`incompatible_weight` 权重不兼容、`resource_or_timeout` 显存不足或编译超时、`toolchain_unavailable` 工具链未就绪），供前端与 AI 用自然语言解释并给出可执行下一步（降档重装 / 换源重找 / 清理废件）。
   - 安装成功、服务恢复并确认 `rvc` 模型清单包含目标 `model_id` 后，前端与 AI 直接衔接提供**「立即切换到此音色」**以及一键跳转体验既有 **`5 s` 闭环试音校准**（`POST /api/v1/rvc/calibrate`）。

## 六、控制面、HTTP/SSE、CLI 与前端交互契约

### HTTP 与 SSE 路由（`/api/v1/finder`，归 `mozart-web-adapter`）

沿用 [SPEC-06](SPEC-06-web.md) 的四字段 JSON 信封、同源限制与 `Cache-Control: no-store`：

| 方法与路径 | 说明 |
| --- | --- |
| `GET /finder/health` | 查询 `mozart-finder` 子进程健康状态与基础就绪信息 |
| `GET /finder/config` | 读取非敏感配置与密钥配置态/脱敏尾号（不返回明文密钥） |
| `PUT /finder/config` | 更新 `llm_base_url`、`llm_model`、`enabled_sources`、`idle_timeout_secs`、`max_tool_steps`（`0` 或 `1..=200`；经 `DAEMON_FINDER_CONFIG_SET` 原子落盘）与密钥（写 `0600` 凭据文件） |
| `GET /finder/sources` | 列出已加载的权重源与头像源 Skill 摘要（含 `priority`、`default_enabled`、`region` 与启用态） |
| `POST /finder/sources/reload` | 重新扫描受管 Skill 目录并重建 `DomainPolicy` |
| `POST /finder/chat` | 发送自然语言消息，启动后端解耦执行并返回带 `id: <seq>` 的 SSE 流，推送 `text_delta`、`status_hint`、`cards`、`action_proposal`、`done`、`error` |
| `GET /finder/sessions` | 列出本地已落盘的历史会话摘要（含 `running` 标记）与当前推荐自动恢复的 `active_session_id` |
| `GET /finder/sessions/{id}` | 按需读取单条历史会话详情（含 `running`、`active_run_id`、`last_event_seq` 及消息状态/卡片/提案持久化状态） |
| `GET /finder/sessions/{id}/stream` | 按 `?after=<seq>` 或 `Last-Event-ID` 回放漏收事件并接续指定会话的实时 SSE 流（无活跃任务时返回终态 `done` 并正常关闭） |
| `POST /finder/sessions/{id}/cancel` | 显式取消指定会话后端正在执行的 Agent 任务并落盘部分输出与 `cancelled` 状态 |
| `DELETE /finder/sessions/{id}` | 删除单条历史会话 |
| `GET /finder/staging` | 查询动态对账后的原料工作区条目清单、预检结果、配额占用、`orphan_download_bytes`、`import_active`、`active_session_id` 与活跃下载进度 |
| `POST /finder/staging/download` | 按服务端签发的 `candidate_id`（可附 `session_id`）下载到原料工作区（支持 `handoff_to_agent` / `auto_install` 由后端完成后自动续跑） |
| `POST /finder/staging/cancel` | 取消进行中的下载任务 |
| `POST /finder/staging/cleanup-orphans` | 清理不属于活跃下载任务的孤儿 `downloads/` 缓存目录，返回 `freed_bytes` 与 `removed_dirs` |
| `GET /finder/staging/{item_id}/avatar` | 流式返回工作区已校验预览头像，带 `Content-Type` |
| `POST /finder/staging/{item_id}/install` | 提交单条已整理原料走 `daemon` 安装（需带 `confirm_stop_services: true`，可附 `session_id` 衔接后端监听与续跑） |
| `POST /finder/staging/install-batch` | 批量提交多条已整理原料走 `daemon` 单次停服顺次编译安装（需带 `confirm_stop_services: true`，可附 `session_id`） |
| `DELETE /finder/staging/{item_id}` | 删除指定原始权重条目并清理关联下载缓存 |
| `POST /finder/proposals/{proposal_id}/confirm` | 用户确认执行 3 级动作提案（可附 `session_id`），持久化状态并触发后端 Agent 续跑（返回 `session_id`、`continuation_started`、`run_id`） |
| `POST /finder/proposals/{proposal_id}/reject` | 拒绝或取消 3 级动作提案（可附 `session_id`），持久化状态并触发后端 Agent 续跑 |

### CLI 快速调用（`mozart-ctl`）

沿用 [SPEC-04](SPEC-04-daemon.md) 瘦客户端、`--json` 与退出码契约，便于无网页环境联调与实测：

```bash
mozart-ctl finder status
mozart-ctl finder sources list
mozart-ctl finder sources reload
mozart-ctl finder ask "<自然语言检索需求>" [--session-id <id>]
mozart-ctl finder staging list
mozart-ctl finder staging install <item_id>... [--tier <compact|balanced|large|max>] [--yes]
mozart-ctl finder staging remove <item_id> [--yes]
```

### 前端交互与 AI 质感视觉边界

- **极简结构与无断连会话生命周期**：
  - 不新增顶栏导航；在 `web/src/components/ModelsWorkspace.vue` 的独立模型整页增加分页 **「AI 找音色」**。
  - **单一聚焦的主交互区**：不设常驻多栏或侧边暂存面板；页面主体完全聚焦 AI 对话流与候选音色卡片。权重库（带数量角标、孤儿下载缓存清理入口与最近安装记录）、历史记录（标注 `进行中` 活跃会话）以及接口/数据源设置（含 `max_tool_steps` 默认不限制及国内外分组开关）收进顶角极简轻弹层，且权重查看与清理亦可通过自然语言对话直接唤起。
  - **自动恢复活跃会话与切页不中断**：找音色状态与 SSE 订阅提升至组件生命周期之外；切换分页、返回控制台或跨端口访问绝不中断后端运行并自动重挂实时流；切换回「AI 找音色」时自动恢复进行中或最近活跃会话，同时保留「新对话」按钮供用户显式开启空白会话；点击「停止」才显式调用 `/sessions/{id}/cancel`。
  - **编译期对话不断线**：模型导入编译期间保持对话输入、历史与设置完全可用，仅禁用发起新下载与并发安装提交，并给出温和提示。
- **全自然语言表达与安全 Markdown**：
  - 界面绝不暴露工具函数名、JSON 参数、域名白名单、内部路径、`rig-core`、`ONNX`、`trtexec` 等底层术语。
  - 助手回复支持简洁、无脚本注入风险的安全 Markdown 渲染（严格转义 HTML，仅开放常规文本格式、列表与安全 `https://` 链接）。
  - 检索与整理过程中的工具调用统一映射为具体且去重的单行自然语言播报（例如“正在 ModelScope 搜索目标角色…”、“正在萌娘百科匹配角色头像…”、“正在核对压缩包与兼容性…”），完成后自动收拢成一句简短折叠摘要。
- **AI 视觉、条件动态雾色与失败可见性**：
  - **条件动态雾色背景（`.is-conversing`）**：主舞台在闲置、空态及回复结束后保持干净纯色表面，仅在 AI 活跃思考、流式回复或下载后自动检查整理期间（`.is-conversing`）平滑淡入柔和多层动态雾色背景（随亮/暗主题与当前头像动态主色自适应）；空态居中呈现柔和微动声纹波纹与 3–4 个一键灵感胶囊，未填接口密钥时顶部给出一步直达配置引导。
  - **下载后整理进度、失败重试与内联报错**：下载完成后当 `handoff_status === "running"`，底部停靠栏展示「正在检查兼容性并整理」不定进度条；当自动衔接进入 `failed` / `cancelled` 且存在未整理原件时，停靠栏展示脱敏错误说明与一键「重新检查并整理」按钮直接触发 Agent 补查整理；对话流中失败的助手轮次即使正文为空亦内联渲染紧凑错误提示条，避免失败隐形。
  - **检索脉动状态条**：AI 思考、切镜像与核验期间采用细腻的微光呼吸流动条展示自然语言进度，完成后平滑折叠收起。
  - **高质感候选与安装卡片**：采用磨砂层次与微光描边（悬停轻抬升），清晰呈现预览头像、名称、简介、来源外链、协议徽章与体积；提供带微光渐变的「下载并安装」主按钮与「先存权重库」次按钮，点击后弹出简洁的来源自用与停服确认框；下载与编译阶段在卡片内嵌平滑流动进度光带，直接衔接 `daemon` 编译进度与装后一键切换/校准引导。
  - **性能与可访问性约束**：全部动效使用纯 CSS GPU 合成属性（`transform`、`opacity`、渐变位移），不引入重型 WebGL/Canvas 渲染库；严格适配现有亮/暗双主题，并在系统开启 `prefers-reduced-motion` 时自动降级为静态高亮。

## 七、分阶段实现与验收待办

### 1. 核心配置、域名策略与单文件 Skill 引擎（`core` / `finder`）
- [x] 在 `core/src/config.rs` 与 `core/include/mozart/ctl.h` 补充 `[finder]` 非敏感配置解析、批编译与可选 `tier` 控制面契约。（`core/src/config.rs`、`core/include/mozart/ctl.h`、`core/src/ctl.rs`、`core/src/ctl/schema.rs`、`tests/test_control_contract.cpp`）
- [x] 在 `docs/config.md` 补充 `[finder]` 配置段说明。
- [x] 实现受管 Skill 扫描器与不可变 `DomainPolicy` 编译器（仅解析 YAML Frontmatter，拒绝任意脚本，支持多镜像与通配符 CDN 下载域），内置首批 3 个权重源 Skill（Hugging Face、ModelScope、GitHub）与首批头像源 Skill（Bangumi 优先 `images.grid` 方形人脸裁切、Wikimedia、AniList），补主机单元测试。（`finder/src/skills.rs`、`finder/tests/skills_and_policy.rs`）

### 2. `rig-core` 独立子进程与 7 个正交工具（`mozart-finder`）
- [x] 新建 Rust crate `mozart-finder`，基于 `rig-core` 实现 OpenAI 兼容流式工具循环、`finder.sock` 服务与空闲超时自动退出。（`finder/src/agent.rs`、`finder/src/server.rs`、`finder/src/main.rs`）
- [x] 实现强安全出口传输层（HTTPS 强制、每跳重定向白名单 + DNS 禁内网 IP 防 SSRF、自动注入 `0600` 凭据、响应截断与不可信数据隔离块）与 7 个正交工具（`http_read`、`ws_fetch`、`ws_inspect`、`ws_curate`、`mozart_status`、`present_cards`、`propose_action`）。（`finder/src/net.rs`、`finder/src/secrets.rs`、`finder/src/agent.rs`）
- [x] 实现原料工作区管理（配额控制、单并发可取消下载、压缩包只读防炸弹列树与按路径提取、复用 `tools/model/import_model.py --check-only` 预检、头像魔数校验与拒收 SVG）及有界会话落盘（默认不重载），补完整主机单测（含 SSRF、越权域名、合集拆解、坏包与 SVG 拒载用例）。（`finder/src/workspace.rs`、`finder/src/sessions.rs`、`finder/tests/workspace.rs`、`finder/tests/net_and_secrets.rs`、`finder/tests/http_and_agent.rs`）

### 3. `daemon` 协同、批编译扩展与 CLI（`daemon` / `ctl`）
- [x] 在 `daemon` 接入 `mozart-finder` 按需拉起与编译期让位协调；扩展 `daemon/src/model_import.rs` 信任原料工作区路径、支持可选 `tier` 档位、单次停服顺序批编译队列与结构化三类失败归因，补桩脚本集成测试。（`daemon/src/finder.rs`、`daemon/src/model_import.rs`、`daemon/src/server.rs`、`daemon/tests/finder_and_batch.rs`）
- [x] 在 `mozart-ctl` 补齐 `finder` 子命令集（`status` / `sources` / `ask` / `staging`），补主机 CLI 测试。（`ctl/src/finder.rs`、`ctl/src/main.rs`、`ctl/tests/cli.rs`）

### 4. HTTP/SSE 适配与凭据隔离（`web-adapter`）
- [x] 在 `web-adapter` 新增 `/api/v1/finder/*` 代理路由、SSE 流式转发、工作区预览头像流式读取与 `0600` 密钥只写不回读校验，确保密钥不进日志与 `GetStatus`，补适配器集成测试。（`web-adapter/src/finder_proxy.rs`、`web-adapter/src/routes.rs`、`web-adapter/src/rpc.rs`、`web-adapter/tests/finder.rs`）

### 5. 前端「AI 找音色」入口与极简 AI 质感主交互区（`web`）
- [x] 在 `web/src/components/ModelsWorkspace.vue` 新增「AI 找音色」分页，落地极简聚焦主交互区、空态声纹光晕舞台与灵感胶囊、自然语言折叠态检索脉动条、高质感候选与安装卡片（内嵌下载与编译光带及装后切换/校准引导），以及顶角轻弹层（权重库、历史、设置），确保亮/暗双主题与 `prefers-reduced-motion` 兼容，补前端单测与实时浏览器校验。（`web/src/components/WeightFinderTab.vue`、`web/src/components/ModelsWorkspace.vue`、`web/src/components/ActiveModelCard.vue`、`web/src/api.ts`、`web/src/contracts.ts`、`web/src/models.ts`、`web/src/styles.css`、`web/tests/api.test.ts`、`web/tests/console.test.ts`）

### 6. 本机与 Jetson 板端实机验收
- [x] 主机端通过 `tools/ci-local.sh` 全阶段检查，完成越权域名拦截、私网 SSRF 拦截、提示词注入不触发无确认写动作、合集包拆解预检、密钥脱敏、搜不到/同名误判拒凑数以及本地协议桩完整检索-下载-配头像-安装-切换闭环验证。
- [ ] Jetson 8 GB 实机跑通完整下载编译装机闭环：自然语言跨源检索与头像配图（已实测通过）→ 下载、工作区拆解与免停服预检 → 确认单装与批装（实机验证真实 PyTorch/`trtexec` 编译无 OOM、期间 `mozart-finder` 保活、装后 `rvc` 就绪校验与失败降档重装）→ 热重载一键切换与 `5 s` 试音校准 → 双入口清理原始权重。（未验证项；阻塞原因：本次板端部署已完成配置写回、8 源加载、ModelScope/HF-Mirror/萌娘百科/百度百科在线检索、SSE 断连续流、取消、提案拒绝自动续跑与工作区对账实测，且编译期保活与装后 `rvc` 核验已由板端 `daemon` 集成测试覆盖，为不改动线上已有用户模型未触发真实 GPU 编译；解除条件：在板端使用独立测试模型 ID 跑通真实 PyTorch/`trtexec` 导出编译、一键切换、`5 s` 试音校准与清理闭环。）

### 7. 第二批工具扩展（子服务受控运维）
- [ ] 在既有 3 级 `propose_action` 确认闸门下挂载 `service_control` 动作类型，经 `daemon.sock` 白名单支持用户确认后暂停或重启指定 Mozart 子服务（如 `rvc`、`asr`、`bridge`、`tts`），不新开权限通道并补主机与板端回归。

### 8. 全栈可靠性、国内外源适配与解耦重连升级
- [x] 步数预算、并发只读工具与 `http_read` Schema 修复：`max_tool_steps` 默认改为 `0`（不限制，配置范围 `0` 或 `1..=200` 软预算，达上限强制终结汇总/发卡轮）；修复 `http_read` 请求体 OpenAI 兼容 JSON Schema 并支持 `json_body`/`body` 别名与字符串化 JSON；同轮只读工具调用有界并发执行；开放安全 Markdown 回复、具体去重 `status_hint` 与可执行错误分类。（`core/src/config.rs`、`finder/src/agent.rs`、`finder/tests/http_and_agent.rs`）
- [x] 一站一 Skill 国内外全适配与短超时熔断：在 `finder/src/skills.rs` 扩展 `priority`、`default_enabled`、`region` 与 `user_agent`（`browser`），在 `finder/src/net.rs` 接入浏览器 UA 映射、`5 s` 短连接超时与主机不可达短时熔断；完善 8 个站点独立 Skill（权重源 `modelscope`、`huggingface` 含 `hf-mirror.com` 主域及 `*.hf-mirror.com`/`cas-bridge.xethub.hf.co` 下载域、`github`；头像源 `moegirl`、`baike`、`anilist` 及默认关闭的 `bangumi`/`wikimedia`）并补单测。（`finder/src/skills.rs`、`finder/src/net.rs`、`finder/skills/{modelscope,huggingface,github,moegirl,baike,anilist,bangumi,wikimedia}/SKILL.md`、`finder/tests/skills_and_policy.rs`）
- [x] 后端解耦执行、增量检查点、断点续流与注册表持久化：在 `finder/src/server.rs` 与 `finder/src/sessions.rs` 落地 `ActiveRunManager`、会话增量原子落盘、持久化 `CandidateRegistry`/`ProposalRegistry`（绑定 `session_id`）、`GET /api/v1/finder/sessions/{id}/stream`（`?after=<seq>` 与 `Last-Event-ID`）与 `POST /api/v1/finder/sessions/{id}/cancel`，并在 `web-adapter/src/finder_proxy.rs` 保证零缓冲透传。（`finder/src/{server,sessions}.rs`、`finder/tests/http_and_agent.rs`、`web-adapter/src/finder_proxy.rs`、`web-adapter/tests/finder.rs`）
- [x] 后端驱动卡片确认续跑、工作区去重与 `ws_update_meta`：下载/安装/提案确认与拒绝绑定 `session_id`、持久化卡片/提案状态并在终态自动触发后端 Agent 续跑；移除安装提交时过早 `installed = true` 并对账 `daemon` 真实已装模型；新增 `ws_update_meta` 工具；头像下载改以 `Content-Type` + 魔数校验（放行无扩展名图床）；整理优先硬链接/移动替代大文件复制并新增 `POST /api/v1/finder/staging/cleanup-orphans`；改进 `model_id` slug 生成；非敏感 `[finder]` 配置改经 `DAEMON_FINDER_CONFIG_SET`（`0x0132`）落盘。（`finder/src/{agent,server,workspace,daemon_client}.rs`、`finder/tests/http_and_agent.rs`）
- [x] 前端无断连状态提升、自动恢复活跃会话与体验升级：将找音色状态与 SSE 订阅抽离出组件生命周期，切换分页/视图/端口不中断后端运行并自动恢复活跃会话与重挂实时流（保留「新对话」）；编译期间保持对话、历史与设置可用；支持安全 Markdown 渲染、`max_tool_steps` 与国内外数据源设置、孤儿下载缓存清理及最近安装记录展示，补单测与构建验证。（`web/src/{api,contracts,models,useConsole,useFinder,markdown}.ts`、`web/src/components/{ModelsWorkspace,WeightFinderTab}.vue`、`web/tests/{api,console,finder,markdown}.test.ts`）
- [x] 下载后自动衔接结果追踪、真实状态上下文与条件雾色舞台：`DownloadProgress` 新增 `handoff_status` / `handoff_error` 并与 `ws_curate` 成功整理状态联动；`mozart_status` 暴露 `downloads/` 下未整理 `raw_files` 与衔接状态；`build_chat_history` 对空正文 `failed`/`cancelled`/遗留 `running` 助手轮次注入明确状态摘要；前端主舞台仅在活跃对话/整理中（`.is-conversing`）淡入动态雾色背景，底部停靠栏展示整理进度与衔接失败一键「重新检查并整理」入口，且失败助手轮次内联渲染紧凑错误提示。（`finder/src/{workspace,server,agent}.rs`、`finder/tests/http_and_agent.rs`、`web/src/{contracts,useFinder}.ts`、`web/src/components/WeightFinderTab.vue`、`web/src/styles.css`、`web/tests/{finder,console}.test.ts`）

### 9. Sculptor 自动装配与韵律参数贯通
- [x] `StagingManifest`、`ws_curate` 与 `ws_update_meta` 接受并校验可选四维 `sculptor_params`（`gender` / `target_f0` / `target_f0_std` / `softness`）；系统提示词引导 Agent 整理音色时按角色声线填写 `voice_hint` 与 `sculptor_params`，并在安装提交时透传至 `daemon` 的 `ModelImportSubmitRequest.sculptor_params`，补全主机单测。（`finder/src/{workspace,agent,server}.rs`、`finder/tests/http_and_agent.rs`）

### 10. 人物情报前置检索与安装前元数据/头像收口
- [x] 升级 5 个免密钥百科 `SKILL.md` 为「人物情报与头像源」（`baike` 提取 `desc`/`abstract`/`card[]` 外文名、别名、性别与配音；`moegirl` 升级为 `pageimages|extracts|categories` 并禁 `revisions`；`anilist` 扩展 GraphQL 取原名/别名/性别/作品/简介；`bangumi` 补齐 `gender`/`infobox` 别名与简介字段，`wikimedia` 补齐 `description`/`extract` 摘要字段），优化 `skills.rs` 按已启用源动态生成的分组引导、`agent.rs` 系统提示词与 `status_hint` 及 `server.rs` 下载后接力整理提示词，实现「开局轻量查人物/并行搜权重 → 候选卡不阻塞出图 → 下载整理与安装前自动补齐头像、元数据与 `sculptor_params`」，补全主机单测。（`finder/skills/{baike,moegirl,anilist,bangumi,wikimedia}/SKILL.md`、`finder/src/{skills,agent,server}.rs`、`finder/tests/{skills_and_policy,http_and_agent}.rs`）
