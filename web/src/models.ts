import type { ModelEntry, ModelImportFailureClass, ModelImportStage, ModelImportState, VoiceHint } from './contracts';

// 与 core/src/model_meta.rs 保持一致的单一前端常量源；组件仅引用此处定义，不重复写死。
export const MODEL_ID_MAX_LEN = 64;
export const MODEL_ID_REGEX = /^[a-z0-9][a-z0-9-]{0,63}$/;
export const MODEL_DISPLAY_NAME_MAX_CHARS = 64;
export const MODEL_TAGS_MAX_COUNT = 8;
export const MODEL_TAG_MAX_CHARS = 24;
export const MODEL_NOTE_MAX_CHARS = 200;
export const MODEL_SOURCE_MAX_CHARS = 120;
export const MODEL_AVATAR_MAX_BYTES = 2 * 1024 * 1024;
export const MODEL_AVATAR_ALLOWED_MIMES = ['image/png', 'image/jpeg', 'image/webp'] as const;
export const MODEL_AVATAR_ACCEPT = '.png,.jpg,.jpeg,.webp,image/png,image/jpeg,image/webp';
export const MODEL_PACKAGE_ACCEPT = '.pth,.zip';
export const MODEL_INDEX_ACCEPT = '.index';

// 与 core/src/config.rs（FinderConfig::max_tool_steps）保持一致的单一常量源。
export const FINDER_MAX_TOOL_STEPS_MIN = 0;
export const FINDER_MAX_TOOL_STEPS_MAX = 200;
export const FINDER_MAX_TOOL_STEPS_PRESETS: ReadonlyArray<{ value: number; label: string }> = [
  { value: 0, label: '不限制' },
  { value: 32, label: '32 步' },
  { value: 64, label: '64 步' },
];

