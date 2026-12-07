<script setup lang="ts">
import { computed, nextTick, onMounted, onUnmounted, ref, watch } from 'vue';
import {
  ApiError,
  client,
  finderStagingAvatarUrl,
  streamFinderChat,
  type FinderConfigPatch,
} from '../api';
import type {
  FinderActionProposal,
  FinderCard,
  FinderConfig,
  FinderDownloadProgress,
  FinderSessionSummary,
  FinderSource,
  FinderStagingData,
  FinderStagingItem,
  ModelEntry,
  ModelImportStatus,
} from '../contracts';
import {
  MODEL_IMPORT_FAILURE_CLASS_GUIDANCE,
  activeImportStageLabel,
  formatBytes,
  isSafeExternalUrl,
  isSafeLocalAvatarUrl,
  resolveCurrentModelId,
  sanitizeFinderError,
  sanitizeFinderHint,
} from '../models';
import AlertBanner from './AlertBanner.vue';
import RefreshIcon from './RefreshIcon.vue';

const props = defineProps<{
  models: ModelEntry[];
  activeModelId: string;
  modelImport: ModelImportStatus | null;
  modelImportActive: boolean;
  ready: boolean;
  canSwitch: boolean;
}>();

const emit = defineEmits<{
  useModel: [id: string];
  cancelImport: [jobId?: string];
  reloadModels: [];
  goCalibrate: [modelId?: string];
}>();

interface TaskFollowup {
  kind: 'saved' | 'installed' | 'install_failed';
  title: string;
  itemId?: string | null;
  modelId?: string | null;
  canLowerTier?: boolean;
}

interface CandidateTaskState {
  mode: 'download_and_install' | 'download_only';
  state: 'active' | 'saved' | 'installing' | 'failed';
  itemId?: string | null;
  title: string;
}

interface ChatTurn {
  id: string;
  role: 'user' | 'assistant';
  text: string;
  streaming?: boolean;
  currentHint?: string;
  hints: string[];
  hintsExpanded?: boolean;
  statusSummary?: string | null;
  cards: FinderCard[];
  proposals: FinderActionProposal[];
  followup?: TaskFollowup | null;
}

interface ConfirmAction {
  mode: 'download_and_install' | 'download_only' | 'install_staging';
  title: string;
  source?: string | null;
  sourceId?: string | null;
  repoId?: string | null;
  pageUrl?: string | null;
  license?: string | null;
  summary?: string | null;
  sizeBytes?: number | null;
  candidateId?: string;
  itemId?: string;
  tier?: string;
}

interface PendingDownloadHandoff {
  mode: 'download_and_install' | 'download_only';
  title: string;
  candidateId: string;
  source?: string | null;
  sourceId?: string | null;
  repoId?: string | null;
  pageUrl?: string | null;
  license?: string | null;
  summary?: string | null;
  prevItemIds: Set<string>;
}

const PROMPT_CHIPS: ReadonlyArray<{ label: string; prompt: string }> = [
  { label: '温柔清亮女声', prompt: '帮我找一个温柔清亮的女声音色' },
  { label: '沉稳磁性男声', prompt: '帮我找一个沉稳磁性的男声音色' },
  { label: '元气动漫声线', prompt: '帮我找一个元气活泼的动漫风格声线' },
  { label: '看看我保存的权重', prompt: '看看我权重库里已经保存了哪些音色权重' },
];

const KNOWN_TOKEN_SLOT_META: Record<string, { label: string; placeholder: string }> = {
  hf_token: { label: 'Hugging Face 令牌（可选）', placeholder: '仅在限流或受限仓库时填写' },
  github_token: { label: 'GitHub 令牌（可选）', placeholder: '提高公开仓库检索频率上限' },
  modelscope_token: { label: 'ModelScope 令牌（可选）', placeholder: '可选公开社区访问令牌' },
};

const DOWNLOAD_POLL_MS = 1200;

const config = ref<FinderConfig | null>(null);
const configLoading = ref(false);
const finderDisabled = ref(false);
const finderBusyForImport = ref(false);
const staging = ref<FinderStagingData>({ items: [], used_bytes: 0, max_bytes: 0, download: null });
const stagingLoading = ref(false);
const sources = ref<FinderSource[]>([]);
const sourcesLoading = ref(false);
const sessions = ref<FinderSessionSummary[]>([]);
const sessionsLoading = ref(false);

const sessionId = ref<string | null>(null);
const messages = ref<ChatTurn[]>([]);
const draft = ref('');
const streaming = ref(false);
const bannerError = ref('');
const noticeText = ref('');

const activeOverlay = ref<'staging' | 'history' | 'settings' | null>(null);
const overlayError = ref('');
const confirmAction = ref<ConfirmAction | null>(null);
const complianceChecked = ref(false);
const confirmBusy = ref(false);
const proposalCompliance = ref<Record<string, boolean>>({});
const proposalBusy = ref<Record<string, boolean>>({});
const stagingItemBusy = ref<Record<string, boolean>>({});
const cleanupBusy = ref(false);

// 设置表单状态（密钥只写不回读，绝不回填明文）
const settingsBaseUrl = ref('');
const settingsModel = ref('');
const settingsApiKey = ref('');
const settingsClearApiKey = ref(false);
const settingsTokenInputs = ref<Record<string, string>>({});
const settingsTokenClears = ref<Record<string, boolean>>({});
const settingsEnabledSources = ref<string[]>([]);
const settingsSaving = ref(false);

// 跟踪下载/安装衔接状态与失败降档重试
const lastInstalledItemId = ref<string | null>(null);
const dismissedImportJobId = ref<string | null>(null);
const failedAvatars = ref<Record<string, boolean>>({});
const submittedCandidates = ref<Record<string, CandidateTaskState>>({});
const completedDownload = ref<{ itemId: string; title: string } | null>(null);
const activeTaskTurnId = ref<string | null>(null);
const activeTaskMode = ref<'download_and_install' | 'download_only' | 'install_staging' | null>(null);
const activeTaskTitle = ref('');
const activeTaskCandidateId = ref<string | null>(null);
const pendingDownloadHandoff = ref<PendingDownloadHandoff | null>(null);

const bodyRef = ref<HTMLElement | null>(null);
const drawerRef = ref<HTMLElement | null>(null);
const confirmDialogRef = ref<HTMLElement | null>(null);

let disposed = false;
let chatAbort: AbortController | null = null;
let downloadPollTimer: ReturnType<typeof setTimeout> | undefined;
let noticeTimer: ReturnType<typeof setTimeout> | undefined;
let turnCounter = 0;
const handledDownloadHandoffs = new Set<string>();
const handledImportHandoffs = new Set<string>();

function nextTurnId() {
  turnCounter += 1;
  return `turn-${turnCounter}`;
}

function showNotice(text: string) {
  clearTimeout(noticeTimer);
  noticeTimer = undefined;
  noticeText.value = text;
  if (text && !disposed) {
    noticeTimer = setTimeout(() => {
      noticeText.value = '';
      noticeTimer = undefined;
    }, 4500);
  }
}

const currentModelId = computed(() => resolveCurrentModelId(props.models, props.activeModelId));
const activeDownload = computed(() => (staging.value.download?.active ? staging.value.download : null));
const stagingCount = computed(() => staging.value.items.length);
const installedStagingItems = computed(() => staging.value.items.filter(item => item.installed));
const quotaPercent = computed(() => {
  if (!staging.value.max_bytes || staging.value.max_bytes <= 0) return 0;
  return Math.min(100, Math.round((staging.value.used_bytes / staging.value.max_bytes) * 100));
});

const tokenSlotEntries = computed<ReadonlyArray<{ slot: string; label: string; placeholder: string }>>(() => {
  const seen = new Map<string, string | null>();
  for (const src of sources.value) {
    const slot = src.token_slot?.trim();
    if (slot && !seen.has(slot)) {
      seen.set(slot, src.display_name);
    }
  }
  for (const rawSlot of Object.keys(config.value?.token_slots ?? {})) {
    const slot = rawSlot.trim();
    if (slot && !seen.has(slot)) {
      seen.set(slot, null);
    }
  }
  if (seen.size === 0) {
    for (const slot of Object.keys(KNOWN_TOKEN_SLOT_META)) {
      seen.set(slot, null);
    }
  }
  return [...seen.entries()].map(([slot, sourceDisplayName]) => {
    const known = KNOWN_TOKEN_SLOT_META[slot];
    if (known) return { slot, ...known };
    return {
      slot,
      label: sourceDisplayName ? `${sourceDisplayName} 令牌（可选）` : `社区令牌（${slot}）`,
      placeholder: '按需填写该数据源的访问令牌',
    };
  });
});

const llmReady = computed(() => {
  const cfg = config.value;
  if (!cfg || !cfg.enabled) return false;
  const fieldsComplete = Boolean(
    cfg.llm_base_url.trim() && cfg.llm_model.trim() && cfg.api_key_configured,
  );
  return typeof cfg.llm_ready === 'boolean' ? (cfg.llm_ready && fieldsComplete) : fieldsComplete;
});

const isYieldedForImport = computed(() => props.modelImportActive || finderBusyForImport.value);

const needsApiKeyConfig = computed(() =>
  !finderDisabled.value
  && !isYieldedForImport.value
  && config.value !== null
  && config.value.enabled
  && !llmReady.value,
);

const statusIndicator = computed(() => {
  if (finderDisabled.value || (config.value && !config.value.enabled)) {
    return { cls: '', label: '未启用' };
  }
  if (isYieldedForImport.value) {
    return { cls: 'is-warn', label: '安装适配进行中' };
  }
  if (configLoading.value && !config.value) {
    return { cls: '', label: '连接中' };
  }
  if (needsApiKeyConfig.value) {
    return { cls: 'is-warn', label: '待配置接口' };
  }
  if (llmReady.value) {
    return { cls: 'is-ready', label: 'AI 已就绪' };
  }
  return { cls: '', label: '待连接' };
});

const composerDisabled = computed(() =>
  finderDisabled.value
  || isYieldedForImport.value
  || (config.value !== null && !config.value.enabled),
);

const importJobKey = computed(() =>
  props.modelImport ? `${props.modelImport.job_id ?? ''}:${props.modelImport.state}:${props.modelImport.model_id ?? ''}` : '',
);

const showImportRibbon = computed(() => {
  const imp = props.modelImport;
  if (!imp || imp.state === 'idle') return false;
  if (imp.state === 'running' || imp.state === 'cancelling') return true;
  return dismissedImportJobId.value !== importJobKey.value;
});

const hasDockContent = computed(() =>
  finderDisabled.value
  || Boolean(bannerError.value)
  || Boolean(noticeText.value)
  || Boolean(activeDownload.value)
  || Boolean(completedDownload.value)
  || Boolean(showImportRibbon.value && props.modelImport),
);

function downloadStageText(dl: FinderDownloadProgress): string {
  if (dl.stage === 'curating') return '正在校验兼容性并整理文件';
  if (dl.stage === 'installing') return '预检通过，正在提交本机适配安装';
  return '正在从公开社区下载权重';
}

function findActiveTaskTurn(): ChatTurn | null {
  if (!activeTaskTurnId.value) return null;
  return messages.value.find(turn => turn.id === activeTaskTurnId.value) ?? null;
}

function clearActiveTaskTracking() {
  activeTaskTurnId.value = null;
  activeTaskMode.value = null;
  activeTaskTitle.value = '';
  activeTaskCandidateId.value = null;
  pendingDownloadHandoff.value = null;
}

function appendAssistantStatusTurn(initialText: string, initialHint: string): ChatTurn {
  const turn: ChatTurn = {
    id: nextTurnId(),
    role: 'assistant',
    text: initialText,
    streaming: true,
    currentHint: initialHint,
    hints: initialHint ? [initialHint] : [],
    hintsExpanded: false,
    statusSummary: null,
    cards: [],
    proposals: [],
    followup: null,
  };
  messages.value.push(turn);
  scrollToBottom();
  return turn;
}

