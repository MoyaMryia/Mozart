# AI 权重检索与原料工作区（Weight Finder）

状态：本机实现与协议桩端到端验收通过，待板端实测。2026-12-06 起为待办清单，记法见 [SPEC.md](SPEC.md)。最后更新：2026-12-08。

## 目的、范围与合规边界

在 Mozart 设备上提供直接面向前端的 AI 开源权重检索、原料工作区解析整理、头像配图与一键安装能力，作为 [SPEC-13](SPEC-13-model-management.md) 下游本地导入编译底座的上游入口。

- 本规格 owns：基于 `rig-core` 的独立子进程 `mozart-finder`、单文件声明式数据源 Skill 与域名策略注入、六阶段操作范式与 7 个正交 Agent 工具、四级权限模型、原料工作区解析整理、`daemon` 批编译与档位扩展契约、凭据隔离、历史会话持久化以及极简 AI 质感前端交互边界。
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

- **进程落位与通信**：`mozart-finder` 纳入 Cargo workspace，绑定 `run_dir/finder.sock`；`mozart-web-adapter` 经 `finder.sock` 代理 `/api/v1/finder/*` 请求与服务器发送事件（SSE）流，浏览器不新增暴露端口。
- **按需拉起与空闲回收**：由 `daemon` 按需拉起（前端首次访问 `/api/v1/finder/*` 或 CLI 调用时唤醒）；在无活跃对话与无活跃下载任务的状态下，空闲超过配置阈值（默认 `300 s`）后自动退出释放内存。
- **编译期内存让位与进度不断链**：一旦用户确认安装并由 `daemon` 接管进入停服编译阶段，`mozart-finder` 立即冻结新下载并可退出让出全部内存给导出与编译进程；前端直接订阅 `daemon` 既有状态 SSE 与导入取消接口，编译进度与取消控制不因 `mozart-finder` 休眠退出而中断。

## 二、单文件数据源 Skill 与域名策略注入

为避免为每个网站编写专用工具或维护脆弱的自定义 JSONPath 映射引擎，每个数据源统一收敛为单一声明式文件 `<source_id>/SKILL.md`，**严禁包含或执行任何脚本（`.py`/`.sh`/`.js`/`.wasm` 一律忽略拒绝）**。

### 文件结构与字段契约

`<source_id>/SKILL.md` 由 YAML Frontmatter（机器策略头）与 Markdown 正文（AI 检索指南，上限 `6 KB`）组成，兼容通用 Agent Skill 规范：

```yaml
---
name: huggingface
display_name: Hugging Face
asset_kinds:
  - rvc
api_hosts:
  - huggingface.co
  - hf-mirror.com
download_hosts:
  - huggingface.co
  - hf-mirror.com
  - "*.hf.co"
  - "*.huggingface.co"
token_slot: hf_token
rate_limit_rpm: 60
---
```

| 字段 | 约束 | 说明 |
| --- | --- | --- |
| `name` | `^[a-z0-9][a-z0-9-]{0,31}$` | 唯一数据源标识，与所在目录名一致 |
| `display_name` | ≤ 48 字符 | 面向用户的站点显示名称 |
| `asset_kinds` | 非空枚举数组：`rvc` / `avatar` | 区分开源语音转换（RVC）权重源与头像图源，未来可扩展其他资产类型 |
| `api_hosts` | 域名数组（支持精确主机名） | 允许 `http_read` 访问的只读接口域名，含备用镜像域 |
| `download_hosts` | 域名数组（支持前缀通配符如 `*.hf.co`） | 允许 `ws_fetch` 首跳及 `302` 重定向落地的下载与内容分发网络（CDN）域名 |
| `token_slot` | 可选字符串 | 指向独立密钥文件中的凭据槽位名（如 `hf_token`、`github_token`），严禁写入明文密钥 |
| `rate_limit_rpm` | 可选正整数 | 单源每分钟请求上限，默认 `30` |

### 域名白名单注入机制

1. **双层受管目录扫描**：`mozart-finder` 启动或触发刷新时，仅扫描两处受管目录——随固件/部署发布的只读内置 Skill 目录与设备资产扩展目录 `~/mozart-assets/finder/skills/`（后者同名可覆写或新增）。
2. **宿主编译不可变策略表**：宿主解析所有已启用 `<source_id>/SKILL.md` 的 YAML 策略头，校验 schema 合法性后在内存编译为只读 `DomainPolicy`，直接注入底层出口 HTTP 客户端中间件。
3. **权限与知识隔离**：Markdown 正文注入 LLM 上下文教 AI 构造请求、应对多镜像切换与子目录钻取；Agent 进程内没有任何写 Skill 目录的工具，无法修改或扩张 `DomainPolicy`。
4. **首版分发方式**：后期新网站主要随固件更新内置或放入用户资产目录载入，仅提供极轻量的启用/禁用开关与刷新接口，不设压缩包商店。