export function formatBytes(bytes: number): string {
  if (!Number.isFinite(bytes) || bytes < 0) return '0 B';
  if (bytes < 1024) return `${Math.round(bytes)} B`;
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KB`;
  if (bytes < 1024 * 1024 * 1024) {
    const mib = bytes / (1024 * 1024);
    return Number.isInteger(mib) ? `${mib} MiB` : `${mib.toFixed(1)} MB`;
  }
  return `${(bytes / (1024 * 1024 * 1024)).toFixed(2)} GB`;
}

export const MODEL_AVATAR_MAX_LABEL = formatBytes(MODEL_AVATAR_MAX_BYTES);

const VOICE_HINT_LABELS: Record<VoiceHint, string> = {
  female: '女声',
  male: '男声',
  child: '童声',
  neutral: '中性',
};

export const VOICE_HINT_OPTIONS: ReadonlyArray<{ value: VoiceHint; label: string }> = [
  { value: 'female', label: VOICE_HINT_LABELS.female },
  { value: 'male', label: VOICE_HINT_LABELS.male },
  { value: 'child', label: VOICE_HINT_LABELS.child },
  { value: 'neutral', label: VOICE_HINT_LABELS.neutral },
];

export const MODEL_IMPORT_STAGE_LABELS: Record<ModelImportStage, string> = {
  preflight: '正在检查模型文件',
  stopping_services: '正在暂停音频与语音服务',
  exporting: '正在解析模型结构',
  compiling_realtime: '正在优化实时变声适配',
  compiling_file: '正在优化离线文件适配',
  publishing: '正在载入角色并登记',
  restoring_services: '正在恢复音频与语音服务',
};

export function activeImportStageLabel(stage?: ModelImportStage | null): string {
  return (stage && stage in MODEL_IMPORT_STAGE_LABELS)
    ? MODEL_IMPORT_STAGE_LABELS[stage]
    : '正在处理模型导入';
}

export function importHistoryStateLabel(state: ModelImportState): string {
  if (state === 'completed') return '成功';
  if (state === 'failed') return '失败';
  if (state === 'cancelled') return '已取消';
  if (state === 'cancelling') return '取消中';
  if (state === 'running') return '进行中';
  return '空闲';
}

export function formatImportTimestamp(unixMs?: number | null): string {
  if (typeof unixMs !== 'number' || !Number.isFinite(unixMs) || unixMs <= 0) return '';
  const d = new Date(unixMs);
  if (Number.isNaN(d.getTime())) return '';
  const month = String(d.getMonth() + 1).padStart(2, '0');
  const day = String(d.getDate()).padStart(2, '0');
  const hour = String(d.getHours()).padStart(2, '0');
  const minute = String(d.getMinutes()).padStart(2, '0');
  return `${month}-${day} ${hour}:${minute}`;
}

export const MODEL_IMPORT_UNAVAILABLE_MESSAGE = '当前设备未启用本地模型导入功能，请检查设备配置后重试';

export const MODEL_IMPORT_FAILURE_CLASS_GUIDANCE: Record<
  ModelImportFailureClass,
  { title: string; advice: string; canLowerTier: boolean }
> = {
  incompatible_weight: {
    title: '权重格式不兼容',
    advice: '该权重不符合本机支持的音色格式，建议更换其他来源或删除此原料文件。',
    canLowerTier: false,
  },
  resource_or_timeout: {
    title: '设备内存紧张或适配超时',
    advice: '可尝试切到轻量档位重新安装，或稍后重试。',
    canLowerTier: true,
  },
  toolchain_unavailable: {
    title: '本机适配环境尚未就绪',
    advice: '请检查设备模型适配配置后重试。',
    canLowerTier: false,
  },
};

// 拦截底层编译工具链词（含下划线复合词如 python_bin / rvc_venv / onnxruntime）与本机绝对路径，
// 防止从任意诊断字符串透出到界面。
const TOOLCHAIN_SENSITIVE_RE = /(?:python|venv|virtualenv|conda|onnx|trtexec|tensorrt|rvc_source|import_model|models_dir|pytorch|torch|cuda|pickle|\.py\b)/i;
const FINDER_SENSITIVE_RE = /(?:rig[-_]?core|http_read|ws_fetch|ws_inspect|ws_curate|ws_update_meta|ws_list|mozart_status|present_cards|propose_action|domain_?policy|api_hosts|download_hosts|token_slot|skill\.md|finder\.sock|daemon\.sock|finder-secrets|mozart-finder|mozart-daemon|reqwest|hyper|axum|serde|seqpacket|ssrf|jsonpath|traceback|stacktrace|\bstdout\b|\bstderr\b|\berrno\b)/i;
const LOCAL_PATH_RE = /(?:~\/|(?<![a-z0-9:/])\/(?:home|root|usr|opt|var|tmp|etc|mnt|srv|data|media|run|lib|bin|sbin|proc|sys)\/|[A-Za-z]:\\)/i;
const SOURCE_HOST_RE = /(?:modelscope|hf-mirror|huggingface|github|moegirl|baike\.baidu|anilist|bangumi|bgm\.tv|wikimedia|wikipedia)/i;

const IMPORT_GENERIC_FALLBACK = '模型适配处理未能完成，请确认文件完整且受支持后重试。';

export function sanitizeImportError(raw?: string | null): string {
  const text = raw?.trim() ?? '';
  if (!text) return '';

  // 精确映射 daemon/src/model_import.rs 与 tools/model/import_model.py 的真实业务报错文案。
  if (/unsupported RVC version|Mozart requires 'v2'/i.test(text)) {
    return '仅支持 RVC v2 版本的角色权重文件，请确认模型版本后重试。';
  }
  if (/F0-enabled RVC checkpoint|\bf0=1\b/i.test(text)) {
    return '仅支持带音高特征（f0）的角色权重文件，请确认模型配置后重试。';
  }
  if (/unsupported sampling_rate|invalid checkpoint sampling_rate/i.test(text)) {
    return '不支持该模型文件的采样率格式，请确认模型版本后重试。';
  }
  if (/archive contains (?:no|\d+) \.pth/i.test(text)) {
    return '请确保上传内容恰好包含一个 .pth 权重文件。';
  }
  if (/archive contains \d+ \.index/i.test(text)) {
    return '压缩包内最多只能包含一个 .index 索引文件。';
  }
  if (/sculptor\.(?:onnx|json)/i.test(text)) {
    return '模型包中的自动塑形附件格式不合法，请检查后重试。';
  }
  if (/already exists|已存在|重名/i.test(text) && /model|模型|标识/i.test(text)) {
    return '该模型标识已存在，请更换模型标识或先删除同名空闲模型。';
  }
  if (/insufficient free disk space|空间不足/i.test(text)) {
    return '设备剩余存储空间不足，请清理空间后重试。';
  }
  if (/total upload size exceeds limit|zip extracted size exceeds limit|zip file count exceeds limit|PayloadTooLarge|超过上传上限/i.test(text)) {
    return '上传或解压后的模型文件超出设备允许的体积或数量上限。';
  }
  if (/zip entry (?:escapes target directory|uses absolute path|uses drive prefix|contains NUL byte)|zip contains (?:symbolic link|unsupported entry type)|符号链接|路径穿越/i.test(text)) {
    return '模型压缩包内容不符合安全校验要求，请检查后重试。';
  }
  if (TOOLCHAIN_SENSITIVE_RE.test(text) || LOCAL_PATH_RE.test(text)) {
    return IMPORT_GENERIC_FALLBACK;
  }
  return text;
}

export function sanitizeFinderError(raw?: string | null, code?: string | null): string {
  const text = raw?.trim() ?? '';
  const errCode = code?.trim() ?? '';
  if (!text && !errCode) return '';

  if (errCode === 'Unsupported' || /weight finder service is disabled|Unsupported.*finder|finder.*disabled|未启用/i.test(text)) {
    return '当前设备未启用 AI 找音色功能，请检查设备配置后开启。';
  }
  if (errCode === 'Busy' || /model import is in progress|import.*in progress|正在编译安装/i.test(text)) {
    return '当前有模型正在编译安装，暂不可发起新下载或并发安装，仍可继续对话检索。';
  }
  if (/insufficient_quota|exceeded.*current quota|billing|balance|\b402\b|余额不足|额度不足/i.test(text)) {
    return '云端大模型接口额度不足或已欠费，请检查账号余额或在「设置」中切换接口。';
  }
  if (/api.?key.*(?:missing|not configured|empty|invalid|required)|invalid.*api.?key|unauthorized|\b401\b|incorrect api key|密钥.*(?:未配置|无效|缺失)|鉴权失败/i.test(text)) {
    return '大模型接口鉴权失败或密钥未配置，请检查右上角「设置」中的接口地址与密钥。';
  }
  if (/model_not_found|invalid model|model.*does not exist|模型.*不存在/i.test(text)) {
    return '所配置的大模型名称不可用，请在右上角「设置」中核对 Model 名称。';
  }
  if (/(?:llm|completion|openai|provider|chat).*(?:timed? ?out|timeout)|大模型.*超时/i.test(text)) {
    return '云端大模型响应超时，请稍后重试或检查接口网络连通性。';
  }
  if (/rate.?limit|too many requests|\b429\b|限流|频繁/i.test(text)) {
    if (/(?:llm|openai|provider|completion|token|大模型)/i.test(text)) {
      return '大模型接口请求过于频繁（限流），请稍候片刻再试。';
    }
    return '当前公开社区访问较频繁（限流），请稍候片刻再试，或在「设置」中补充站点令牌。';
  }
  if (/staging.*(?:quota|full|exceed)|max_staging_bytes|配额/i.test(text)) {
    return '权重库空间已接近上限，请先在右上角「权重库」清理已安装原件或下载缓存后再试。';
  }
  if (/resource_or_timeout|out of memory|\boom\b|killed|显存不足|内存不足|内存紧张/i.test(text)) {
    return '设备内存或显存紧张导致适配中断，建议切换轻量档位（balanced）重新安装。';
  }
  if (/incompatible_weight/i.test(text)) {
    return '该音色权重与本机格式不兼容，建议换用其他来源的 RVC v2 权重。';
  }
  if (
    errCode === 'SourceUnavailable'
    || /SourceUnavailable|circuit ?breaker|temporarily unreachable|host unreachable|目标社区|站点不可达/i.test(text)
    || (SOURCE_HOST_RE.test(text) && /(?:unreachable|timed? ?out|timeout|connect|dns|refused|reset|502|503|504)/i.test(text))
  ) {
    return '部分公开社区当前无法连通，可稍后重试，或在「设置」中切换国内首选数据源。';
  }
  if (/(?:candidate|proposal).*(?:not found|expired|invalid)|失效/i.test(text)) {
    return '该候选项或操作确认已失效，请重新发起检索后再试。';
  }

  const importMapped = sanitizeImportError(text);
  if (importMapped !== text && importMapped !== IMPORT_GENERIC_FALLBACK) {
    return importMapped;
  }
  if (/insufficient free disk space|空间不足/i.test(text)) {
    return '设备剩余存储空间不足，请清理权重库或设备存储空间后重试。';
  }
  if (
    errCode === 'UpstreamUnavailable'
    || errCode === 'BadGateway'
    || errCode === 'NetworkUnavailable'
    || /UpstreamUnavailable|BadGateway|NetworkUnavailable|connection refused|connect .*finder\.sock|连接.*失败|唤醒/i.test(text)
  ) {
    return '暂时无法连接检索服务，请确认设备在线后稍后重试。';
  }
  if (errCode === 'GatewayTimeout' || /GatewayTimeout|timed? ?out|timeout/i.test(text)) {
    return '请求响应超时，请稍后重试。';
  }

  if (FINDER_SENSITIVE_RE.test(text) || TOOLCHAIN_SENSITIVE_RE.test(text) || LOCAL_PATH_RE.test(text)) {
    return '检索或整理未能完成，请稍后重试或换个关键词再找。';
  }
  return text || '检索或整理未能完成，请稍后重试。';
}

export function sanitizeFinderHint(raw?: string | null): string {
  const text = raw?.trim() ?? '';
  if (!text) return '正在为你检索并核对音色…';
  if (/\bhttp_read\b/i.test(text)) return '正在公开社区检索合适音色…';
  if (/\bws_fetch\b/i.test(text)) return '正在安全获取候选音色文件…';
  if (/\bws_inspect\b/i.test(text)) return '正在核对压缩包与兼容性…';
  if (/\bws_curate\b/i.test(text)) return '正在整理音色资料与预览图…';
  if (/\bws_update_meta\b/i.test(text)) return '正在更新音色资料与预览图…';
  if (/\bmozart_status\b/i.test(text)) return '正在查看本机当前音色状态…';
  if (/\bpresent_cards\b/i.test(text)) return '正在整理候选音色清单…';
  if (/\bpropose_action\b/i.test(text)) return '正在准备安装或清理确认…';
  if (
    FINDER_SENSITIVE_RE.test(text)
    || TOOLCHAIN_SENSITIVE_RE.test(text)
    || LOCAL_PATH_RE.test(text)
    || /[{}]/.test(text)
  ) {
    return '正在为你检索并核对音色…';
  }
  return text;
}

export function isSafeLocalAvatarUrl(url?: string | null): boolean {
  if (!url) return false;
  return url.startsWith('/api/v1/finder/') || url.startsWith('/api/v1/models/');
}

export function isSafeExternalUrl(url?: string | null): boolean {
  if (!url) return false;
  return /^https?:\/\//i.test(url.trim());
}

export type ModelWorkspaceTab = 'switch' | 'finder' | 'import' | 'training';

export function parseModelsHash(hash: string): ModelWorkspaceTab | null {
  const normalized = hash.replace(/^#/, '').trim().toLowerCase();
  if (normalized === 'models' || normalized === 'models/switch') return 'switch';
  if (normalized === 'models/finder') return 'finder';
  if (normalized === 'models/import') return 'import';
  if (normalized === 'models/training') return 'training';
  return null;
}

export function modelsHashFor(tab: ModelWorkspaceTab): string {
  return `#models/${tab}`;
}