async function runAgentContinuation(options: {
  turn: ChatTurn;
  prompt: string;
  displayMessage: string;
  initialHint: string;
  fallbackText: string;
  fallbackSummary: string;
}): Promise<{ ok: boolean; aborted: boolean; hadProposal: boolean }> {
  if (disposed || !llmReady.value || finderDisabled.value || streaming.value) {
    options.turn.streaming = false;
    options.turn.currentHint = '';
    options.turn.statusSummary = options.fallbackSummary;
    if (!options.turn.text) options.turn.text = options.fallbackText;
    return { ok: false, aborted: false, hadProposal: false };
  }

  const controller = new AbortController();
  chatAbort = controller;
  streaming.value = true;
  options.turn.streaming = true;
  options.turn.currentHint = options.initialHint;
  if (options.initialHint && !options.turn.hints.includes(options.initialHint)) {
    options.turn.hints.push(options.initialHint);
  }
  options.turn.text = '';
  let hadProposal = false;
  let aborted = false;
  let succeeded = false;

  try {
    await streamFinderChat(
      {
        session_id: sessionId.value ?? undefined,
        message: options.prompt,
        display_message: options.displayMessage,
      },
      event => {
        if (disposed) return;
        if (event.type === 'session') {
          sessionId.value = event.data.session_id;
        } else if (event.type === 'status_hint') {
          const clean = sanitizeFinderHint(event.data.text);
          if (clean) {
            options.turn.currentHint = clean;
            if (options.turn.hints[options.turn.hints.length - 1] !== clean) {
              options.turn.hints.push(clean);
            }
          }
        } else if (event.type === 'text_delta') {
          if (event.data.delta) {
            options.turn.text += event.data.delta;
            scrollToBottom();
          }
        } else if (event.type === 'cards') {
          options.turn.cards = [...options.turn.cards, ...event.data.cards];
          scrollToBottom();
        } else if (event.type === 'action_proposal') {
          hadProposal = true;
          options.turn.proposals = [...options.turn.proposals, event.data];
          scrollToBottom();
        } else if (event.type === 'done') {
          succeeded = true;
          if (event.data.session_id) sessionId.value = event.data.session_id;
          if (!options.turn.text && event.data.message) {
            options.turn.text = event.data.message;
          }
          if (typeof event.data.status_summary === 'string' && event.data.status_summary) {
            options.turn.statusSummary = sanitizeFinderHint(event.data.status_summary);
          }
        } else if (event.type === 'error') {
          bannerError.value = sanitizeFinderError(event.data.reason);
        }
      },
      controller.signal,
    );
  } catch (err) {
    if (!disposed) {
      if (err instanceof ApiError && err.code === 'Aborted') {
        aborted = true;
      } else {
        bannerError.value = formatError(err);
      }
    }
  } finally {
    if (!disposed) {
      options.turn.streaming = false;
      options.turn.currentHint = '';
      if (!options.turn.statusSummary) {
        options.turn.statusSummary = options.turn.hints.length
          ? `${options.fallbackSummary} · ${options.turn.hints.length} 步`
          : options.fallbackSummary;
      }
      if (!options.turn.text) {
        options.turn.text = aborted ? '已停止后续处理。' : options.fallbackText;
      }
      streaming.value = false;
      if (chatAbort === controller) chatAbort = null;
      scrollToBottom();
    }
  }

  return { ok: succeeded, aborted, hadProposal };
}

function buildDownloadHandoffPrompt(
  handoff: PendingDownloadHandoff,
  dl: FinderDownloadProgress,
  errorText?: string,
): { prompt: string; displayMessage: string } {
  const metaParts = [
    `音色名称：${handoff.title}`,
    handoff.sourceId ? `来源站点：${handoff.sourceId}` : (handoff.source ? `来源站点：${handoff.source}` : ''),
    handoff.repoId ? `仓库：${handoff.repoId}` : '',
    handoff.pageUrl ? `来源页面：${handoff.pageUrl}` : '',
    handoff.license ? `协议：${handoff.license}` : '',
    handoff.summary ? `简介：${handoff.summary}` : '',
  ].filter(Boolean);

  if (errorText) {
    return {
      displayMessage: `下载未完成：${handoff.title}`,
      prompt: [
        `用户刚刚在卡片上选择了「${handoff.title}」并启动后台下载，但下载失败了。`,
        ...metaParts,
        `失败信息：${errorText}`,
        '请用自然简洁的中文纯文本（不要 Markdown 符号）向用户解释原因，并主动检索是否有可用的替代公开源或同类候选音色；找到合适替代时再通过 present_cards 推送。',
      ].join('\n'),
    };
  }

  const fileList = dl.downloaded_files.length
    ? dl.downloaded_files.join('、')
    : `downloads/${handoff.candidateId}`;
  const goal = handoff.mode === 'download_and_install'
    ? '用户已在下载前确认来源合规与停服安装。请按顺序执行：1）用 ws_inspect 检查刚下载的原始文件与兼容性预检；2）如果没有合适栅格头像，优先从已启用的公开图源搜索并拉取一张方形人物头像；3）调用 ws_curate 整理出一个标准待安装条目（给出干净的小写英文 model_id、自然中文 display_name、合适标签、简介、来源链接与协议）。不要调用 propose_action 重复让用户二次确认；若预检兼容，简明用纯文本汇报已核对的采样率/特征库/头像情况，并说明即将自动暂停语音服务开始本机适配；若预检不兼容或压缩包内有多个版本需用户挑选，不要硬装，直接说明情况并询问用户或帮忙找替代源。'
    : '用户选择的是「先存权重库」。请按顺序执行：1）用 ws_inspect 检查刚下载的原始文件与兼容性预检；2）如果没有合适栅格头像，优先从已启用的公开图源搜索并拉取一张方形人物头像；3）调用 ws_curate 整理入库（干净的小写英文 model_id、自然中文 display_name、标签、简介、来源与协议）；4）用简洁纯文本汇报预检与头像情况，若预检兼容，可顺手调用 propose_action（install_models）给出待确认安装卡方便用户一键安装。';

  return {
    displayMessage: handoff.mode === 'download_and_install'
      ? `下载完成，交由 AI 核验整理并安装：${handoff.title}`
      : `下载完成，交由 AI 核验整理入库：${handoff.title}`,
    prompt: [
      `后台下载已完成，请立即接手继续处理以下原料文件：${fileList}`,
      ...metaParts,
      goal,
    ].join('\n'),
  };
}

async function handoffAfterDownload(
  handoff: PendingDownloadHandoff,
  dl: FinderDownloadProgress,
  errorText?: string,
) {
  const turn = findActiveTaskTurn() ?? appendAssistantStatusTurn('', '下载完成，AI 正在接手检查与整理…');
  activeTaskTurnId.value = turn.id;
  const { prompt, displayMessage } = buildDownloadHandoffPrompt(handoff, dl, errorText);
  const { ok, aborted, hadProposal } = await runAgentContinuation({
    turn,
    prompt,
    displayMessage,
    initialHint: errorText ? '下载遇到问题，AI 正在分析原因并寻找替代方案…' : '下载完成，AI 正在检查兼容性、补配头像并整理…',
    fallbackText: errorText
      ? `「${handoff.title}」下载未能完成：${errorText}`
      : `「${handoff.title}」已下载完成，可在权重库查看或继续操作。`,
    fallbackSummary: errorText ? '下载未完成' : '已完成下载后检查与整理',
  });
  if (disposed) return;

  if (errorText || aborted) {
    if (handoff.candidateId && submittedCandidates.value[handoff.candidateId]) {
      submittedCandidates.value[handoff.candidateId] = {
        ...submittedCandidates.value[handoff.candidateId],
        state: 'failed',
      };
    }
    clearActiveTaskTracking();
    return;
  }

  // 拉取最新权重库，找出 AI 刚刚整理出来的新条目
  let latestItems = staging.value.items;
  try {
    const fresh = await client.finderStaging();
    if (disposed) return;
    staging.value = fresh;
    latestItems = fresh.items;
  } catch {
    // 保留已有 staging 快照
  }

  const newlyCreated = latestItems.filter(item => !handoff.prevItemIds.has(item.item_id));
  const compatibleNew = [...newlyCreated]
    .reverse()
    .find(item => item.preflight === 'ok' || item.preflight_ok === true);

  if (handoff.mode === 'download_and_install' && ok && compatibleNew) {
    lastInstalledItemId.value = compatibleNew.item_id;
    dismissedImportJobId.value = null;
    submittedCandidates.value[handoff.candidateId] = {
      mode: 'download_and_install',
      state: 'installing',
      itemId: compatibleNew.item_id,
      title: compatibleNew.display_name || handoff.title,
    };
    const installTurn = appendAssistantStatusTurn(
      `已自动衔接停服安装「${compatibleNew.display_name || handoff.title}」，实时语音服务会短暂暂停并在完成后自动恢复。`,
      '正在暂停语音服务并启动本机适配…',
    );
    activeTaskTurnId.value = installTurn.id;
    activeTaskMode.value = 'install_staging';
    activeTaskTitle.value = compatibleNew.display_name || handoff.title;
    pendingDownloadHandoff.value = null;
    try {
      await client.finderInstallStaging(compatibleNew.item_id, {
        confirm_stop_services: true,
        confirm_compliance: true,
      });
      if (disposed) return;
      stopDownloadPolling();
      finderBusyForImport.value = true;
      showNotice(`「${compatibleNew.display_name || handoff.title}」已开始本机适配安装。`);
    } catch (err) {
      if (!disposed) {
        const msg = formatError(err);
        bannerError.value = msg;
        installTurn.streaming = false;
        installTurn.currentHint = '';
        installTurn.statusSummary = '启动安装失败';
        installTurn.text = `启动安装未能成功：${msg}`;
        installTurn.followup = {
          kind: 'saved',
          title: compatibleNew.display_name || handoff.title,
          itemId: compatibleNew.item_id,
        };
        clearActiveTaskTracking();
      }
    }
    return;
  }

  if (compatibleNew) {
    submittedCandidates.value[handoff.candidateId] = {
      mode: 'download_only',
      state: 'saved',
      itemId: compatibleNew.item_id,
      title: compatibleNew.display_name || handoff.title,
    };
    completedDownload.value = {
      itemId: compatibleNew.item_id,
      title: compatibleNew.display_name || handoff.title,
    };
    if (!hadProposal) {
      turn.followup = {
        kind: 'saved',
        title: compatibleNew.display_name || handoff.title,
        itemId: compatibleNew.item_id,
      };
    }
    showNotice(`「${compatibleNew.display_name || handoff.title}」已完成核验并存入权重库。`);
  }
  clearActiveTaskTracking();
}

async function handoffAfterInstall(imp: ModelImportStatus, label: string) {
  const isCompleted = imp.state === 'completed';
  const targetModelId = isCompleted ? completedModelId.value : null;
  const guidance = !isCompleted ? importFailureGuidance.value : null;
  const failureDetail = !isCompleted ? (importFailureDetail.value || '未知错误') : '';
  const itemId = lastInstalledItemId.value;

  const turn = findActiveTaskTurn() ?? appendAssistantStatusTurn('', isCompleted ? '安装已完成，AI 正在收尾汇总…' : '安装遇到问题，AI 正在分析原因…');
  const fallbackText = isCompleted
    ? `「${label}」已经安装并载入设备，实时语音服务已恢复。现在就可以直接切换过去，或去 5 秒试音校准。`
    : guidance
      ? `「${label}」未能完成安装（${guidance.title}）：${guidance.advice}`
      : `「${label}」未能完成安装：${failureDetail}`;

  const prompt = isCompleted
    ? [
        `本机音色适配安装已完成并自动重新载入设备（展示名：${label}${targetModelId ? `，模型 ID：${targetModelId}` : ''}），实时语音服务已恢复正常。`,
        '请用 2～3 句简洁自然的中文纯文本（不要 Markdown 符号、不要调写工具）告知用户已经安装就绪，提醒可以直接点击下方按钮一键切换或去 5 秒试音校准，并顺带说明原料区原始权重已保留，如需释放空间可以随时让助手清理。',
      ].join('\n')
    : [
        `本机音色适配安装未能完成（展示名：${label}，归因：${guidance ? `${guidance.title}（${guidance.advice}）` : failureDetail}${itemId ? `，对应权重库条目 ID：${itemId}` : ''}），实时语音服务已按原状恢复。`,
        '请用简洁自然的中文纯文本（不要 Markdown 符号）解释原因并给出下一步建议；如果属于显存吃紧且有条目 ID，请直接调用 propose_action（action_type 为 install_models，tier 选 balanced）生成轻量档位重试确认卡；如果权重不兼容，可主动检索替代候选。',
      ].join('\n');

  const displayMessage = isCompleted
    ? `已完成本机适配安装：${label}`
    : `本机适配安装未完成：${label}`;

  clearActiveTaskTracking();
  const { hadProposal } = await runAgentContinuation({
    turn,
    prompt,
    displayMessage,
    initialHint: isCompleted ? '本机适配完成，AI 正在收尾汇总…' : '安装未完成，AI 正在分析归因并准备建议…',
    fallbackText,
    fallbackSummary: isCompleted ? '已完成本机适配并热重载' : '本机适配未完成',
  });
  if (disposed) return;

  if (isCompleted && targetModelId) {
    turn.followup = { kind: 'installed', title: label, modelId: targetModelId };
  } else if (!isCompleted && !hadProposal && guidance?.canLowerTier && itemId) {
    turn.followup = { kind: 'install_failed', title: label, itemId, canLowerTier: true };
  }
  scrollToBottom();
}