### 首批数据源与头像源覆盖

- **首批权重源（`asset_kinds: [rvc]`）**：
  - **Hugging Face**：覆盖主站与镜像（如 `hf-mirror.com`），支持仓库搜索、多层子目录树钻取（应对合集仓）、大文件存储（LFS）真实字节读取与 `*.hf.co` 跳转下载。
  - **ModelScope**：支持 `PUT /api/v1/dolphin/models` JSON 请求体搜索、全量文件列表检索与 `*.modelscope.cn` CDN 跳转下载，指南中明确提示筛除超大未压缩 `.index` 与过早 epoch 权重。
  - **GitHub**：支持仓库搜索、Release 附件与标签包探查，覆盖 `objects.githubusercontent.com` 与 `codeload.github.com` 跳转下载，并提示无 Token 限流场景。
- **头像来源分级（复用同一套工具与策略，不新增专用工具）**：
  1. **权重仓库与压缩包自带图片（最优先）**：查文件树或解包时直接发现并提取同源预览/封面图。
  2. **内置免密钥公开图源 Skill（`asset_kinds: [avatar]`）**：首批内置 Bangumi 公开角色接口（`api.bgm.tv` / `lain.bgm.tv`）与 Wikimedia/Wikipedia 公开百科接口（`zh.wikipedia.org` / `commons.wikimedia.org` / `upload.wikimedia.org`），可选附带 AniList 公开接口（`graphql.anilist.co` / `s4.anilist.co`），覆盖动漫游戏角色与通用词条。
  3. **本地手动上传与优雅留空**：沿用 [SPEC-13](SPEC-13-model-management.md) 随时上传/替换本地头像能力，未匹配到合适图片时留空展示无图态。

## 三、六阶段操作范式与 7 个正交 Agent 工具

### 六阶段端到端范式

```text
1. 远端探查（http_read + DomainPolicy，多镜像与跨源切换）
     ↓
2. 安全拉取（ws_fetch → 进受管原料工作区，单角色或合集包均可，不停服）
     ↓
3. 本地解析与筛选组装（ws_inspect 查包/验 v2+f0 → ws_curate 拆合集、配对 .pth/.index/头像与元数据，不停服）
     ↓
4. 委托安装（propose_action(install_models) → 一次停服确认 → daemon 唯一权威单条/顺次批编译）
     ↓
5. 闭环收尾（成功 → 热重载、引导一键切换与 5 s 试音校准；失败 → 结构化归因、建议降档重装或换源）
     ↓
6. 原料管理（原件默认保留在原料区，前端按钮与 Agent 提案双入口清理）
```

### 四级权限模型

- **1 级（只读，AI 自由调用）**：远端白名单只读查询、工作区目录/压缩包/权重安全解析、本机 Mozart 状态与已装模型查询、输出前端卡片。
- **2 级（受控工作区写）**：白名单域名下载落盘至原料工作区、工作区内选择性解包与组装标准待安装条目，全程不触碰工作区外路径、不中断实时音频服务。
- **3 级（跨边界/破坏性动作，唯一确认闸门）**：统一通过 `propose_action` 生成带自然语言影响说明与一次性 `proposal_id` 的确认卡片，**必须经用户显式点击确认才由宿主执行**。首版开放 `install_models`（单装/批装）与 `delete_staging`（清理原件）；第二批在同一闸门挂载 `service_control`（暂停/重启 Mozart 子服务）。
- **4 级（永久禁止）**：进程内不注册 Shell 执行、工作区外任意文件读写、修改 Skill 或密钥目录、修改系统网络以及访问内网地址的工具。

### 暴露给 `rig-core` 的 7 个正交工具