export function findCurrentModel(models: readonly ModelEntry[], activeModelId: string): ModelEntry | null {
  if (activeModelId) {
    const matched = models.find(item => item.id === activeModelId);
    if (matched) return matched;
  }
  return models.find(item => item.loaded) ?? null;
}

export function resolveCurrentModelId(models: readonly ModelEntry[], activeModelId: string): string {
  return findCurrentModel(models, activeModelId)?.id ?? activeModelId;
}

export function modelDisplayName(item: Pick<ModelEntry, 'id' | 'meta'>): string {
  const name = item.meta?.display_name?.trim();
  return name || item.id;
}

export function stripModelExtension(filename: string): string {
  return filename.trim().replace(/\.(pth|zip)$/i, '').trim();
}

export function parseTagList(raw: string): string[] {
  const out: string[] = [];
  const seen = new Set<string>();
  for (const part of raw.split(/[,，、\n]/)) {
    const trimmed = part.trim();
    if (!trimmed || seen.has(trimmed)) continue;
    seen.add(trimmed);
    out.push(trimmed);
  }
  return out;
}

export function validateTagsList(tags: readonly string[]): string {
  if (tags.length > MODEL_TAGS_MAX_COUNT) {
    return `标签最多保留 ${MODEL_TAGS_MAX_COUNT} 项（当前 ${tags.length} 项）`;
  }
  const tooLong = tags.find(tag => Array.from(tag).length > MODEL_TAG_MAX_CHARS);
  if (tooLong) {
    return `单条标签不能超过 ${MODEL_TAG_MAX_CHARS} 个字符：「${tooLong}」`;
  }
  return '';
}