function appendTaskTurn(
  userLabel: string,
  initialText: string,
  initialHint: string,
  mode: 'download_and_install' | 'download_only' | 'install_staging',
  title: string,
  candidateId?: string,
) {
  messages.value.push({
    id: nextTurnId(),
    role: 'user',
    text: userLabel,
    hints: [],
    cards: [],
    proposals: [],
  });
  const turn: ChatTurn = {
    id: nextTurnId(),
    role: 'assistant',
    text: initialText,
    streaming: true,
    currentHint: initialHint,
    hints: [initialHint],
    hintsExpanded: false,
    statusSummary: null,
    cards: [],
    proposals: [],
    followup: null,
  };
  messages.value.push(turn);
  activeTaskTurnId.value = turn.id;
  activeTaskMode.value = mode;
  activeTaskTitle.value = title;
  activeTaskCandidateId.value = candidateId ?? null;
  scrollToBottom();
}

const importStageText = computed(() => {
  const imp = props.modelImport;
  if (!imp) return '';
  if (imp.state === 'completed') return '已完成本机适配并热重载，可直接切换试音';
  if (imp.state === 'cancelled') return '安装已取消，语音服务已恢复';
  if (imp.state === 'failed') return '本次安装未能完成，语音服务已按原状恢复';
  return activeImportStageLabel(imp.stage);
});

const importFailureGuidance = computed(() => {
  const cls = props.modelImport?.failure_class;
  return cls && cls in MODEL_IMPORT_FAILURE_CLASS_GUIDANCE
    ? MODEL_IMPORT_FAILURE_CLASS_GUIDANCE[cls]
    : null;
});

const importFailureDetail = computed(() => sanitizeFinderError(props.modelImport?.error));

const completedModelEntry = computed(() => {
  const imp = props.modelImport;
  if (!imp || imp.state !== 'completed') return null;
  const targetId = imp.model_id
    ?? imp.batch_results.find(item => item.state === 'completed')?.model_id
    ?? null;
  if (!targetId) return null;
  return props.models.find(item => item.id === targetId && item.exists) ?? null;
});

const completedModelId = computed(() => {
  const imp = props.modelImport;
  if (!imp || imp.state !== 'completed') return null;
  return completedModelEntry.value?.id
    ?? imp.model_id
    ?? imp.batch_results.find(item => item.state === 'completed')?.model_id
    ?? null;
});

function scrollToBottom() {
  void nextTick(() => {
    const el = bodyRef.value;
    if (el) el.scrollTop = el.scrollHeight;
  });
}

function formatError(err: unknown): string {
  if (err instanceof ApiError) {
    if (err.code === 'Unsupported') {
      finderDisabled.value = true;
    }
    if (
      err.code === 'UpstreamUnavailable'
      || err.code === 'SourceUnavailable'
      || err.code === 'BadGateway'
      || err.code === 'GatewayTimeout'
      || err.code === 'NetworkUnavailable'
    ) {
      return '暂时无法连接检索服务或目标社区，请稍后重试。';
    }
    return sanitizeFinderError(err.message || err.code);
  }
  return '操作未能完成，请稍后重试。';
}

function stopDownloadPolling() {
  clearTimeout(downloadPollTimer);
  downloadPollTimer = undefined;
}

function scheduleDownloadPolling() {
  stopDownloadPolling();
  if (disposed || !staging.value.download?.active) return;
  downloadPollTimer = setTimeout(() => {
    void refreshStaging(true);
  }, DOWNLOAD_POLL_MS);
}

function isBusyImportError(err: unknown): boolean {
  return err instanceof ApiError && (err.code === 'Busy' || err.httpStatus === 409);
}

async function loadConfig() {
  configLoading.value = true;
  try {
    const data = await client.finderConfig();
    if (disposed) return;
    config.value = data;
    finderDisabled.value = !data.enabled;
    finderBusyForImport.value = false;
  } catch (err) {
    if (disposed) return;
    if (err instanceof ApiError && err.code === 'Unsupported') {
      finderDisabled.value = true;
      finderBusyForImport.value = false;
      config.value = null;
    } else if (isBusyImportError(err)) {
      finderBusyForImport.value = true;
    } else {
      const msg = formatError(err);
      if (activeOverlay.value === 'settings') overlayError.value = msg;
      else bannerError.value = msg;
    }
  } finally {
    if (!disposed) configLoading.value = false;
  }
}

async function refreshStaging(fromPoll = false) {
  if (!fromPoll) stagingLoading.value = true;
  try {
    const data = await client.finderStaging();
    if (disposed) return;
    finderBusyForImport.value = false;
    const wasDownloading = Boolean(staging.value.download?.active);
    staging.value = data;
    const dl = data.download;
    const trackingDownload = wasDownloading
      || (Boolean(activeTaskTurnId.value) && (activeTaskMode.value === 'download_only' || activeTaskMode.value === 'download_and_install'));
    const trackedCandidateId = dl?.candidate_id ?? activeTaskCandidateId.value ?? null;
    const taskTitle = dl?.title || activeTaskTitle.value || '新音色权重';

    if (dl?.active) {
      scheduleDownloadPolling();
      if (trackedCandidateId) {
        const prev = submittedCandidates.value[trackedCandidateId];
        submittedCandidates.value[trackedCandidateId] = {
          mode: prev?.mode ?? (activeTaskMode.value === 'download_only' ? 'download_only' : 'download_and_install'),
          state: dl.stage === 'installing' ? 'installing' : 'active',
          itemId: dl.item_id ?? prev?.itemId ?? null,
          title: taskTitle,
        };
      }
      const turn = findActiveTaskTurn();
      if (turn && (activeTaskMode.value === 'download_only' || activeTaskMode.value === 'download_and_install')) {
        const pct = dl.percent != null ? `${Math.round(dl.percent)}%` : '';
        const bytesPart = dl.downloaded_bytes > 0
          ? (dl.total_bytes ? `${formatBytes(dl.downloaded_bytes)} / ${formatBytes(dl.total_bytes)}` : formatBytes(dl.downloaded_bytes))
          : '';
        const detail = [pct, bytesPart].filter(Boolean).join(' · ');
        const stageLabel = downloadStageText(dl);
        turn.currentHint = detail && dl.stage !== 'curating' && dl.stage !== 'installing'
          ? `${stageLabel}（${detail}）`
          : `${stageLabel}…`;
      }
    } else {
      stopDownloadPolling();
      if (trackingDownload && dl) {
        const dlKey = dl.download_id || `${dl.candidate_id ?? ''}:${dl.stage ?? ''}:${dl.error ?? ''}`;
        const pendingHandoff = pendingDownloadHandoff.value;
        if (
          pendingHandoff
          && !handledDownloadHandoffs.has(dlKey)
          && (dl.stage === 'downloaded' || (Boolean(dl.error) && dl.stage !== 'cancelled'))
        ) {
          handledDownloadHandoffs.add(dlKey);
          pendingDownloadHandoff.value = null;
          const cleanErr = dl.error ? sanitizeFinderError(dl.error) : undefined;
          if (cleanErr) bannerError.value = cleanErr;
          void handoffAfterDownload(pendingHandoff, dl, cleanErr);
          return;
        }
        if (dl.error) {
          const cleanErr = sanitizeFinderError(dl.error);
          bannerError.value = cleanErr;
          if (trackedCandidateId && submittedCandidates.value[trackedCandidateId]) {
            submittedCandidates.value[trackedCandidateId] = {
              ...submittedCandidates.value[trackedCandidateId],
              state: 'failed',
            };
          }
          const turn = findActiveTaskTurn();
          if (turn) {
            turn.streaming = false;
            turn.currentHint = '';
            turn.statusSummary = '下载或整理未完成';
            turn.text = `「${taskTitle}」处理未能完成：${cleanErr}`;
            clearActiveTaskTracking();
            scrollToBottom();
          }
        } else if (dl.stage === 'installing' || (activeTaskMode.value === 'download_and_install' && dl.item_id)) {
          if (dl.item_id) lastInstalledItemId.value = dl.item_id;
          if (trackedCandidateId) {
            submittedCandidates.value[trackedCandidateId] = {
              mode: 'download_and_install',
              state: 'installing',
              itemId: dl.item_id ?? null,
              title: taskTitle,
            };
          }
          finderBusyForImport.value = true;
          dismissedImportJobId.value = null;
          showNotice(`「${taskTitle}」下载与预检完成，正在停服适配本机音色…`);
          const turn = findActiveTaskTurn();
          if (turn) {
            activeTaskMode.value = 'install_staging';
            turn.streaming = true;
            turn.currentHint = '已通过兼容性预检，正在暂停语音服务并适配本机…';
            if (!turn.hints.includes(turn.currentHint)) turn.hints.push(turn.currentHint);
            turn.text = `「${taskTitle}」已经下载并通过兼容性预检，正在暂停语音服务进行本机适配，完成后会自动恢复并通知你。`;
            scrollToBottom();
          }
        } else if (dl.stage === 'completed' && dl.item_id) {
          if (trackedCandidateId) {
            submittedCandidates.value[trackedCandidateId] = {
              mode: 'download_only',
              state: 'saved',
              itemId: dl.item_id,
              title: taskTitle,
            };
          }
          completedDownload.value = { itemId: dl.item_id, title: taskTitle };
          showNotice(`「${taskTitle}」已下载并通过预检，存入权重库。`);
          const turn = findActiveTaskTurn();
          if (turn) {
            turn.streaming = false;
            turn.currentHint = '';
            turn.statusSummary = '下载与兼容性预检已完成';
            turn.text = `「${taskTitle}」已经下载并通过兼容性预检，存入权重库了。你可以直接点击下方按钮安装到设备，或随时在右上角权重库里管理。`;
            turn.followup = { kind: 'saved', title: taskTitle, itemId: dl.item_id };
            clearActiveTaskTracking();
            scrollToBottom();
          }
        }
      }
    }
  } catch (err) {
    if (disposed) return;
    stopDownloadPolling();
    if (err instanceof ApiError && err.code === 'Unsupported') {
      finderDisabled.value = true;
    } else if (isBusyImportError(err)) {
      finderBusyForImport.value = true;
    } else if (!fromPoll) {
      const msg = formatError(err);
      if (activeOverlay.value === 'staging') overlayError.value = msg;
      else if (!bannerError.value) bannerError.value = msg;
    }
  } finally {
    if (!disposed && !fromPoll) stagingLoading.value = false;
  }
}

async function loadSources() {
  sourcesLoading.value = true;
  try {
    const data = await client.finderSources();
    if (disposed) return;
    sources.value = data.sources;
    if (config.value && !settingsEnabledSources.value.length && data.sources.length) {
      settingsEnabledSources.value = data.sources.filter(item => item.enabled).map(item => item.name);
    }
  } catch (err) {
    if (disposed) return;
    if (isBusyImportError(err)) {
      finderBusyForImport.value = true;
    } else if (activeOverlay.value === 'settings') {
      overlayError.value = formatError(err);
    }
  } finally {
    if (!disposed) sourcesLoading.value = false;
  }
}

async function loadSessions() {
  sessionsLoading.value = true;
  overlayError.value = '';
  try {
    const data = await client.finderSessions();
    if (disposed) return;
    sessions.value = data.sessions;
  } catch (err) {
    if (disposed) return;
    if (isBusyImportError(err)) {
      finderBusyForImport.value = true;
      overlayError.value = '安装适配进行中，完成后可继续查看历史对话。';
    } else {
      overlayError.value = formatError(err);
    }
  } finally {
    if (!disposed) sessionsLoading.value = false;
  }
}