| 层级 | 工具名 | 核心输入 | 核心输出 | 权限与硬约束 |
| --- | --- | --- | --- | --- |
| 远端只读 | `http_read` | `method`（`GET`/`POST`/`PUT`）、`url`、可选 `headers` / `json_body` | HTTP 状态码 + 截断正文（JSON ≤ `64 KB`、纯文本 ≤ `8 KB`，包在不可信数据隔离块） | 1 级；域名须命中 `DomainPolicy.api_hosts`；禁私网 IP；按 `token_slot` 自动注头 |
| 工作区入库 | `ws_fetch` | `url`（单个或同批文件列表）、目标子目录 | 落盘相对路径、字节数、`sha256` | 2 级；首跳与每跳重定向均校验 `download_hosts` + 禁私网 IP；限 `.pth`/`.index`/`.zip`/白名单图片；单条 ≤ `512 MiB`、工作区 ≤ `2 GiB` |
| 工作区解析 | `ws_inspect` | 工作区相对路径 `path` | 自动按类型返回：① 目录文件与体积；② 压缩包内部文件树与解压总字节（只读不落盘）；③ `.pth` 探针结果（`version`/`f0`/`sample_rate`/是否兼容）或图片魔数校验结果 | 1 级；路径锁死在原料工作区内，拒绝 `..` 与符号链接；`.pth` 强制经 `tools/model/import_model.py --check-only` 低权限子进程解析 |
| 工作区整理 | `ws_curate` | 选定源路径或包内路径（1 `.pth`、可选 `≤ 1` `.index`、可选头像）+ 建议元数据（`model_id`、`display_name`、`tags`、`note`、`voice_hint`、`source`、`license`） | 标准化待安装条目 `item_id` 与预检就绪状态 | 2 级；按指定内部路径安全提取（防路径穿越与压缩包炸弹），自动避开已有重名 `model_id`，只产出符合 [SPEC-13](SPEC-13-model-management.md) 契约的干净条目 |
| 本机感知 | `mozart_status` | 可选查询范围 | 整机运行态、当前安装进度与结构化失败归因、已装模型清单、磁盘余量、原料区配额占用 | 1 级；经 `daemon.sock` 读取只读快照，不暴露密钥与本机绝对路径 |
| 前端呈现 | `present_cards` | 远端候选列表或工作区已整理条目（含来源页、协议、体积、预览图引用） | 渲染到前端主交互区的结构化卡片 | 1 级；远端下载链接须命中 `download_hosts`，服务端签发一次性 `candidate_id` 供前端「下载并导入」「先存权重库」按钮使用 |
| 唯一写闸门 | `propose_action` | `action_type`、目标参数、自然语言影响摘要 | 一次性 `proposal_id` 与确认卡片（不直接执行） | 3 级；首版支持 `install_models`（单条或批安装，带可选 `tier`）与 `delete_staging`；二期预留 `service_control` |

**宿主托管、不暴露给 LLM 的两项能力**：① 域名白名单与凭据注头中间件完全由宿主传输层强控；② 真正的停服导出、编译、原子发布与注册表热重载完全由 `daemon` 单一权威执行。

## 四、安全边界、凭据隔离与历史会话

### 网络、文件与头像安全底线

- **防服务端请求伪造（SSRF）与恶意跳转**：出口 HTTP 客户端强制使用 `https://`；初始请求与每次 `301`/`302`/`307`/`308` 重定向（上限 `5` 跳）均双重校验主机名命中对应白名单且 DNS 解析后的全部目标 IP 不属于环回（`127.0.0.0/8`、`::1`）、私网（`10/8`、`172.16/12`、`192.168/16`、`fc00::/7`）、链路本地（`169.254/16`、`fe80::/10`）及保留段。
- **防提示词注入**：所有来自外部网页、接口与 README 的内容均硬截断后包裹为不可信数据块；LLM 无任何无确认写权限，即使被注入诱导也无法突破域名白名单或绕过 `proposal_id` / `candidate_id` 人工确认。
- **下载流控与格式限制**：同一时刻最多允许 `1` 个活跃下载任务，支持取消与实时进度上报；下载过程按流式字节计数，超出 `[model_import].max_upload_bytes`（默认 `512 MiB`）立即断流并删除临时文件。
- **头像专项防线**：仅允许 `.png`/`.jpg`/`.jpeg`/`.webp` 且单张 `≤ 2 MiB`，**明确拒绝可缩放矢量图形（SVG）以防内嵌脚本风险**；落盘后校验真实文件头魔数；前端预览统一经 `mozart-web-adapter` 读取工作区本地已校验图片，不让浏览器直接外链第三方图床。

### 凭据隔离（BYOK）