export function matchesModelQuery(item: ModelEntry, query: string): boolean {
  const needle = query.trim().toLowerCase();
  if (!needle) return true;
  if (item.id.toLowerCase().includes(needle)) return true;
  const meta = item.meta;
  if (!meta) return false;
  if (meta.display_name.toLowerCase().includes(needle)) return true;
  if (meta.note?.toLowerCase().includes(needle)) return true;
  if (meta.source?.toLowerCase().includes(needle)) return true;
  if (meta.voice_hint && VOICE_HINT_LABELS[meta.voice_hint].includes(needle)) return true;
  return meta.tags.some(tag => tag.toLowerCase().includes(needle));
}

function randomBase36(length: number): string {
  const chars = 'abcdefghijklmnopqrstuvwxyz0123456789';
  let result = '';
  for (let i = 0; i < length; i++) {
    result += chars[Math.floor(Math.random() * chars.length)];
  }
  return result;
}

function formatDateStamp(date: Date): string {
  const y = String(date.getFullYear());
  const m = String(date.getMonth() + 1).padStart(2, '0');
  const d = String(date.getDate()).padStart(2, '0');
  return `${y}${m}${d}`;
}

export function generateModelId(filename: string, existingIds: Iterable<string>, now = new Date()): string {
  const existing = new Set(existingIds);
  const stem = stripModelExtension(filename);
  const slug = stem
    .toLowerCase()
    .replace(/[^a-z0-9]+/g, '-')
    .replace(/^-+|-+$/g, '')
    .slice(0, MODEL_ID_MAX_LEN)
    .replace(/-+$/, '');

  if (slug && MODEL_ID_REGEX.test(slug)) {
    if (!existing.has(slug)) return slug;
    for (let n = 2; n < 1000; n++) {
      const suffix = `-${n}`;
      const candidate = `${slug.slice(0, MODEL_ID_MAX_LEN - suffix.length).replace(/-+$/, '')}${suffix}`;
      if (MODEL_ID_REGEX.test(candidate) && !existing.has(candidate)) return candidate;
    }
  }

  const stamp = formatDateStamp(now);
  for (let attempt = 0; attempt < 64; attempt++) {
    const candidate = `voice-${stamp}-${randomBase36(4)}`;
    if (!existing.has(candidate)) return candidate;
  }
  return `voice-${stamp}-${Date.now().toString(36).slice(-4)}`;
}