function hydrateSettingsForm(cfg: FinderConfig) {
  settingsBaseUrl.value = cfg.llm_base_url;
  settingsModel.value = cfg.llm_model;
  settingsApiKey.value = '';
  settingsClearApiKey.value = false;
  settingsEnabledSources.value = cfg.enabled_sources.length
    ? [...cfg.enabled_sources]
    : sources.value.filter(item => item.enabled).map(item => item.name);
  const inputs: Record<string, string> = {};
  const clears: Record<string, boolean> = {};
  for (const item of tokenSlotEntries.value) {
    inputs[item.slot] = '';
    clears[item.slot] = false;
  }
  settingsTokenInputs.value = inputs;
  settingsTokenClears.value = clears;
}

async function openOverlay(name: 'staging' | 'history' | 'settings') {
  overlayError.value = '';
  activeOverlay.value = name;
  await nextTick();
  drawerRef.value?.focus();
  if (props.modelImportActive) {
    finderBusyForImport.value = true;
    return;
  }
  if (name === 'staging') {
    await refreshStaging(false);
  } else if (name === 'history') {
    await loadSessions();
  } else if (name === 'settings') {
    await Promise.all([loadConfig(), loadSources()]);
    if (config.value) hydrateSettingsForm(config.value);
  }
}

function closeOverlay() {
  activeOverlay.value = null;
  overlayError.value = '';
}

function startNewChat() {
  if (chatAbort) {
    chatAbort.abort();
    chatAbort = null;
  }
  streaming.value = false;
  sessionId.value = null;
  messages.value = [];
  draft.value = '';
  bannerError.value = '';
  completedDownload.value = null;
  clearActiveTaskTracking();
}

function stopStreaming() {
  chatAbort?.abort();
  chatAbort = null;
}

async function sendPrompt(textOverride?: string) {
  const message = (textOverride ?? draft.value).trim();
  if (!message || streaming.value || composerDisabled.value) return;

  if (needsApiKeyConfig.value) {
    bannerError.value = '请先在右上角「设置」中填写大模型接口地址与密钥后再开始检索。';
    return;
  }

  bannerError.value = '';
  if (textOverride === undefined) draft.value = '';

  messages.value.push({
    id: nextTurnId(),
    role: 'user',
    text: message,
    hints: [],
    cards: [],
    proposals: [],
  });

  const assistantTurn: ChatTurn = {
    id: nextTurnId(),
    role: 'assistant',
    text: '',
    streaming: true,
    currentHint: '正在理解需求并检索合适音色…',
    hints: [],
    hintsExpanded: false,
    statusSummary: null,
    cards: [],
    proposals: [],
  };
  messages.value.push(assistantTurn);
  const turn = messages.value[messages.value.length - 1];
  streaming.value = true;
  scrollToBottom();

  const controller = new AbortController();
  chatAbort = controller;

  try {
    await streamFinderChat(
      { session_id: sessionId.value ?? undefined, message },
      event => {
        if (disposed) return;
        if (event.type === 'session') {
          sessionId.value = event.data.session_id;
        } else if (event.type === 'status_hint') {
          const hint = sanitizeFinderHint(event.data.text);
          turn.currentHint = hint;
          if (!turn.hints.length || turn.hints[turn.hints.length - 1] !== hint) {
            turn.hints.push(hint);
          }
        } else if (event.type === 'text_delta') {
          turn.text += event.data.delta;
        } else if (event.type === 'cards') {
          turn.cards.push(...event.data.cards);
        } else if (event.type === 'action_proposal') {
          turn.proposals.push({ ...event.data });
        } else if (event.type === 'done') {
          if (event.data.session_id) sessionId.value = event.data.session_id;
          if (!turn.text && event.data.message) turn.text = event.data.message;
          turn.streaming = false;
          turn.currentHint = '';
          const summary = event.data.summary ? sanitizeFinderHint(event.data.summary) : null;
          turn.statusSummary = summary || (turn.hints.length ? `已完成检索 · ${turn.hints.length} 步` : null);
        } else if (event.type === 'error') {
          bannerError.value = sanitizeFinderError(event.data.reason || event.data.code);
          turn.streaming = false;
          turn.currentHint = '';
        }
        scrollToBottom();
      },
      controller.signal,
    );
  } catch (err) {
    if (!disposed) {
      if (err instanceof ApiError && err.code === 'Aborted') {
        if (!turn.text && !turn.cards.length && !turn.proposals.length) {
          turn.text = '已停止本次检索。';
        }
      } else {
        bannerError.value = formatError(err);
      }
    }
  } finally {
    if (!disposed) {
      turn.streaming = false;
      turn.currentHint = '';
      if (!turn.statusSummary && turn.hints.length) {
        turn.statusSummary = `已完成检索 · ${turn.hints.length} 步`;
      }
      streaming.value = false;
      if (chatAbort === controller) chatAbort = null;
      if (!isYieldedForImport.value) {
        void refreshStaging(true);
      }
    }
  }
}

function onComposerKeydown(event: KeyboardEvent) {
  if (event.key === 'Enter' && !event.shiftKey && !event.isComposing) {
    event.preventDefault();
    void sendPrompt();
  }
}

async function openSession(summary: FinderSessionSummary) {
  overlayError.value = '';
  try {
    const detail = await client.finderSession(summary.session_id);
    if (disposed) return;
    stopStreaming();
    sessionId.value = detail.session_id;
    messages.value = detail.messages.map(msg => ({
      id: msg.id || nextTurnId(),
      role: msg.role,
      text: msg.text,
      streaming: false,
      currentHint: '',
      hints: [],
      hintsExpanded: false,
      statusSummary: msg.status_summary ? sanitizeFinderHint(msg.status_summary) : null,
      cards: msg.cards ?? [],
      proposals: msg.proposals ?? [],
    }));
    closeOverlay();
    scrollToBottom();
  } catch (err) {
    if (!disposed) overlayError.value = formatError(err);
  }
}

async function removeSession(summary: FinderSessionSummary) {
  overlayError.value = '';
  try {
    await client.deleteFinderSession(summary.session_id);
    if (disposed) return;
    sessions.value = sessions.value.filter(item => item.session_id !== summary.session_id);
    if (sessionId.value === summary.session_id) {
      startNewChat();
    }
  } catch (err) {
    if (!disposed) overlayError.value = formatError(err);
  }
}

function cardAvatarUrl(card: FinderCard): string | null {
  const key = `card:${card.candidate_id ?? card.item_id ?? card.title}`;
  if (failedAvatars.value[key]) return null;
  if (card.avatar_url && isSafeLocalAvatarUrl(card.avatar_url)) return card.avatar_url;
  if (card.avatar_item_id) return finderStagingAvatarUrl(card.avatar_item_id);
  return null;
}

function markAvatarFailed(key: string) {
  failedAvatars.value[key] = true;
}

function stagingItemPreflightBadge(item: FinderStagingItem): { text: string; cls: string } {
  if (item.preflight === 'ok' || item.preflight_ok === true) return { text: '可用', cls: 'chip-ok' };
  if (item.preflight === 'incompatible' || item.preflight_ok === false) return { text: '不兼容', cls: 'chip-err' };
  if (item.preflight === 'pending') return { text: '检测中', cls: 'chip-warn' };
  return { text: '待检测', cls: 'chip-muted' };
}

function isStagingItemIncompatible(item: FinderStagingItem): boolean {
  return item.preflight === 'incompatible' || item.preflight_ok === false;
}

function openCardConfirm(card: FinderCard, mode: 'download_and_install' | 'download_only' | 'install_staging') {
  bannerError.value = '';
  complianceChecked.value = false;
  confirmAction.value = {
    mode,
    title: card.title,
    source: card.source_name || card.source_id,
    sourceId: card.source_id,
    repoId: typeof card.repo_id === 'string' ? card.repo_id : null,
    pageUrl: card.page_url,
    license: card.license,
    summary: card.summary,
    sizeBytes: card.size_bytes,
    candidateId: card.candidate_id ?? undefined,
    itemId: card.item_id ?? undefined,
  };
}

function openStagingInstallConfirm(item: FinderStagingItem, tier?: string) {
  overlayError.value = '';
  complianceChecked.value = false;
  confirmAction.value = {
    mode: 'install_staging',
    title: item.display_name,
    source: item.source_name || item.source_id,
    license: item.license,
    sizeBytes: item.total_bytes,
    itemId: item.item_id,
    tier,
  };
}

function openSavedItemInstallConfirm(itemId: string, title: string) {
  const existing = staging.value.items.find(item => item.item_id === itemId);
  if (existing) {
    openStagingInstallConfirm(existing);
    return;
  }
  bannerError.value = '';
  complianceChecked.value = false;
  confirmAction.value = {
    mode: 'install_staging',
    title,
    itemId,
  };
}

async function executeConfirmedAction() {
  const action = confirmAction.value;
  if (!action || !complianceChecked.value || confirmBusy.value) return;
  confirmBusy.value = true;
  bannerError.value = '';
  overlayError.value = '';
  try {
    if (action.mode === 'download_and_install' || action.mode === 'download_only') {
      if (!action.candidateId) throw new ApiError('缺少候选令牌', 'BadRequest');
      const isAutoInstall = action.mode === 'download_and_install';
      const useHandoff = llmReady.value && !finderDisabled.value;
      const prevItemIds = new Set(staging.value.items.map(item => item.item_id));
      const res = await client.finderDownload({
        candidate_id: action.candidateId,
        auto_install: isAutoInstall,
        confirm_stop_services: isAutoInstall,
        handoff_to_agent: useHandoff,
        confirm_compliance: true,
      });
      if (disposed) return;
      if (res.item_id) lastInstalledItemId.value = res.item_id;
      completedDownload.value = null;
      submittedCandidates.value[action.candidateId] = {
        mode: action.mode,
        state: 'active',
        itemId: res.item_id ?? null,
        title: action.title,
      };
      confirmAction.value = null;
      pendingDownloadHandoff.value = useHandoff
        ? {
            mode: action.mode,
            title: action.title,
            candidateId: action.candidateId,
            source: action.source,
            sourceId: action.sourceId,
            repoId: action.repoId,
            pageUrl: action.pageUrl,
            license: action.license,
            summary: action.summary,
            prevItemIds,
          }
        : null;
      appendTaskTurn(
        isAutoInstall ? `下载并安装：${action.title}` : `保存到权重库：${action.title}`,
        isAutoInstall
          ? `好的，开始为你下载「${action.title}」。下载完成后 AI 会自动接手检查兼容性、补配头像并衔接本机适配安装。`
          : `好的，开始为你下载「${action.title}」。下载完成后 AI 会自动接手检查文件、补配头像并整理入库。`,
        '正在从公开社区拉取权重文件…',
        action.mode,
        action.title,
        action.candidateId,
      );
      showNotice(isAutoInstall ? `已开始下载「${action.title}」，完成后将自动由 AI 检查并衔接安装。` : `已开始下载「${action.title}」，完成后将自动由 AI 核验入库。`);
      await refreshStaging(true);
    } else if (action.mode === 'install_staging') {
      if (!action.itemId) throw new ApiError('缺少权重条目编号', 'BadRequest');
      lastInstalledItemId.value = action.itemId;
      dismissedImportJobId.value = null;
      completedDownload.value = null;
      await client.finderInstallStaging(action.itemId, {
        confirm_stop_services: true,
        confirm_compliance: true,
        tier: action.tier,
      });
      if (disposed) return;
      stopDownloadPolling();
      finderBusyForImport.value = true;
      confirmAction.value = null;
      if (activeOverlay.value === 'staging') closeOverlay();
      appendTaskTurn(
        `安装为本机音色：${action.title}`,
        `好的，已提交「${action.title}」的本机适配安装，实时语音服务会短暂暂停，完成后自动恢复并通知你。`,
        '正在暂停语音服务并准备本机适配…',
        'install_staging',
        action.title,
      );
      showNotice(`已提交安装「${action.title}」，服务将短暂暂停并在完成后自动恢复。`);
    }
  } catch (err) {
    if (!disposed) {
      const msg = formatError(err);
      if (activeOverlay.value) overlayError.value = msg;
      else bannerError.value = msg;
      confirmAction.value = null;
    }
  } finally {
    if (!disposed) confirmBusy.value = false;
  }
}