- **配置与密钥分离**：非敏感配置写入 `mozart.toml` 的 `[finder]` 段（共 14 项：`enabled`、`socket`、`idle_timeout_secs`、`builtin_skills_dir`、`user_skills_dir`、`staging_dir`、`sessions_dir`、`secrets_path`、`max_staging_bytes`、`max_tool_steps`、`max_sessions`、`llm_base_url`、`llm_model`、`enabled_sources`，完整定义见 [config.md](../config.md#finder可选)）；敏感凭据（云端大模型 `api_key` 与可选站点只读 Token）独立存放在 `~/.local/state/mozart/finder-secrets.json`（由 `secrets_path` 配置），文件权限强制 `0600`（仅运行用户读写），**严禁写入 `mozart.toml`**。
- **只写不回读，绝不进上下文**：配置写入接口接受更新或清除密钥；配置查询接口永不返回明文密钥，只返回已配置状态与尾号脱敏提示（如 `sk-...8a2f`）。凭据仅在宿主发 HTTP 请求时注入请求头，绝不进入 LLM 对话上下文、日志、`GetStatus` 或 `manifest.json`。

### 历史对话落盘策略

- 对话记录（去除任何密钥与敏感头信息）落盘保存在 `~/.local/state/mozart/finder/sessions/`，采用有界保留策略（默认保留最近 `20` 个会话，超限淘汰最旧）。
- **默认不自动重载**：用户进入「AI 找音色」页面或重启进程后，默认以全新空白对话起步，不自动拉回旧上下文；用户可按需从顶角「历史」轻弹层查阅、恢复或删除历史记录。

## 五、原料工作区、编译安装衔接与生命周期闭环

### 原料工作区契约

- 位置：`~/mozart-assets/finder/staging/`，区分下载缓存与经 `ws_curate` 整理的标准化待安装条目 `~/mozart-assets/finder/staging/<item_id>/`。
- 每条整理后的条目目录自包含目标文件（1 个 `.pth` + 至多 1 个 `.index` + 可选预览头像）与原子写入的 `manifest.json`（记录 `item_id`、建议 `model_id`、`display_name`、`source_id`、`repo_id`、`page_url`、`license`、文件清单与 `sha256`、总字节数、预检状态、已安装标志、下载时间）。
- 容量防爆盘：工作区总配额由 `[finder].max_staging_bytes` 控制（默认 `2 GiB`）；资产目标盘剩余空间 `< 2 GiB` 时拒绝新下载。
- **原件保留与双入口清理**：原料成功安装转化为成品模型资产后，**默认保留原始权重在原料工作区**（便于后续换档重编或备份），同时提供前端清理按钮与 Agent `propose_action(delete_staging)` 双入口按需删除。

### 与 `daemon` 编译安装流水线的增量衔接

全部停服编译与注册表发布继续收口到 `daemon` 的 `ModelImportManager`（`daemon/src/model_import.rs`），在 [SPEC-13](SPEC-13-model-management.md) 基础上补齐 4 项增量能力：

1. **受管原料来源信任**：允许 `DAEMON_MODEL_IMPORT_SUBMIT`（`0x0128`）直接接收位于 `~/mozart-assets/finder/staging/` 内的已整理条目路径（入口严格校验规范化路径、拒绝符号链接与穿越），自动把来源站点、仓库与协议写入 `meta.source`。
2. **可选文件链编译档位（`tier`）**：扩展导入请求支持可选 `tier` 参数（合法值唯一引用 `tools/model/file_chain_tiers.json`，省略时默认 `large`）；平时对普通用户隐藏，仅在显存吃紧失败后由 AI 引导降档（如 `balanced` / `compact`）重装时使用。
3. **单次停服顺序批编译队列**：支持一次提交 `1` 个或多个已整理原料条目；用户确认停服 `1` 次后，`daemon` 停掉业务服务并按序逐个导出、编译、原子发布与追加注册表（单项失败记录原因并清其构建临时目录，不影响队列前后已成功或待编译模型），整批结束后统一按原状恢复 `1` 次业务服务。
4. **结构化结果归因与装后闭环**：
   - 失败归因分为三类结构化错误码/类别（`incompatible_weight` 权重不兼容、`resource_or_timeout` 显存不足或编译超时、`toolchain_unavailable` 工具链未就绪），供前端与 AI 用自然语言解释并给出可执行下一步（降档重装 / 换源重找 / 清理废件）。
   - 安装成功并恢复服务后，模型已热重载进 `rvc`；前端与 AI 直接衔接提供**「立即切换到此音色」**以及一键跳转体验既有 **`5 s` 闭环试音校准**（`POST /api/v1/rvc/calibrate`）。

## 六、控制面、HTTP/SSE、CLI 与前端交互契约

### HTTP 与 SSE 路由（`/api/v1/finder`，归 `mozart-web-adapter`）

沿用 [SPEC-06](SPEC-06-web.md) 的四字段 JSON 信封、同源限制与 `Cache-Control: no-store`：

| 方法与路径 | 说明 |
| --- | --- |
| `GET /finder/health` | 查询 `mozart-finder` 子进程健康状态与基础就绪信息 |
| `GET /finder/config` | 读取非敏感配置与密钥配置态/脱敏尾号（不返回明文密钥） |
| `PUT /finder/config` | 更新模型接口 `base_url`、模型名、启用源、`idle_timeout_secs`、`max_tool_steps` 与密钥（写 `0600` 凭据文件） |
| `GET /finder/sources` | 列出已加载的权重源与头像源 Skill 摘要及启用状态 |
| `POST /finder/sources/reload` | 重新扫描受管 Skill 目录并重建 `DomainPolicy` |
| `POST /finder/chat` | 发送自然语言消息，返回 SSE 流，推送 `text_delta`、`status_hint`、`cards`、`action_proposal`、`done`、`error` |
| `GET /finder/sessions` | 列出本地已落盘的历史会话摘要（不含消息全文，进入页面不自动重载） |
| `GET /finder/sessions/{id}` | 按需读取单条历史会话内容 |
| `DELETE /finder/sessions/{id}` | 删除单条历史会话 |
| `GET /finder/staging` | 查询原料工作区条目清单、预检结果、配额占用与活跃下载进度 |
| `POST /finder/staging/download` | 按服务端签发的 `candidate_id` 下载到原料工作区（可选 `auto_install` 完成后衔接安装确认） |
| `POST /finder/staging/cancel` | 取消进行中的下载任务 |
| `GET /finder/staging/{item_id}/avatar` | 流式返回工作区已校验预览头像，带 `Content-Type` |
| `POST /finder/staging/{item_id}/install` | 提交单条已整理原料走 `daemon` 安装（需带 `confirm_stop_services: true`） |
| `POST /finder/staging/install-batch` | 批量提交多条已整理原料走 `daemon` 单次停服顺次编译安装（需带 `confirm_stop_services: true`） |
| `DELETE /finder/staging/{item_id}` | 删除指定原始权重条目释放空间 |
| `POST /finder/proposals/{proposal_id}/confirm` | 用户确认执行 3 级动作提案（安装 / 清理 / 二期子服务控制） |
| `POST /finder/proposals/{proposal_id}/reject` | 拒绝或取消 3 级动作提案 |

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

- **极简结构（只要页面入口与主交互区）**：
  - 不新增顶栏导航；在 `web/src/components/ModelsWorkspace.vue` 的独立模型整页增加分页 **「AI 找音色」**。
  - **单一聚焦的主交互区**：不设常驻多栏或侧边暂存面板；页面主体完全聚焦 AI 对话流与候选音色卡片。权重库（带数量角标）、历史记录（默认不自动重载）以及接口/数据源设置收进顶角极简轻弹层，且权重查看与清理亦可通过自然语言对话直接唤起。
- **全自然语言表达，隐藏底层工程细节**：
  - 界面绝不暴露工具函数名、JSON 参数、域名白名单、内部路径、`rig-core`、`ONNX`、`trtexec` 等底层术语。
  - 检索与整理过程中的工具调用统一映射为单行自然语言播报（例如“正在公开社区检索合适音色…”、“主站偏慢，已切到备用镜像…”、“正在核对压缩包与兼容性…”），完成后自动收拢成一句简短折叠摘要。
- **AI 视觉与微动效质感**：
  - **空态声纹光晕舞台**：新会话居中呈现契合 Mozart 音频定位的柔和流光光晕或微动声纹波纹，配合 3–4 个场景化一键灵感胶囊，点选即可开搜；未填接口密钥时顶部给出一步直达的轻量配置引导。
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
- [ ] Jetson 8 GB 实机跑通端到端闭环：自然语言跨源检索（验证主站/镜像切换与 HF/ModelScope/GitHub 三源）→ 下载并自动提取或搜配头像 → 工作区拆解与免停服预检 → 确认单装与批装（验证停服让位无 OOM、进度不断链与失败降档重装）→ 热重载一键切换与 `5 s` 试音校准 → 双入口清理原始权重。（未验证项；阻塞原因：本轮在主机以协议桩完成验收，尚未部署至 Jetson 硬件；解除条件：部署 `feat/weight-finder` 至 Jetson 并使用真实 PyTorch/`trtexec` 工具链复测。）

### 7. 第二批工具扩展（子服务受控运维）
- [ ] 在既有 3 级 `propose_action` 确认闸门下挂载 `service_control` 动作类型，经 `daemon.sock` 白名单支持用户确认后暂停或重启指定 Mozart 子服务（如 `rvc`、`asr`、`bridge`、`tts`），不新开权限通道并补主机与板端回归。