export function validateModelIdInput(raw: string, existingIds: ReadonlySet<string>): string {
  const id = raw.trim();
  if (!id) return '请输入模型标识';
  if (!MODEL_ID_REGEX.test(id)) {
    return `模型标识仅支持小写英文字母、数字和连字符，且须以字母或数字开头（最多 ${MODEL_ID_MAX_LEN} 字符）`;
  }
  if (existingIds.has(id)) {
    return '该模型标识已存在，请更换标识或先删除同名空闲模型';
  }
  return '';
}

export function validateAvatarFile(file: File): string {
  if (file.size > MODEL_AVATAR_MAX_BYTES) {
    return `头像图片大小不能超过 ${MODEL_AVATAR_MAX_LABEL}`;
  }
  const typeOk = (MODEL_AVATAR_ALLOWED_MIMES as readonly string[]).includes(file.type);
  const extOk = /\.(png|jpe?g|webp)$/i.test(file.name);
  if (file.type ? !typeOk : !extOk) {
    return '头像仅支持 PNG、JPEG 或 WebP 图片格式';
  }
  return '';
}

export function validateModelPackageFile(file: File): string {
  if (!/\.(pth|zip)$/i.test(file.name)) {
    return '主模型文件仅支持 .pth 权重文件或 .zip 模型压缩包';
  }
  return '';
}

export function createLocalPreviewUrl(file: File): string | null {
  return typeof URL !== 'undefined' && typeof URL.createObjectURL === 'function' ? URL.createObjectURL(file) : null;
}

export function revokeLocalPreviewUrl(url: string | null) {
  if (url && typeof URL !== 'undefined' && typeof URL.revokeObjectURL === 'function') URL.revokeObjectURL(url);
}

export function canSwitchModels(opts: {
  ready: boolean;
  modelsFresh: boolean;
  systemBlocked: boolean;
  busySwitch: boolean;
  modelImportActive: boolean;
  fileConversionActive?: boolean;
}): boolean {
  return opts.ready
    && opts.modelsFresh
    && !opts.systemBlocked
    && !opts.busySwitch
    && !opts.modelImportActive
    && !opts.fileConversionActive;
}

export function modelRemoveBlockedReason(
  item: Pick<ModelEntry, 'id'>,
  currentModelId: string,
  busyFileModelIds: readonly string[],
): string | null {
  if (item.id === currentModelId) return '当前使用中的模型不可删除';
  if (busyFileModelIds.includes(item.id)) return '该模型正被文件转换队列使用，暂不可删除';
  return null;
}