async function cancelActiveDownload() {
  try {
    await client.finderCancelDownload();
    if (disposed) return;
    if (activeTaskCandidateId.value && submittedCandidates.value[activeTaskCandidateId.value]) {
      submittedCandidates.value[activeTaskCandidateId.value] = {
        ...submittedCandidates.value[activeTaskCandidateId.value],
        state: 'failed',
      };
    }
    const turn = findActiveTaskTurn();
    if (turn && (activeTaskMode.value === 'download_only' || activeTaskMode.value === 'download_and_install')) {
      turn.streaming = false;
      turn.currentHint = '';
      turn.statusSummary = '已取消下载';
      turn.text = '已取消本次权重下载。';
      clearActiveTaskTracking();
    }
    showNotice('已取消下载任务。');
    await refreshStaging(true);
  } catch (err) {
    if (!disposed) bannerError.value = formatError(err);
  }
}

async function deleteStagingItem(item: FinderStagingItem) {
  if (stagingItemBusy.value[item.item_id]) return;
  stagingItemBusy.value[item.item_id] = true;
  overlayError.value = '';
  try {
    await client.finderDeleteStaging(item.item_id);
    if (disposed) return;
    showNotice(`已清理原始权重：${item.display_name}`);
    await refreshStaging(false);
  } catch (err) {
    if (!disposed) overlayError.value = formatError(err);
  } finally {
    if (!disposed) stagingItemBusy.value[item.item_id] = false;
  }
}

async function cleanupInstalledStaging() {
  if (cleanupBusy.value || !installedStagingItems.value.length) return;
  cleanupBusy.value = true;
  overlayError.value = '';
  let removed = 0;
  try {
    for (const item of [...installedStagingItems.value]) {
      await client.finderDeleteStaging(item.item_id);
      if (disposed) return;
      removed += 1;
    }
    showNotice(`已清理 ${removed} 份已安装原始权重，释放存储空间。`);
    await refreshStaging(false);
  } catch (err) {
    if (!disposed) {
      overlayError.value = formatError(err);
      await refreshStaging(false);
    }
  } finally {
    if (!disposed) cleanupBusy.value = false;
  }
}

async function confirmProposal(proposal: FinderActionProposal) {
  if (proposalBusy.value[proposal.proposal_id] || proposal.status !== 'pending') return;
  if (proposal.action_type === 'install_models' && !proposalCompliance.value[proposal.proposal_id]) return;
  proposalBusy.value[proposal.proposal_id] = true;
  bannerError.value = '';
  try {
    const isInstall = proposal.action_type === 'install_models';
    if (isInstall && proposal.item_ids.length) {
      lastInstalledItemId.value = proposal.item_ids[0];
      dismissedImportJobId.value = null;
    }
    const result = await client.finderConfirmProposal(proposal.proposal_id, {
      confirm_stop_services: isInstall || proposal.requires_stop_services,
      confirm_compliance: isInstall ? true : undefined,
    });
    if (disposed) return;
    proposal.status = result.status === 'rejected' ? 'rejected' : 'confirmed';
    showNotice(result.message ? sanitizeFinderError(result.message) : (isInstall ? '已提交安装任务，服务将短暂暂停并在完成后自动恢复。' : '已确认并开始执行操作。'));
    if (isInstall) {
      // 编译期间 daemon 让位停掉 finder 且锁定模型重载，不在此时拉起 finder 或重载模型；
      // 编译完成后由 useConsole 自动刷新模型列表，并由 modelImportActive 监听再刷新权重库。
      stopDownloadPolling();
      finderBusyForImport.value = true;
      completedDownload.value = null;
      const label = proposal.items[0]?.label || proposal.summary || '所选音色';
      appendTaskTurn(
        `确认安装：${label}`,
        `好的，已提交「${label}」的本机适配安装，实时语音服务会短暂暂停，完成后自动恢复并通知你。`,
        '正在暂停语音服务并准备本机适配…',
        'install_staging',
        label,
      );
    } else {
      await refreshStaging(true);
    }
  } catch (err) {
    if (!disposed) bannerError.value = formatError(err);
  } finally {
    if (!disposed) proposalBusy.value[proposal.proposal_id] = false;
  }
}

async function rejectProposal(proposal: FinderActionProposal) {
  if (proposalBusy.value[proposal.proposal_id] || proposal.status !== 'pending') return;
  proposalBusy.value[proposal.proposal_id] = true;
  bannerError.value = '';
  try {
    await client.finderRejectProposal(proposal.proposal_id);
    if (disposed) return;
    proposal.status = 'rejected';
    showNotice('已取消该操作。');
  } catch (err) {
    if (!disposed) bannerError.value = formatError(err);
  } finally {
    if (!disposed) proposalBusy.value[proposal.proposal_id] = false;
  }
}

async function retryLowerTier() {
  const itemId = lastInstalledItemId.value;
  if (!itemId || props.modelImportActive) return;
  const item = staging.value.items.find(entry => entry.item_id === itemId);
  if (item) {
    openStagingInstallConfirm(item, 'balanced');
    return;
  }
  confirmAction.value = {
    mode: 'install_staging',
    title: props.modelImport?.display_name || props.modelImport?.model_id || '该音色权重',
    itemId,
    tier: 'balanced',
  };
  complianceChecked.value = false;
}

function toggleSourceEnabled(name: string) {
  if (settingsEnabledSources.value.includes(name)) {
    settingsEnabledSources.value = settingsEnabledSources.value.filter(item => item !== name);
  } else {
    settingsEnabledSources.value = [...settingsEnabledSources.value, name];
  }
}

async function reloadSources() {
  sourcesLoading.value = true;
  overlayError.value = '';
  try {
    const data = await client.reloadFinderSources();
    if (disposed) return;
    sources.value = data.sources;
    showNotice(`已刷新数据源（共 ${data.sources.length} 项）。`);
  } catch (err) {
    if (!disposed) overlayError.value = formatError(err);
  } finally {
    if (!disposed) sourcesLoading.value = false;
  }
}

async function saveSettings() {
  if (settingsSaving.value) return;
  settingsSaving.value = true;
  overlayError.value = '';
  try {
    const patch: FinderConfigPatch = {
      llm_base_url: settingsBaseUrl.value.trim(),
      llm_model: settingsModel.value.trim(),
      enabled_sources: [...settingsEnabledSources.value],
    };
    const nextKey = settingsApiKey.value.trim();
    if (nextKey) {
      patch.api_key = nextKey;
    } else if (settingsClearApiKey.value) {
      patch.api_key = null;
    }
    const tokenPatch: Record<string, string | null> = {};
    for (const slotDef of tokenSlotEntries.value) {
      const val = (settingsTokenInputs.value[slotDef.slot] ?? '').trim();
      if (val) tokenPatch[slotDef.slot] = val;
      else if (settingsTokenClears.value[slotDef.slot]) tokenPatch[slotDef.slot] = null;
    }
    if (Object.keys(tokenPatch).length > 0) {
      patch.tokens = tokenPatch;
    }
    const updated = await client.setFinderConfig(patch);
    if (disposed) return;
    config.value = updated;
    finderDisabled.value = !updated.enabled;
    hydrateSettingsForm(updated);
    showNotice('AI 找音色设置已保存。');
    closeOverlay();
  } catch (err) {
    if (!disposed) overlayError.value = formatError(err);
  } finally {
    if (!disposed) settingsSaving.value = false;
  }
}

function sourceKindLabel(kinds: readonly string[]): string {
  const hasRvc = kinds.includes('rvc');
  const hasAvatar = kinds.includes('avatar');
  if (hasRvc && hasAvatar) return '音色 · 头像';
  if (hasAvatar) return '头像源';
  return '音色源';
}

function onGlobalKeydown(event: KeyboardEvent) {
  if (event.key !== 'Escape') return;
  if (confirmAction.value && !confirmBusy.value) {
    confirmAction.value = null;
  } else if (activeOverlay.value) {
    closeOverlay();
  }
}

watch(confirmAction, async next => {
  if (next) {
    await nextTick();
    confirmDialogRef.value?.focus();
  }
});

watch(() => props.modelImportActive, (active, wasActive) => {
  if (active) {
    stopDownloadPolling();
    finderBusyForImport.value = true;
  } else if (wasActive) {
    finderBusyForImport.value = false;
    void refreshStaging(true);
    if (!config.value && !finderDisabled.value) {
      void loadConfig();
    }
  }
});

watch(() => props.modelImport, imp => {
  if (!imp || !activeTaskTurnId.value || activeTaskMode.value !== 'install_staging') return;
  const turn = findActiveTaskTurn();
  if (!turn) return;
  const label = imp.display_name || activeTaskTitle.value || imp.model_id || '新音色';
  if (imp.state === 'running' || imp.state === 'cancelling') {
    const batchPrefix = imp.batch_total && imp.batch_total > 1
      ? `第 ${imp.batch_index ?? 1}/${imp.batch_total} 个 · `
      : '';
    turn.streaming = true;
    turn.currentHint = `${batchPrefix}${activeImportStageLabel(imp.stage)}（${imp.percent}%）`;
  } else if (imp.state === 'completed' || imp.state === 'failed') {
    const key = importJobKey.value || `${imp.state}:${label}`;
    if (handledImportHandoffs.has(key)) return;
    handledImportHandoffs.add(key);
    finderBusyForImport.value = false;
    void handoffAfterInstall(imp, label);
  } else if (imp.state === 'cancelled') {
    turn.streaming = false;
    turn.currentHint = '';
    turn.statusSummary = '已取消安装';
    turn.text = '安装已取消，实时语音服务已恢复正常。';
    clearActiveTaskTracking();
    scrollToBottom();
  }
}, { deep: true });

onMounted(() => {
  window.addEventListener('keydown', onGlobalKeydown);
  // 仅读取轻量配置态与权重库数量，绝不自动加载历史对话（SPEC-14）；
  // 若挂载时正在进行停服编译，暂不唤醒 finder，待编译结束后自动补拉。
  if (props.modelImportActive) {
    finderBusyForImport.value = true;
  } else {
    void loadConfig();
    void refreshStaging(false);
  }
});

onUnmounted(() => {
  disposed = true;
  window.removeEventListener('keydown', onGlobalKeydown);
  stopDownloadPolling();
  clearTimeout(noticeTimer);
  stopStreaming();
});
</script>

<template>
  <div class="finder-stage" aria-label="AI 找音色主交互区">
    <!-- 顶部极简状态栏：左侧 AI 状态点 + 新对话，右侧 3 个顶角轻弹层触发胶囊 -->
    <div class="finder-topbar">
      <div class="flex items-center gap-2.5 min-w-0">
        <span class="inline-flex items-center gap-1.5 text-xs font-bold text-ink-2">
          <span :class="['finder-status-dot', statusIndicator.cls]" aria-hidden="true"></span>
          <span>{{ statusIndicator.label }}</span>
        </span>
        <button
          type="button"
          class="finder-pill-btn"
          :disabled="!messages.length && !sessionId && !streaming"
          @click="startNewChat"
        >
          新对话
        </button>
      </div>

      <div class="flex flex-wrap items-center gap-1.5">
        <button
          type="button"
          class="finder-pill-btn"
          aria-label="打开权重库"
          @click="openOverlay('staging')"
        >
          <span>权重库</span>
          <span v-if="stagingCount > 0" class="finder-pill-badge">{{ stagingCount }}</span>
          <span v-if="activeDownload" class="finder-pill-alert-dot dot-pulse" aria-hidden="true"></span>
        </button>
        <button
          type="button"
          class="finder-pill-btn"
          aria-label="打开历史对话"
          @click="openOverlay('history')"
        >
          历史
        </button>
        <button
          type="button"
          class="finder-pill-btn"
          aria-label="打开找音色设置"
          @click="openOverlay('settings')"
        >
          <span>设置</span>
          <span v-if="needsApiKeyConfig" class="finder-pill-alert-dot" aria-hidden="true"></span>
        </button>
      </div>
    </div>

    <!-- 未配置大模型密钥时的一步直达轻量引导 -->
    <div v-if="needsApiKeyConfig" class="finder-setup-strip" role="status">
      <span class="font-bold">填入大模型接口地址与密钥后，即可用自然语言检索并安装公开音色。</span>
      <button type="button" class="btn btn-outline btn-sm shrink-0" @click="openOverlay('settings')">去配置</button>
    </div>

    <!-- 固定在视口内的状态与进度停靠区（绝不随消息流滚走） -->
    <div v-if="hasDockContent" class="finder-dock">
      <AlertBanner
        v-if="finderDisabled"
        tone="warn"
        message="当前设备未启用 AI 找音色功能，请检查设备配置后开启。"
      />
      <AlertBanner
        :message="bannerError"
        dismissible
        @dismiss="bannerError = ''"
      />
      <div
        v-if="noticeText"
        class="rounded-xl border border-[color:var(--finder-glass-border)] bg-[color:var(--ok-bg)] text-[color:var(--ok-text)] px-3.5 py-2 text-sm font-bold flex items-center justify-between gap-2"
        role="status"
      >
        <span>{{ noticeText }}</span>
        <button type="button" class="link-muted text-xs shrink-0" @click="noticeText = ''">知道了</button>
      </div>

      <!-- 内嵌流动进度光带：下载中 / 校验整理 / 存入完成 / 编译适配 / 装后闭环 -->
      <div v-if="activeDownload" class="finder-ribbon" role="status" aria-label="权重下载进度">
        <div class="flex items-center justify-between gap-2 min-w-0">
          <div class="min-w-0">
            <p class="text-sm font-extrabold text-ink truncate">
              {{ downloadStageText(activeDownload) }}：{{ activeDownload.title || '候选音色权重' }}
            </p>
            <p class="text-xs text-ink-3 mt-0.5 tabular-nums">
              {{ formatBytes(activeDownload.downloaded_bytes) }}
              <template v-if="activeDownload.total_bytes"> / {{ formatBytes(activeDownload.total_bytes) }}</template>
            </p>
          </div>
          <div class="flex items-center gap-2 shrink-0">
            <span v-if="activeDownload.percent != null" class="text-xs font-mono font-bold text-ink-2 tabular-nums">
              {{ Math.round(activeDownload.percent) }}%
            </span>
            <button type="button" class="btn btn-outline btn-sm" @click="cancelActiveDownload">取消下载</button>
          </div>
        </div>
        <div class="finder-ribbon-track">
          <div
            v-if="activeDownload.percent != null"
            class="finder-ribbon-fill"
            :style="{ width: `${Math.max(4, Math.min(100, activeDownload.percent))}%` }"
          ></div>
          <div v-else class="finder-ribbon-indeterminate"></div>
        </div>
      </div>

      <div v-if="completedDownload && !activeDownload && !modelImportActive" class="finder-ribbon" role="status" aria-label="权重保存完成">
        <div class="flex flex-wrap items-center justify-between gap-2 min-w-0">
          <div class="min-w-0">
            <p class="text-sm font-extrabold text-ink truncate">
              已保存到权重库：{{ completedDownload.title }}
            </p>
            <p class="text-xs text-ink-2 mt-0.5">兼容性预检已通过，可直接停服安装到设备。</p>
          </div>
          <div class="flex flex-wrap items-center gap-2 shrink-0">
            <button
              type="button"
              class="btn btn-finder-luminous btn-sm"
              @click="openSavedItemInstallConfirm(completedDownload.itemId, completedDownload.title)"
            >
              立即安装为模型
            </button>
            <button type="button" class="btn btn-outline btn-sm" @click="openOverlay('staging')">
              打开权重库
            </button>
            <button type="button" class="link-muted text-xs" @click="completedDownload = null">收起</button>
          </div>
        </div>
      </div>

      <div
        v-if="showImportRibbon && modelImport"
        :class="['finder-ribbon', { 'is-error': modelImport.state === 'failed' }]"
        role="status"
        aria-label="模型安装与适配进度"
      >
        <div class="flex items-center justify-between gap-2 min-w-0">
          <div class="min-w-0">
            <div class="flex flex-wrap items-center gap-1.5 min-w-0">
              <span class="text-sm font-extrabold text-ink truncate">
                {{ modelImport.display_name || modelImport.model_id || '新音色' }}
              </span>
              <span
                v-if="modelImport.batch_total && modelImport.batch_total > 1"
                class="chip chip-info shrink-0"
              >
                第 {{ modelImport.batch_index ?? 1 }} / {{ modelImport.batch_total }} 个
              </span>
              <span
                :class="[
                  'chip shrink-0',
                  modelImport.state === 'completed' ? 'chip-ok'
                    : modelImport.state === 'failed' ? 'chip-err'
                      : modelImport.state === 'cancelled' ? 'chip-muted' : 'chip-warn',
                ]"
              >
                {{
                  modelImport.state === 'completed' ? '已完成'
                    : modelImport.state === 'failed' ? '未完成'
                      : modelImport.state === 'cancelled' ? '已取消'
                        : modelImport.state === 'cancelling' ? '取消中' : '安装中'
                }}
              </span>
            </div>
            <p class="text-xs text-ink-2 mt-0.5">{{ importStageText }}</p>
          </div>

          <div class="flex items-center gap-2 shrink-0">
            <span v-if="modelImportActive" class="text-xs font-mono font-bold text-ink-2 tabular-nums">
              {{ modelImport.percent }}%
            </span>
            <button
              v-if="modelImport.state === 'running'"
              type="button"
              class="btn btn-outline btn-sm"
              @click="emit('cancelImport', modelImport.job_id ?? undefined)"
            >
              取消安装
            </button>
            <button
              v-else-if="!modelImportActive"
              type="button"
              class="link-muted text-xs"
              aria-label="收起安装提示"
              @click="dismissedImportJobId = importJobKey"
            >
              收起
            </button>
          </div>
        </div>

        <div v-if="modelImportActive" class="finder-ribbon-track">
          <div class="finder-ribbon-fill" :style="{ width: `${Math.max(4, Math.min(100, modelImport.percent))}%` }"></div>
        </div>

        <!-- 批安装单项结果摘要 -->
        <div v-if="modelImport.batch_results.length > 1" class="flex flex-wrap gap-1.5">
          <span
            v-for="item in modelImport.batch_results"
            :key="item.model_id"
            :class="['chip', item.state === 'completed' ? 'chip-ok' : item.state === 'failed' ? 'chip-err' : 'chip-muted']"
          >
            {{ item.display_name || item.model_id }} · {{ item.state === 'completed' ? '成功' : item.state === 'failed' ? '失败' : '已取消' }}
          </span>
        </div>

        <!-- 失败归因与自然语言建议 -->
        <div v-if="modelImport.state === 'failed'" class="space-y-2 text-sm">
          <p v-if="importFailureGuidance" class="font-bold state-err">
            {{ importFailureGuidance.title }}：{{ importFailureGuidance.advice }}
          </p>
          <p v-else-if="importFailureDetail" class="state-err">{{ importFailureDetail }}</p>
          <div v-if="importFailureGuidance?.canLowerTier && lastInstalledItemId" class="flex flex-wrap items-center gap-2">
            <button type="button" class="btn btn-finder-luminous btn-sm" @click="retryLowerTier">
              切轻量档位重试
            </button>
          </div>
        </div>

        <!-- 安装成功后的闭环操作：一键切换 + 去 5 s 试音校准 -->
        <div v-if="modelImport.state === 'completed' && completedModelId" class="flex flex-wrap items-center gap-2 pt-0.5">
          <button
            v-if="completedModelId !== currentModelId"
            type="button"
            class="btn btn-finder-luminous btn-sm"
            :disabled="!canSwitch"
            @click="emit('useModel', completedModelId)"
          >
            立即切换此音色
          </button>
          <span v-else class="chip chip-ok">已切换为当前音色</span>
          <button
            type="button"
            class="btn btn-outline btn-sm"
            @click="emit('goCalibrate', completedModelId)"
          >
            去 5 s 试音校准
          </button>
        </div>
      </div>
    </div>

    <!-- 单一聚焦主交互区（内部滚动） -->
    <div ref="bodyRef" class="finder-body">

      <!-- 空态居中声纹光晕舞台 -->
      <div v-if="!messages.length" class="finder-empty-stage">
        <div class="finder-orb-wrap" aria-hidden="true">
          <span class="finder-orb-aura"></span>
          <span class="finder-orb-ring"></span>
          <span class="finder-orb-ring finder-orb-ring-2"></span>
          <span class="finder-orb-core">
            <span class="finder-wave-bar"></span>
            <span class="finder-wave-bar"></span>
            <span class="finder-wave-bar"></span>
            <span class="finder-wave-bar"></span>
            <span class="finder-wave-bar"></span>
          </span>
        </div>

        <div class="space-y-1.5">
          <h3 class="text-lg md:text-xl font-extrabold text-ink tracking-tight">想找什么样的音色？</h3>
          <p class="text-sm text-ink-3 leading-relaxed">
            用自然语言描述声线或风格，自动检索公开社区、核验文件并准备好安装。
          </p>
        </div>

        <div class="finder-prompt-grid" role="group" aria-label="快捷灵感提示">
          <button
            v-for="chip in PROMPT_CHIPS"
            :key="chip.label"
            type="button"
            class="finder-prompt-chip"
            :disabled="composerDisabled || streaming"
            @click="sendPrompt(chip.prompt)"
          >
            {{ chip.label }}
          </button>
        </div>
      </div>

      <!-- 对话流与高质感候选/提案卡片 -->
      <template v-else>
        <template v-for="turn in messages" :key="turn.id">
          <div v-if="turn.role === 'user'" class="finder-msg-user">
            {{ turn.text }}
          </div>

          <div v-else class="finder-msg-assistant">
            <!-- 检索脉动状态条（进行中）或平滑折叠摘要（完成后） -->
            <div v-if="turn.streaming && turn.currentHint" class="finder-shimmer-strip" role="status">
              <span class="finder-status-dot is-ready dot-pulse" aria-hidden="true"></span>
              <span class="truncate">{{ turn.currentHint }}</span>
            </div>
            <div v-else-if="turn.statusSummary" class="space-y-1.5">
              <button
                type="button"
                class="finder-summary-pill"
                :aria-expanded="Boolean(turn.hintsExpanded)"
                @click="turn.hintsExpanded = !turn.hintsExpanded"
              >
                <span>{{ turn.statusSummary }}</span>
                <span v-if="turn.hints.length" class="text-micro">{{ turn.hintsExpanded ? '收起' : '展开过程' }}</span>
              </button>
              <ul
                v-if="turn.hintsExpanded && turn.hints.length"
                class="pl-3 space-y-1 text-xs text-ink-3 list-disc list-inside"
              >
                <li v-for="(step, idx) in turn.hints" :key="idx">{{ step }}</li>
              </ul>
            </div>

            <!-- AI 自然语言回复正文 -->
            <p v-if="turn.text" class="finder-assistant-text">{{ turn.text }}</p>

            <!-- 卡片操作后的对话内跟进动作按钮 -->
            <div v-if="turn.followup" class="flex flex-wrap items-center gap-2">
              <template v-if="turn.followup.kind === 'saved' && turn.followup.itemId">
                <button
                  type="button"
                  class="btn btn-finder-luminous btn-sm"
                  :disabled="modelImportActive"
                  @click="openSavedItemInstallConfirm(turn.followup.itemId, turn.followup.title)"
                >
                  立即停服并安装
                </button>
                <button
                  type="button"
                  class="btn btn-outline btn-sm"
                  @click="openOverlay('staging')"
                >
                  打开权重库
                </button>
              </template>
              <template v-else-if="turn.followup.kind === 'installed' && turn.followup.modelId">
                <button
                  v-if="turn.followup.modelId !== currentModelId"
                  type="button"
                  class="btn btn-finder-luminous btn-sm"
                  :disabled="!canSwitch"
                  @click="emit('useModel', turn.followup.modelId)"
                >
                  立即切换此音色
                </button>
                <span v-else class="chip chip-ok">已切换为当前音色</span>
                <button
                  type="button"
                  class="btn btn-outline btn-sm"
                  @click="emit('goCalibrate', turn.followup.modelId)"
                >
                  去 5 s 试音校准
                </button>
              </template>
              <template v-else-if="turn.followup.kind === 'install_failed' && turn.followup.canLowerTier">
                <button
                  type="button"
                  class="btn btn-finder-luminous btn-sm"
                  :disabled="modelImportActive"
                  @click="retryLowerTier"
                >
                  切轻量档位重试
                </button>
              </template>
            </div>

            <!-- 磨砂微光候选音色卡片 -->
            <div v-if="turn.cards.length" class="finder-card-grid">
              <article
                v-for="(card, cIdx) in turn.cards"
                :key="card.candidate_id || card.item_id || `${turn.id}-card-${cIdx}`"
                class="finder-candidate-card"
              >
                <div class="flex items-start gap-3 min-w-0">
                  <div class="finder-card-avatar">
                    <img
                      v-if="cardAvatarUrl(card)"
                      :src="cardAvatarUrl(card)!"
                      :alt="`${card.title} 预览图`"
                      class="w-full h-full object-cover"
                      loading="lazy"
                      decoding="async"
                      @error="markAvatarFailed(`card:${card.candidate_id ?? card.item_id ?? card.title}`)"
                    >
                    <svg v-else class="w-5 h-5" aria-hidden="true" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" viewBox="0 0 24 24">
                      <path d="M9 18V5l12-2v13"/>
                      <circle cx="6" cy="18" r="3"/>
                      <circle cx="18" cy="16" r="3"/>
                    </svg>
                  </div>

                  <div class="min-w-0 flex-1 space-y-1">
                    <div class="flex items-start justify-between gap-2">
                      <h4 class="text-[15px] font-extrabold text-ink leading-snug break-words">{{ card.title }}</h4>
                      <span v-if="card.installed" class="chip chip-info shrink-0">已安装</span>
                    </div>

                    <div class="flex flex-wrap items-center gap-1.5 text-xs">
                      <span v-if="card.source_name || card.source_id" class="chip chip-muted">
                        {{ card.source_name || card.source_id }}
                      </span>
                      <span v-if="card.license" class="chip chip-muted">{{ card.license }}</span>
                      <span v-if="card.size_bytes != null && card.size_bytes > 0" class="font-mono text-ink-3">
                        {{ formatBytes(card.size_bytes) }}
                      </span>
                      <span v-if="card.preflight_ok === true" class="chip chip-ok">可用</span>
                      <span v-else-if="card.preflight_ok === false" class="chip chip-err">不兼容</span>
                      <a
                        v-if="isSafeExternalUrl(card.page_url)"
                        :href="card.page_url!"
                        target="_blank"
                        rel="noopener noreferrer"
                        class="link-muted text-xs underline underline-offset-2 ml-auto"
                      >
                        查看来源
                      </a>
                    </div>
                  </div>
                </div>

                <p v-if="card.summary" class="text-sm text-ink-2 leading-relaxed">{{ card.summary }}</p>

                <div class="flex flex-wrap items-center gap-2 mt-auto pt-2 border-t border-edge-soft">
                  <template v-if="card.candidate_id">
                    <template v-if="submittedCandidates[card.candidate_id]?.state === 'active'">
                      <button type="button" class="btn btn-finder-luminous btn-sm flex-1" disabled>
                        正在下载整理…
                      </button>
                    </template>
                    <template v-else-if="submittedCandidates[card.candidate_id]?.state === 'installing'">
                      <button type="button" class="btn btn-finder-luminous btn-sm flex-1" disabled>
                        正在本机适配安装…
                      </button>
                    </template>
                    <template v-else-if="submittedCandidates[card.candidate_id]?.state === 'saved' && submittedCandidates[card.candidate_id]?.itemId">
                      <button
                        type="button"
                        class="btn btn-finder-luminous btn-sm flex-1"
                        :disabled="modelImportActive"
                        @click="openSavedItemInstallConfirm(submittedCandidates[card.candidate_id].itemId!, card.title)"
                      >
                        已存入 · 安装为模型
                      </button>
                      <button
                        type="button"
                        class="btn btn-outline btn-sm"
                        @click="openOverlay('staging')"
                      >
                        权重库
                      </button>
                    </template>
                    <template v-else>
                      <button
                        type="button"
                        class="btn btn-finder-luminous btn-sm flex-1"
                        :disabled="Boolean(activeDownload) || modelImportActive"
                        @click="openCardConfirm(card, 'download_and_install')"
                      >
                        下载并安装
                      </button>
                      <button
                        type="button"
                        class="btn btn-outline btn-sm"
                        :disabled="Boolean(activeDownload)"
                        @click="openCardConfirm(card, 'download_only')"
                      >
                        先存权重库
                      </button>
                    </template>
                  </template>
                  <template v-else-if="card.item_id">
                    <button
                      v-if="card.installed && card.model_id"
                      type="button"
                      class="btn btn-finder-luminous btn-sm flex-1"
                      :disabled="!canSwitch || card.model_id === currentModelId"
                      @click="emit('useModel', card.model_id)"
                    >
                      {{ card.model_id === currentModelId ? '当前使用中' : '立即切换此音色' }}
                    </button>
                    <button
                      v-else
                      type="button"
                      class="btn btn-finder-luminous btn-sm flex-1"
                      :disabled="card.preflight_ok === false || modelImportActive"
                      @click="openCardConfirm(card, 'install_staging')"
                    >
                      安装为模型
                    </button>
                  </template>
                </div>
              </article>
            </div>

            <!-- 3 级写动作提案确认卡片 -->
            <div
              v-for="proposal in turn.proposals"
              :key="proposal.proposal_id"
              class="finder-proposal-card"
              role="region"
              aria-label="操作确认卡片"
            >
              <div class="flex items-center justify-between gap-2">
                <span class="text-sm font-extrabold text-ink">请确认操作</span>
                <span
                  :class="[
                    'chip',
                    proposal.status === 'confirmed' || proposal.status === 'executed' ? 'chip-ok'
                      : proposal.status === 'rejected' ? 'chip-muted' : 'chip-warn',
                  ]"
                >
                  {{
                    proposal.status === 'confirmed' || proposal.status === 'executed' ? '已确认执行'
                      : proposal.status === 'rejected' ? '已取消' : '等待确认'
                  }}
                </span>
              </div>

              <p class="text-sm text-ink leading-relaxed">{{ proposal.summary }}</p>
              <p v-if="proposal.impact" class="text-xs text-ink-2">{{ proposal.impact }}</p>

              <ul v-if="proposal.items.length" class="space-y-1 rounded-lg bg-surface/75 border border-edge-soft px-3 py-2 text-sm">
                <li v-for="item in proposal.items" :key="item.id" class="flex items-center justify-between gap-2">
                  <span class="font-bold text-ink truncate">{{ item.label }}</span>
                  <span v-if="item.detail" class="text-xs text-ink-3 shrink-0">{{ item.detail }}</span>
                </li>
              </ul>

              <label
                v-if="proposal.status === 'pending' && proposal.action_type === 'install_models'"
                class="flex items-start gap-2 text-sm text-ink-2 cursor-pointer"
              >
                <input
                  v-model="proposalCompliance[proposal.proposal_id]"
                  type="checkbox"
                  class="mt-0.5 accent-[color:var(--state-ok)]"
                >
                <span>我确认所选权重仅用于个人设备自用，并知晓安装期间会短暂暂停语音服务。</span>
              </label>

              <div v-if="proposal.status === 'pending'" class="flex items-center justify-end gap-2">
                <button
                  type="button"
                  class="btn btn-outline btn-sm"
                  :disabled="Boolean(proposalBusy[proposal.proposal_id])"
                  @click="rejectProposal(proposal)"
                >
                  取消
                </button>
                <button
                  type="button"
                  :class="['btn btn-sm', proposal.action_type === 'delete_staging' ? 'btn-danger' : 'btn-finder-luminous']"
                  :disabled="
                    Boolean(proposalBusy[proposal.proposal_id])
                    || (proposal.action_type === 'install_models' && !proposalCompliance[proposal.proposal_id])
                  "
                  @click="confirmProposal(proposal)"
                >
                  {{ proposalBusy[proposal.proposal_id] ? '处理中…' : '确认执行' }}
                </button>
              </div>
            </div>
          </div>
        </template>
      </template>
    </div>

    <!-- 底部极简输入栏 -->
    <form class="finder-composer" @submit.prevent="sendPrompt()">
      <div class="finder-composer-box">
        <label for="finder-chat-input" class="sr-only">输入想寻找的音色描述</label>
        <textarea
          id="finder-chat-input"
          v-model="draft"
          rows="1"
          class="finder-composer-input"
          placeholder="描述想要的音色风格，或让 AI 整理已保存权重…"
          :disabled="composerDisabled"
          @keydown="onComposerKeydown"
        />
        <button
          v-if="streaming"
          type="button"
          class="btn btn-outline btn-sm shrink-0"
          @click="stopStreaming"
        >
          停止
        </button>
        <button
          v-else
          type="submit"
          class="btn btn-finder-luminous btn-sm shrink-0"
          :disabled="composerDisabled || !draft.trim()"
        >
          发送
        </button>
      </div>
    </form>

    <!-- 顶角轻弹层 1/2/3：权重库 / 历史 / 设置（Teleport 至 body 顶层） -->
    <Teleport to="body">
      <div
        v-if="activeOverlay"
        class="finder-drawer-backdrop"
        @click.self="closeOverlay"
      >
        <div
          ref="drawerRef"
          tabindex="-1"
          class="finder-drawer-panel outline-none"
          role="dialog"
          aria-modal="true"
          :aria-label="activeOverlay === 'staging' ? '权重库' : activeOverlay === 'history' ? '历史对话' : 'AI 找音色设置'"
        >
          <div class="finder-drawer-header">
            <h3 class="text-sm font-extrabold text-ink">
              {{ activeOverlay === 'staging' ? '权重库' : activeOverlay === 'history' ? '历史对话' : '找音色设置' }}
            </h3>
            <button
              type="button"
              class="icon-button"
              aria-label="关闭弹层"
              @click="closeOverlay"
            >
              <svg class="w-4 h-4" aria-hidden="true" fill="none" stroke="currentColor" stroke-width="2" viewBox="0 0 24 24">
                <path d="M18 6 6 18"/><path d="m6 6 12 12"/>
              </svg>
            </button>
          </div>

          <div class="finder-drawer-body space-y-4">
            <AlertBanner
              v-if="isYieldedForImport"
              tone="warn"
              message="音色安装与本机适配进行中，完成后将自动恢复检索与权重库操作。"
            />
            <AlertBanner :message="overlayError" dismissible @dismiss="overlayError = ''" />

            <!-- 弹层 1：权重库 -->
            <template v-if="activeOverlay === 'staging'">
              <div class="rounded-xl border border-edge bg-surface p-3 space-y-2">
                <div class="flex items-center justify-between gap-2 text-xs">
                  <span class="font-bold text-ink">已用配额</span>
                  <span class="font-mono text-ink-2 tabular-nums">
                    {{ formatBytes(staging.used_bytes) }}
                    <template v-if="staging.max_bytes > 0"> / {{ formatBytes(staging.max_bytes) }}</template>
                  </span>
                </div>
                <div class="finder-ribbon-track">
                  <div class="finder-ribbon-fill" :style="{ width: `${quotaPercent}%` }"></div>
                </div>
                <div class="flex flex-wrap items-center justify-between gap-2 pt-1">
                  <button
                    type="button"
                    class="btn btn-outline btn-sm"
                    :disabled="stagingLoading"
                    @click="refreshStaging(false)"
                  >
                    <RefreshIcon :spinning="stagingLoading" size-class="w-3.5 h-3.5" />
                    <span>刷新</span>
                  </button>
                  <button
                    v-if="installedStagingItems.length"
                    type="button"
                    class="btn btn-outline btn-sm"
                    :disabled="cleanupBusy"
                    @click="cleanupInstalledStaging"
                  >
                    {{ cleanupBusy ? '清理中…' : `清理已安装原件（${installedStagingItems.length}）` }}
                  </button>
                </div>
              </div>

              <div v-if="!staging.items.length" class="rounded-xl border border-edge bg-surface px-4 py-8 text-center text-xs text-ink-3">
                权重库为空，检索到喜欢的音色后可先保存到这里。
              </div>

              <ul v-else class="space-y-2.5 list-none">
                <li
                  v-for="item in staging.items"
                  :key="item.item_id"
                  class="rounded-xl border border-edge bg-surface p-3 space-y-2.5"
                >
                  <div class="flex items-start gap-2.5 min-w-0">
                    <div class="finder-card-avatar">
                      <img
                        v-if="item.has_avatar && !failedAvatars[`stg:${item.item_id}`]"
                        :src="finderStagingAvatarUrl(item.item_id, item.avatar_version)"
                        :alt="`${item.display_name} 预览图`"
                        class="w-full h-full object-cover"
                        loading="lazy"
                        decoding="async"
                        @error="markAvatarFailed(`stg:${item.item_id}`)"
                      >
                      <svg v-else class="w-4 h-4" aria-hidden="true" fill="none" stroke="currentColor" stroke-width="1.8" viewBox="0 0 24 24">
                        <path d="M9 18V5l12-2v13"/><circle cx="6" cy="18" r="3"/><circle cx="18" cy="16" r="3"/>
                      </svg>
                    </div>
                    <div class="min-w-0 flex-1 space-y-1">
                      <div class="flex items-center gap-1.5 min-w-0">
                        <span class="text-xs font-extrabold text-ink truncate">{{ item.display_name }}</span>
                        <span :class="['chip shrink-0', stagingItemPreflightBadge(item).cls]">
                          {{ stagingItemPreflightBadge(item).text }}
                        </span>
                        <span v-if="item.installed" class="chip chip-info shrink-0">已安装</span>
                      </div>
                      <div class="flex flex-wrap items-center gap-1.5 text-micro text-ink-3">
                        <span v-if="item.source_name || item.source_id">{{ item.source_name || item.source_id }}</span>
                        <span v-if="item.license">· {{ item.license }}</span>
                        <span class="font-mono">· {{ formatBytes(item.total_bytes) }}</span>
                      </div>
                    </div>
                  </div>
                  <div class="flex items-center gap-2 pt-1.5 border-t border-edge-soft">
                    <button
                      type="button"
                      class="btn btn-finder-luminous btn-sm flex-1"
                      :disabled="isStagingItemIncompatible(item) || modelImportActive"
                      @click="openStagingInstallConfirm(item)"
                    >
                      安装为模型
                    </button>
                    <button
                      type="button"
                      class="btn btn-outline btn-sm"
                      :disabled="Boolean(stagingItemBusy[item.item_id])"
                      @click="deleteStagingItem(item)"
                    >
                      {{ stagingItemBusy[item.item_id] ? '删除中…' : '删除原件' }}
                    </button>
                  </div>
                </li>
              </ul>
            </template>

            <!-- 弹层 2：历史对话（按需加载） -->
            <template v-else-if="activeOverlay === 'history'">
              <p class="text-xs text-ink-3">每次进入页面均以全新空白对话开始，可在此按需恢复过往记录。</p>
              <div v-if="sessionsLoading" class="py-8 text-center text-xs text-ink-3">正在读取历史记录…</div>
              <div v-else-if="!sessions.length" class="rounded-xl border border-edge bg-surface px-4 py-8 text-center text-xs text-ink-3">
                暂无历史对话记录
              </div>
              <ul v-else class="space-y-2 list-none">
                <li
                  v-for="item in sessions"
                  :key="item.session_id"
                  class="rounded-xl border border-edge bg-surface p-3 flex items-center gap-2"
                >
                  <button
                    type="button"
                    class="flex-1 min-w-0 text-left bg-transparent border-0 p-0 cursor-pointer"
                    :aria-label="`恢复历史 ${item.title || '未命名对话'}`"
                    @click="openSession(item)"
                  >
                    <p class="text-xs font-extrabold text-ink truncate">{{ item.title || '未命名对话' }}</p>
                    <p class="text-micro text-ink-3 mt-0.5">
                      {{ item.message_count }} 条消息
                      <template v-if="item.updated_at"> · {{ item.updated_at }}</template>
                    </p>
                  </button>
                  <button
                    type="button"
                    class="btn btn-outline btn-sm shrink-0"
                    :aria-label="`删除历史 ${item.title}`"
                    @click="removeSession(item)"
                  >
                    删除
                  </button>
                </li>
              </ul>
            </template>

            <!-- 弹层 3：设置（BYOK 接口、可选站点令牌、数据源开关） -->
            <template v-else-if="activeOverlay === 'settings'">
              <form class="space-y-4" @submit.prevent="saveSettings">
                <div class="space-y-3">
                  <h4 class="text-xs font-extrabold text-ink uppercase tracking-wider">云端大模型接口（自带密钥）</h4>
                  <div>
                    <label for="finder-base-url" class="form-label mb-1">Base URL</label>
                    <input
                      id="finder-base-url"
                      v-model="settingsBaseUrl"
                      type="url"
                      class="field w-full px-3 py-2 text-xs"
                      placeholder="https://api.openai.com/v1"
                      autocomplete="off"
                    >
                  </div>
                  <div>
                    <label for="finder-model" class="form-label mb-1">Model</label>
                    <input
                      id="finder-model"
                      v-model="settingsModel"
                      type="text"
                      class="field w-full px-3 py-2 text-xs"
                      placeholder="gpt-4o-mini"
                      autocomplete="off"
                    >
                  </div>
                  <div>
                    <div class="flex items-center justify-between gap-2 mb-1">
                      <label for="finder-api-key" class="form-label">API Key</label>
                      <div v-if="config?.api_key_configured && !settingsClearApiKey" class="flex items-center gap-1.5">
                        <span class="chip chip-ok">{{ config.api_key_hint || '已配置' }}</span>
                        <button
                          type="button"
                          class="link-muted text-micro"
                          @click="settingsClearApiKey = true; settingsApiKey = ''"
                        >
                          清除密钥
                        </button>
                      </div>
                      <span v-else-if="settingsClearApiKey" class="chip chip-warn">保存后将清除</span>
                    </div>
                    <input
                      id="finder-api-key"
                      v-model="settingsApiKey"
                      type="password"
                      class="field w-full px-3 py-2 text-xs font-mono"
                      :placeholder="config?.api_key_configured && !settingsClearApiKey ? '留空保持当前密钥，或输入新密钥覆盖' : 'sk-...'"
                      autocomplete="new-password"
                      @input="settingsClearApiKey = false"
                    >
                  </div>
                </div>

                <div class="space-y-2.5 pt-3 border-t border-edge-soft">
                  <h4 class="text-xs font-extrabold text-ink uppercase tracking-wider">可选社区令牌</h4>
                  <div v-for="slot in tokenSlotEntries" :key="slot.slot" class="space-y-1">
                    <div class="flex items-center justify-between gap-2">
                      <label :for="`finder-token-${slot.slot}`" class="form-label">{{ slot.label }}</label>
                      <div v-if="config?.token_slots?.[slot.slot]?.configured && !settingsTokenClears[slot.slot]" class="flex items-center gap-1.5">
                        <span class="chip chip-ok">{{ config.token_slots[slot.slot].hint || '已配置' }}</span>
                        <button
                          type="button"
                          class="link-muted text-micro"
                          @click="settingsTokenClears[slot.slot] = true; settingsTokenInputs[slot.slot] = ''"
                        >
                          清除
                        </button>
                      </div>
                      <span v-else-if="settingsTokenClears[slot.slot]" class="chip chip-warn">保存后清除</span>
                    </div>
                    <input
                      :id="`finder-token-${slot.slot}`"
                      v-model="settingsTokenInputs[slot.slot]"
                      type="password"
                      class="field w-full px-3 py-2 text-xs font-mono"
                      :placeholder="config?.token_slots?.[slot.slot]?.configured && !settingsTokenClears[slot.slot] ? '留空保持当前令牌' : slot.placeholder"
                      autocomplete="new-password"
                      @input="settingsTokenClears[slot.slot] = false"
                    >
                  </div>
                </div>

                <div class="space-y-2.5 pt-3 border-t border-edge-soft">
                  <div class="flex items-center justify-between gap-2">
                    <h4 class="text-xs font-extrabold text-ink uppercase tracking-wider">公开数据源</h4>
                    <button
                      type="button"
                      class="btn btn-outline btn-sm"
                      :disabled="sourcesLoading"
                      @click="reloadSources"
                    >
                      <RefreshIcon :spinning="sourcesLoading" size-class="w-3.5 h-3.5" />
                      <span>刷新数据源</span>
                    </button>
                  </div>
                  <div v-if="!sources.length" class="text-xs text-ink-3">暂无可用数据源</div>
                  <ul v-else class="space-y-1.5 list-none">
                    <li
                      v-for="src in sources"
                      :key="src.name"
                      class="rounded-xl border border-edge bg-surface px-3 py-2 flex items-center justify-between gap-2"
                    >
                      <label class="flex items-center gap-2 text-xs font-bold text-ink cursor-pointer min-w-0 flex-1">
                        <input
                          type="checkbox"
                          :checked="settingsEnabledSources.includes(src.name)"
                          class="accent-[color:var(--state-ok)]"
                          @change="toggleSourceEnabled(src.name)"
                        >
                        <span class="truncate">{{ src.display_name }}</span>
                      </label>
                      <span class="chip chip-muted shrink-0">{{ sourceKindLabel(src.asset_kinds) }}</span>
                    </li>
                  </ul>
                </div>

                <div class="flex items-center justify-end gap-2 pt-2 border-t border-edge-soft">
                  <button type="button" class="btn btn-outline btn-md" :disabled="settingsSaving" @click="closeOverlay">
                    取消
                  </button>
                  <button type="submit" class="btn btn-finder-luminous btn-md" :disabled="settingsSaving">
                    {{ settingsSaving ? '保存中…' : '保存设置' }}
                  </button>
                </div>
              </form>
            </template>
          </div>
        </div>
      </div>
    </Teleport>

    <!-- 合规自用与停服安装二次确认弹窗（Teleport 至 body 顶层） -->
    <Teleport to="body">
      <div
        v-if="confirmAction"
        class="modal-backdrop"
        @click.self="!confirmBusy && (confirmAction = null)"
      >
        <div
          ref="confirmDialogRef"
          tabindex="-1"
          class="modal-panel card p-5 space-y-4 outline-none"
          role="dialog"
          aria-modal="true"
          aria-label="确认下载与安装"
        >
          <div class="space-y-1.5">
            <h3 class="text-base font-extrabold text-ink">
              {{
                confirmAction.mode === 'download_only' ? '确认保存到权重库'
                  : confirmAction.mode === 'download_and_install' ? '确认下载并安装音色'
                    : '确认安装为本机音色'
              }}
            </h3>
            <p class="text-xs text-ink-2 leading-relaxed">
              <template v-if="confirmAction.mode === 'download_only'">
                文件将保存到设备权重库，不会中断当前实时音频与变声服务。
              </template>
              <template v-else>
                安装与本机适配期间将短暂暂停实时音频与变声服务，完成后自动恢复并载入角色列表。
              </template>
            </p>
          </div>

          <dl class="rounded-xl bg-subtle/70 border border-edge p-3 text-xs space-y-1.5">
            <div class="flex justify-between gap-2">
              <dt class="text-ink-3 shrink-0">音色名称</dt>
              <dd class="font-bold text-ink truncate">{{ confirmAction.title }}</dd>
            </div>
            <div v-if="confirmAction.source" class="flex justify-between gap-2">
              <dt class="text-ink-3 shrink-0">公开来源</dt>
              <dd class="text-ink truncate">{{ confirmAction.source }}</dd>
            </div>
            <div v-if="confirmAction.license" class="flex justify-between gap-2">
              <dt class="text-ink-3 shrink-0">开源协议</dt>
              <dd class="text-ink truncate">{{ confirmAction.license }}</dd>
            </div>
            <div v-if="confirmAction.sizeBytes != null && confirmAction.sizeBytes > 0" class="flex justify-between gap-2">
              <dt class="text-ink-3 shrink-0">文件大小</dt>
              <dd class="font-mono text-ink">{{ formatBytes(confirmAction.sizeBytes) }}</dd>
            </div>
          </dl>

          <label class="flex items-start gap-2 text-xs text-ink-2 cursor-pointer leading-relaxed">
            <input
              v-model="complianceChecked"
              type="checkbox"
              class="mt-0.5 accent-[color:var(--state-ok)]"
            >
            <span>我确认该音色权重仅用于个人设备自用，并自行承担来源与版权合规责任。</span>
          </label>

          <div class="flex items-center justify-end gap-2">
            <button type="button" class="btn btn-outline btn-md" :disabled="confirmBusy" @click="confirmAction = null">
              取消
            </button>
            <button
              type="button"
              class="btn btn-finder-luminous btn-md"
              :disabled="!complianceChecked || confirmBusy"
              @click="executeConfirmedAction"
            >
              {{
                confirmBusy ? '提交中…'
                  : confirmAction.mode === 'download_only' ? '确认保存'
                    : confirmAction.mode === 'download_and_install' ? '确认下载并安装'
                      : '确认停服并安装'
              }}
            </button>
          </div>
        </div>
      </div>
    </Teleport>
  </div>
</template>
