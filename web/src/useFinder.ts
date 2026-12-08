import { computed, ref, watch, type ComputedRef, type InjectionKey, type Ref } from 'vue';
import {
  ApiError,
  client,
  streamFinderChat,
  streamFinderSession,
  type FinderConfigPatch,
} from './api';
import {
  isModelImportStateActive,
  type FinderActionProposal,
  type FinderCard,
  type FinderChatEvent,
  type FinderConfig,
  type FinderDownloadProgress,
  type FinderSessionDetail,
  type FinderSessionSummary,
  type FinderSource,
  type FinderStagingData,
  type FinderStagingItem,
  type ModelEntry,
  type ModelImportHistoryRecord,
  type ModelImportStatus,
} from './contracts';
import {
  FINDER_MAX_TOOL_STEPS_MAX,
  FINDER_MAX_TOOL_STEPS_MIN,
  MODEL_IMPORT_FAILURE_CLASS_GUIDANCE,
  activeImportStageLabel,
  formatBytes,
  resolveCurrentModelId,
  sanitizeFinderError,
  sanitizeFinderHint,
} from './models';

export interface FinderStoreDeps {
  models: Ref<ModelEntry[]>;
  activeModelId: ComputedRef<string>;
  modelImport: ComputedRef<ModelImportStatus | null>;
  modelImportActive: ComputedRef<boolean>;
  fileConversionActive?: ComputedRef<boolean>;
  notify: (message: string) => void;
  refreshModels: () => Promise<void>;
}

export interface TaskFollowup {
  kind: 'saved' | 'installed' | 'install_failed';
  title: string;
  itemId?: string | null;
  modelId?: string | null;
  canLowerTier?: boolean;
}

export interface CandidateTaskState {
  mode: 'download_and_install' | 'download_only';
  state: 'active' | 'saved' | 'installing' | 'failed';
  itemId?: string | null;
  title: string;
}

export interface ChatTurn {
  id: string;
  role: 'user' | 'assistant';
  text: string;
  status?: string | null;
  error?: string | null;
  streaming?: boolean;
  currentHint?: string;
  hints: string[];
  hintsExpanded?: boolean;
  statusSummary?: string | null;
  cards: FinderCard[];
  proposals: FinderActionProposal[];
  followup?: TaskFollowup | null;
}

export interface ConfirmAction {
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

export interface FinderSourceGroup {
  key: string;
  label: string;
  sources: FinderSource[];
}

export const PROMPT_CHIPS: ReadonlyArray<{ label: string; prompt: string }> = [
  { label: '温柔清亮女声', prompt: '帮我找一个温柔清亮的女声音色' },
  { label: '沉稳磁性男声', prompt: '帮我找一个沉稳磁性的男声音色' },
  { label: '元气动漫声线', prompt: '帮我找一个元气活泼的动漫风格声线' },
  { label: '看看我保存的权重', prompt: '看看我权重库里已经保存了哪些音色权重' },
];

export const KNOWN_TOKEN_SLOT_META: Record<string, { label: string; placeholder: string }> = {
  hf_token: { label: 'Hugging Face 令牌（可选）', placeholder: '仅在限流或受限仓库时填写' },
  github_token: { label: 'GitHub 令牌（可选）', placeholder: '提高公开仓库检索频率上限' },
  modelscope_token: { label: 'ModelScope 令牌（可选）', placeholder: '可选公开社区访问令牌' },
};

export const FINDER_SESSION_STORAGE_KEY = 'mozart-finder-session-id';
const DOWNLOAD_POLL_MS = 1200;
const DOWNLOAD_POLL_MAX_BACKOFF_MS = 10000;
const DOWNLOAD_POLL_MAX_ERRORS = 8;
const INSTALL_CONTINUATION_RETRY_DELAYS_MS = [1500, 3000] as const;

function readSavedSessionId(): string | null {
  if (typeof localStorage === 'undefined') return null;
  try {
    const val = localStorage.getItem(FINDER_SESSION_STORAGE_KEY)?.trim();
    return val || null;
  } catch (err) {
    if (err instanceof DOMException && err.name === 'SecurityError') return null;
    throw err;
  }
}

function writeSavedSessionId(id: string | null) {
  if (typeof localStorage === 'undefined') return;
  try {
    if (id) localStorage.setItem(FINDER_SESSION_STORAGE_KEY, id);
    else localStorage.removeItem(FINDER_SESSION_STORAGE_KEY);
  } catch (err) {
    if (err instanceof DOMException && (err.name === 'SecurityError' || err.name === 'QuotaExceededError')) return;
    throw err;
  }
}

function dedupeAdjacentHints(hints: readonly string[]): string[] {
  const out: string[] = [];
  for (const raw of hints) {
    const clean = sanitizeFinderHint(raw);
    if (clean && out[out.length - 1] !== clean) {
      out.push(clean);
    }
  }
  return out;
}

function mergeCards(existing: FinderCard[], incoming: readonly FinderCard[]): FinderCard[] {
  if (!incoming.length) return existing;
  const next = [...existing];
  for (const card of incoming) {
    const idx = next.findIndex(item =>
      (card.candidate_id && item.candidate_id === card.candidate_id)
      || (card.item_id && item.item_id === card.item_id),
    );
    if (idx >= 0) next[idx] = { ...next[idx], ...card };
    else next.push({ ...card });
  }
  return next;
}

function mergeProposal(existing: FinderActionProposal[], incoming: FinderActionProposal): FinderActionProposal[] {
  const idx = existing.findIndex(item => item.proposal_id === incoming.proposal_id);
  if (idx >= 0) {
    const next = [...existing];
    next[idx] = { ...next[idx], ...incoming };
    return next;
  }
  return [...existing, { ...incoming }];
}

function isTransientPollError(err: unknown): boolean {
  if (!(err instanceof ApiError)) return false;
  return (
    err.code === 'NetworkUnavailable'
    || err.code === 'UpstreamUnavailable'
    || err.code === 'BadGateway'
    || err.code === 'GatewayTimeout'
    || err.code === 'Busy'
    || err.httpStatus >= 500
    || err.httpStatus === 0
  );
}

export function useFinder(deps: FinderStoreDeps) {
  const config = ref<FinderConfig | null>(null);
  const configLoading = ref(false);
  const finderDisabled = ref(false);
  const staging = ref<FinderStagingData>({
    items: [],
    used_bytes: 0,
    max_bytes: 0,
    orphan_download_bytes: 0,
    import_active: false,
    active_session_id: null,
    download: null,
  });
  const stagingLoading = ref(false);
  const sources = ref<FinderSource[]>([]);
  const sourcesLoading = ref(false);
  const sessions = ref<FinderSessionSummary[]>([]);
  const sessionsLoading = ref(false);
  const activeServerSessionId = ref<string | null>(null);
  const importHistory = ref<ModelImportHistoryRecord[]>([]);
  const importHistoryLoading = ref(false);
  const importHistoryError = ref('');

  const sessionId = ref<string | null>(null);
  const activeRunId = ref<string | null>(null);
  const lastEventSeq = ref(0);
  const messages = ref<ChatTurn[]>([]);
  const draft = ref('');
  const streaming = ref(false);
  const bannerError = ref('');
  const scrollVersion = ref(0);

  const activeOverlay = ref<'staging' | 'history' | 'settings' | null>(null);
  const overlayError = ref('');
  const confirmAction = ref<ConfirmAction | null>(null);
  const complianceChecked = ref(false);
  const confirmBusy = ref(false);
  const proposalCompliance = ref<Record<string, boolean>>({});
  const proposalBusy = ref<Record<string, boolean>>({});
  const stagingItemBusy = ref<Record<string, boolean>>({});
  const cleanupBusy = ref(false);
  const cleanupOrphansBusy = ref(false);

  // 设置表单状态（密钥只写不回读，绝不回填明文）
  const settingsBaseUrl = ref('');
  const settingsModel = ref('');
  const settingsApiKey = ref('');
  const settingsClearApiKey = ref(false);
  const settingsMaxToolSteps = ref(0);
  const settingsTokenInputs = ref<Record<string, string>>({});
  const settingsTokenClears = ref<Record<string, boolean>>({});
  const settingsEnabledSources = ref<string[]>([]);
  const settingsSaving = ref(false);

  // 下载/安装衔接跟踪
  const lastInstalledItemId = ref<string | null>(null);
  const associatedInstallSessionId = ref<string | null>(null);
  const localInstallPending = ref(false);
  const dismissedImportJobId = ref<string | null>(null);
  const failedAvatars = ref<Record<string, boolean>>({});
  const submittedCandidates = ref<Record<string, CandidateTaskState>>({});
  const completedDownload = ref<{ itemId: string; title: string } | null>(null);
  const activeTaskTurnId = ref<string | null>(null);
  const activeTaskMode = ref<'download_and_install' | 'download_only' | 'install_staging' | null>(null);
  const activeTaskTitle = ref('');
  const activeTaskCandidateId = ref<string | null>(null);

  let disposed = false;
  let initialized = false;
  let explicitBlankChat = false;
  let userMutatedSession = false;
  let chatAbort: AbortController | null = null;
  let downloadPollTimer: ReturnType<typeof setTimeout> | undefined;
  let downloadPollErrors = 0;
  let installSyncTimer: ReturnType<typeof setTimeout> | undefined;
  let installSyncToken = 0;
  let turnCounter = 0;
  const handledHandoffRuns = new Set<string>();
  const handledImportJobs = new Set<string>();

  function nextTurnId() {
    turnCounter += 1;
    return `turn-${turnCounter}`;
  }

  function bumpScroll() {
    scrollVersion.value += 1;
  }

  function showNotice(text: string) {
    if (text && !disposed) deps.notify(text);
  }

  function setSessionId(next: string | null) {
    sessionId.value = next;
    if (next) {
      explicitBlankChat = false;
      writeSavedSessionId(next);
    }
  }

  const currentModelId = computed(() => resolveCurrentModelId(deps.models.value, deps.activeModelId.value));
  const activeDownload = computed(() => (staging.value.download?.active ? staging.value.download : null));
  const isCuratingHandoff = computed(() => {
    const dl = staging.value.download;
    return Boolean(dl && !dl.active && dl.stage === 'downloaded' && dl.handoff_status === 'running');
  });
  const curatingDownload = computed(() => (isCuratingHandoff.value ? staging.value.download : null));
  const failedHandoffDownload = computed(() => {
    const dl = staging.value.download;
    if (!dl || dl.active || dl.stage !== 'downloaded') return null;
    if (dl.handoff_status !== 'failed' && dl.handoff_status !== 'cancelled') return null;
    if (!dl.downloaded_files.length) return null;
    if (dl.item_id && staging.value.items.some(item => item.item_id === dl.item_id)) return null;
    return dl;
  });
  const failedHandoffErrorText = computed(() => {
    const dl = failedHandoffDownload.value;
    if (!dl) return '';
    if (dl.handoff_error) return sanitizeFinderError(dl.handoff_error);
    return dl.handoff_status === 'cancelled'
      ? '自动检查与整理已停止'
      : '自动检查与整理未能完成，请稍后重试';
  });
  const isConversing = computed(() => streaming.value || isCuratingHandoff.value);
  const stagingCount = computed(() => staging.value.items.length);
  const orphanDownloadBytes = computed(() => staging.value.orphan_download_bytes ?? 0);
  const installedStagingItems = computed(() => staging.value.items.filter(item => item.installed));
  const quotaPercent = computed(() => {
    if (!staging.value.max_bytes || staging.value.max_bytes <= 0) return 0;
    return Math.min(100, Math.round((staging.value.used_bytes / staging.value.max_bytes) * 100));
  });

  // 模型编译期间允许继续对话、查看历史和设置，仅冻结新下载与并发安装；文件转换期间仅阻塞需要停服安装的入口。
  const importFrozen = computed(() =>
    deps.modelImportActive.value
    || Boolean(staging.value.import_active)
    || localInstallPending.value,
  );
  const fileConversionActive = computed(() => Boolean(deps.fileConversionActive?.value));
  const installBlocked = computed(() => importFrozen.value || fileConversionActive.value);

  const sortedSources = computed(() =>
    [...sources.value].sort((a, b) => ((a.priority ?? 50) - (b.priority ?? 50)) || a.name.localeCompare(b.name)),
  );

  const groupedSources = computed<FinderSourceGroup[]>(() => {
    const list = sortedSources.value;
    if (!list.length) return [];
    const hasRegion = list.some(src => Boolean(src.region));
    if (!hasRegion) {
      return [{ key: 'all', label: '公开数据源', sources: list }];
    }
    const domestic = list.filter(src => src.region === 'domestic');
    const global = list.filter(src => src.region !== 'domestic');
    const groups: FinderSourceGroup[] = [];
    if (domestic.length) groups.push({ key: 'domestic', label: '国内首选', sources: domestic });
    if (global.length) groups.push({ key: 'global', label: '国际备选', sources: global });
    return groups;
  });

  const tokenSlotEntries = computed<ReadonlyArray<{ slot: string; label: string; placeholder: string }>>(() => {
    const seen = new Map<string, string | null>();
    for (const src of sortedSources.value) {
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

  const needsApiKeyConfig = computed(() =>
    !finderDisabled.value
    && config.value !== null
    && config.value.enabled
    && !llmReady.value,
  );

  const statusIndicator = computed(() => {
    if (finderDisabled.value || (config.value && !config.value.enabled)) {
      return { cls: '', label: '未启用' };
    }
    if (streaming.value) {
      return { cls: 'is-ready', label: 'AI 处理中' };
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
    || (config.value !== null && !config.value.enabled),
  );

  const importJobKey = computed(() =>
    deps.modelImport.value
      ? `${deps.modelImport.value.job_id ?? ''}:${deps.modelImport.value.state}:${deps.modelImport.value.model_id ?? ''}`
      : '',
  );

  const showImportRibbon = computed(() => {
    const imp = deps.modelImport.value;
    if (!imp || imp.state === 'idle') return false;
    if (isModelImportStateActive(imp.state)) return true;
    return dismissedImportJobId.value !== importJobKey.value;
  });

  const hasDockContent = computed(() =>
    finderDisabled.value
    || importFrozen.value
    || fileConversionActive.value
    || Boolean(bannerError.value)
    || Boolean(activeDownload.value)
    || Boolean(curatingDownload.value)
    || Boolean(failedHandoffDownload.value)
    || Boolean(completedDownload.value)
    || Boolean(showImportRibbon.value && deps.modelImport.value),
  );

  const importStageText = computed(() => {
    const imp = deps.modelImport.value;
    if (!imp) return '';
    if (imp.state === 'completed') return '已完成本机适配并热重载，可直接切换试音';
    if (imp.state === 'cancelling') return '正在取消安装，等待语音服务恢复';
    if (imp.state === 'cancelled') return '安装已取消，语音服务已恢复';
    if (imp.state === 'failed') return '本次安装未能完成，语音服务已按原状恢复';
    return activeImportStageLabel(imp.stage);
  });

  const importFailureGuidance = computed(() => {
    const cls = deps.modelImport.value?.failure_class;
    return cls && cls in MODEL_IMPORT_FAILURE_CLASS_GUIDANCE
      ? MODEL_IMPORT_FAILURE_CLASS_GUIDANCE[cls]
      : null;
  });

  const importFailureDetail = computed(() => sanitizeFinderError(deps.modelImport.value?.error));

  const completedModelEntry = computed(() => {
    const imp = deps.modelImport.value;
    if (!imp || imp.state !== 'completed') return null;
    const targetId = imp.model_id
      ?? imp.batch_results.find(item => item.state === 'completed')?.model_id
      ?? null;
    if (!targetId) return null;
    return deps.models.value.find(item => item.id === targetId && item.exists) ?? null;
  });

  const completedModelId = computed(() => {
    const imp = deps.modelImport.value;
    if (!imp || imp.state !== 'completed') return null;
    return completedModelEntry.value?.id
      ?? imp.model_id
      ?? imp.batch_results.find(item => item.state === 'completed')?.model_id
      ?? null;
  });

  const hasActiveBackgroundWork = computed(() => streaming.value || Boolean(activeDownload.value) || isCuratingHandoff.value);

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
  }

  function clearInstallSyncRetries() {
    installSyncToken += 1;
    clearTimeout(installSyncTimer);
    installSyncTimer = undefined;
  }

  function detachLocalStream() {
    if (chatAbort) {
      chatAbort.abort();
      chatAbort = null;
    }
    streaming.value = false;
  }

  function formatError(err: unknown): string {
    if (err instanceof ApiError) {
      if (err.code === 'Unsupported') {
        finderDisabled.value = true;
      }
      return sanitizeFinderError(err.message, err.code);
    }
    return '操作未能完成，请稍后重试。';
  }

  function stopDownloadPolling() {
    clearTimeout(downloadPollTimer);
    downloadPollTimer = undefined;
  }

  function scheduleDownloadPolling(delayMs = DOWNLOAD_POLL_MS) {
    stopDownloadPolling();
    if (disposed) return;
    downloadPollTimer = setTimeout(() => {
      downloadPollTimer = undefined;
      void refreshStaging(true);
    }, delayMs);
  }

  function hydrateTurnsFromDetail(detail: FinderSessionDetail): ChatTurn[] {
    const nextCandidates = { ...submittedCandidates.value };
    const hydrated: ChatTurn[] = detail.messages.map(msg => {
      const cards = msg.cards ?? [];
      for (const card of cards) {
        if (card.candidate_id && card.state) {
          const mappedState: CandidateTaskState['state'] =
            card.state === 'installing' ? 'installing'
              : card.state === 'saved' || card.state === 'curated' ? 'saved'
                : card.state === 'failed' ? 'failed'
                  : 'active';
          nextCandidates[card.candidate_id] = {
            mode: nextCandidates[card.candidate_id]?.mode ?? 'download_and_install',
            state: mappedState,
            itemId: card.item_id ?? nextCandidates[card.candidate_id]?.itemId ?? null,
            title: card.title,
          };
        }
      }
      return {
        id: msg.id || nextTurnId(),
        role: msg.role,
        text: msg.text,
        status: msg.status ?? null,
        error: msg.error ? sanitizeFinderError(msg.error) : null,
        streaming: false,
        currentHint: '',
        hints: dedupeAdjacentHints(msg.status_hints ?? []),
        hintsExpanded: false,
        statusSummary: msg.status_summary ? sanitizeFinderHint(msg.status_summary) : null,
        cards,
        proposals: msg.proposals ?? [],
        followup: null,
      };
    });
    submittedCandidates.value = nextCandidates;
    return hydrated;
  }

  function applyStreamEvent(
    turn: ChatTurn,
    event: FinderChatEvent,
    state: {
      receivedContent: boolean;
      receivedTerminal: boolean;
      clearPlaceholderOnFirstDelta: boolean;
    },
  ) {
    if (typeof event.seq === 'number' && event.seq > lastEventSeq.value) {
      lastEventSeq.value = event.seq;
    }
    if (event.type === 'session') {
      setSessionId(event.data.session_id);
      if (event.data.run_id) activeRunId.value = event.data.run_id;
    } else if (event.type === 'status_hint') {
      const hint = sanitizeFinderHint(event.data.text);
      turn.currentHint = hint;
      if (!turn.hints.length || turn.hints[turn.hints.length - 1] !== hint) {
        turn.hints.push(hint);
      }
    } else if (event.type === 'text_delta') {
      if (event.data.delta) {
        if (state.clearPlaceholderOnFirstDelta) {
          turn.text = '';
          state.clearPlaceholderOnFirstDelta = false;
        }
        turn.text += event.data.delta;
        state.receivedContent = true;
      }
    } else if (event.type === 'cards') {
      turn.cards = mergeCards(turn.cards, event.data.cards);
      if (event.data.cards.length) state.receivedContent = true;
    } else if (event.type === 'action_proposal') {
      turn.proposals = mergeProposal(turn.proposals, event.data);
      state.receivedContent = true;
    } else if (event.type === 'done') {
      state.receivedTerminal = true;
      if (event.data.session_id) setSessionId(event.data.session_id);
      if (event.data.message && (!turn.text || state.clearPlaceholderOnFirstDelta)) {
        turn.text = event.data.message;
        state.clearPlaceholderOnFirstDelta = false;
        state.receivedContent = true;
      }
      turn.streaming = false;
      turn.currentHint = '';
      turn.status = turn.error ? 'failed' : 'completed';
      const rawSummary = event.data.summary ?? event.data.status_summary;
      const summary = rawSummary ? sanitizeFinderHint(rawSummary) : null;
      turn.statusSummary = summary || turn.statusSummary || (turn.hints.length ? `已完成检索 · ${turn.hints.length} 步` : null);
    } else if (event.type === 'error') {
      state.receivedTerminal = true;
      const clean = sanitizeFinderError(event.data.reason || event.data.code, event.data.code);
      bannerError.value = clean;
      turn.error = clean;
      turn.status = 'failed';
      turn.streaming = false;
      turn.currentHint = '';
    }
    bumpScroll();
  }

  async function syncSessionDetail(targetSessionId: string): Promise<FinderSessionDetail | null> {
    try {
      const detail = await client.finderSession(targetSessionId);
      if (disposed) return null;
      if (sessionId.value && sessionId.value !== targetSessionId) return detail;
      setSessionId(detail.session_id);
      lastEventSeq.value = detail.last_event_seq ?? lastEventSeq.value;
      activeRunId.value = detail.active_run_id ?? null;
      messages.value = hydrateTurnsFromDetail(detail);
      bumpScroll();
      return detail;
    } catch (err) {
      if (!disposed && !(err instanceof ApiError && err.code === 'NotFound')) {
        bannerError.value = formatError(err);
      }
      return null;
    }
  }

  async function attachSessionStream(
    targetSessionId: string,
    options: {
      after?: number;
      runId?: string | null;
      turn: ChatTurn;
      clearPlaceholderOnFirstDelta?: boolean;
      onDone?: () => void;
    },
  ) {
    detachLocalStream();
    const controller = new AbortController();
    chatAbort = controller;
    streaming.value = true;
    setSessionId(targetSessionId);
    if (options.runId !== undefined) activeRunId.value = options.runId;

    const turn = options.turn;
    turn.streaming = true;
    const state = {
      receivedContent: false,
      receivedTerminal: false,
      clearPlaceholderOnFirstDelta: Boolean(options.clearPlaceholderOnFirstDelta),
    };
    let aborted = false;

    try {
      await streamFinderSession(
        targetSessionId,
        event => {
          if (disposed || chatAbort !== controller) return;
          applyStreamEvent(turn, event, state);
        },
        { after: options.after, signal: controller.signal },
      );
    } catch (err) {
      if (disposed || chatAbort !== controller) return;
      if (err instanceof ApiError && err.code === 'Aborted') {
        aborted = true;
      } else {
        const clean = formatError(err);
        bannerError.value = clean;
        turn.error = clean;
        turn.status = 'failed';
      }
    } finally {
      if (!disposed && chatAbort === controller) {
        turn.streaming = false;
        turn.currentHint = '';
        if (!turn.statusSummary && turn.hints.length) {
          turn.statusSummary = `已完成处理 · ${turn.hints.length} 步`;
        }
        streaming.value = false;
        chatAbort = null;
        bumpScroll();
        // 若流已结束但本次重连未收到增量内容（例如后台在连接前刚好完成），回拉一次会话快照补齐。
        if (!aborted && !state.receivedContent && !turn.text && !turn.cards.length && !turn.proposals.length && !turn.error) {
          await syncSessionDetail(targetSessionId);
        }
        options.onDone?.();
        void refreshStaging(true);
      }
    }
  }

  function attachContinuationRun(
    targetSessionId: string,
    runId: string | null,
    initialHint: string,
    options: { reuseTaskTurn?: boolean; onDone?: () => void } = {},
  ) {
    if (disposed) return;
    if (streaming.value && runId && activeRunId.value === runId && sessionId.value === targetSessionId) {
      return;
    }
    setSessionId(targetSessionId);
    let turn: ChatTurn | null = options.reuseTaskTurn ? findActiveTaskTurn() : null;
    const reused = Boolean(turn);
    if (!turn) {
      turn = {
        id: nextTurnId(),
        role: 'assistant',
        text: '',
        status: 'running',
        error: null,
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
      turn = messages.value[messages.value.length - 1];
    } else {
      turn.streaming = true;
      turn.status = 'running';
      turn.currentHint = initialHint;
      if (initialHint && turn.hints[turn.hints.length - 1] !== initialHint) {
        turn.hints.push(initialHint);
      }
    }
    bumpScroll();
    void attachSessionStream(targetSessionId, {
      after: 0,
      runId,
      turn,
      clearPlaceholderOnFirstDelta: reused,
      onDone: options.onDone,
    });
  }

  async function loadAndHydrateSession(
    targetSessionId: string,
    options: { autoAttach: boolean; skipIfStreaming?: boolean },
  ): Promise<boolean> {
    const detail = await client.finderSession(targetSessionId);
    if (disposed) return false;
    if (options.skipIfStreaming && (streaming.value || explicitBlankChat || userMutatedSession)) {
      return false;
    }
    detachLocalStream();
    clearActiveTaskTracking();
    setSessionId(detail.session_id);
    lastEventSeq.value = detail.last_event_seq ?? 0;
    activeRunId.value = detail.active_run_id ?? null;
    messages.value = hydrateTurnsFromDetail(detail);
    bumpScroll();

    if (options.autoAttach && detail.running) {
      let runningTurn = messages.value.at(-1);
      const canReuseLast = Boolean(
        runningTurn
        && runningTurn.role === 'assistant'
        && (runningTurn.status === 'running' || !runningTurn.status),
      );
      if (!canReuseLast || !runningTurn) {
        const nextTurn: ChatTurn = {
          id: nextTurnId(),
          role: 'assistant',
          text: '',
          status: 'running',
          error: null,
          streaming: true,
          currentHint: '正在接续进行中的检索任务…',
          hints: [],
          hintsExpanded: false,
          statusSummary: null,
          cards: [],
          proposals: [],
          followup: null,
        };
        messages.value.push(nextTurn);
        runningTurn = messages.value[messages.value.length - 1];
      } else {
        runningTurn.streaming = true;
        runningTurn.currentHint = runningTurn.hints.at(-1) || '正在接续进行中的检索任务…';
      }
      if (detail.active_run_id) {
        handledHandoffRuns.add(detail.active_run_id);
      }
      const afterSeq = detail.last_event_seq ?? 0;
      void attachSessionStream(detail.session_id, {
        after: afterSeq,
        runId: detail.active_run_id ?? null,
        turn: runningTurn,
      });
    }
    return true;
  }

  async function restoreActiveSession() {
    if (disposed || explicitBlankChat || userMutatedSession || streaming.value || finderDisabled.value) return;
    try {
      const list = await client.finderSessions();
      if (disposed || explicitBlankChat || userMutatedSession || streaming.value) return;
      sessions.value = list.sessions;
      activeServerSessionId.value = list.active_session_id ?? null;

      const savedId = readSavedSessionId();
      const targetId =
        list.active_session_id
        || staging.value.active_session_id
        || list.sessions.find(item => item.running)?.session_id
        || (savedId && list.sessions.some(item => item.session_id === savedId) ? savedId : null)
        || list.sessions[0]?.session_id
        || null;

      if (!targetId) return;
      await loadAndHydrateSession(targetId, { autoAttach: true, skipIfStreaming: true });
    } catch (err) {
      if (disposed) return;
      if (err instanceof ApiError && err.code === 'Unsupported') {
        finderDisabled.value = true;
      } else if (!(err instanceof ApiError && err.code === 'NotFound')) {
        // 首次自动恢复失败时保留可查询提示，不阻塞用户发新对话。
        if (!bannerError.value) bannerError.value = formatError(err);
      }
    }
  }

  async function loadConfig() {
    configLoading.value = true;
    try {
      const data = await client.finderConfig();
      if (disposed) return;
      config.value = data;
      finderDisabled.value = !data.enabled;
    } catch (err) {
      if (disposed) return;
      if (err instanceof ApiError && err.code === 'Unsupported') {
        finderDisabled.value = true;
        config.value = null;
      } else {
        const msg = formatError(err);
        if (activeOverlay.value === 'settings') overlayError.value = msg;
        else bannerError.value = msg;
      }
    } finally {
      if (!disposed) configLoading.value = false;
    }
  }

  async function loadImportHistory(limit = 10) {
    importHistoryLoading.value = true;
    importHistoryError.value = '';
    try {
      const data = await client.modelImportHistory(limit);
      if (disposed) return;
      importHistory.value = data.records;
    } catch (err) {
      if (disposed) return;
      importHistoryError.value = formatError(err);
    } finally {
      if (!disposed) importHistoryLoading.value = false;
    }
  }

  async function refreshStaging(fromPoll = false) {
    if (!fromPoll) stagingLoading.value = true;
    try {
      const data = await client.finderStaging();
      if (disposed) return;
      downloadPollErrors = 0;
      if (!data.import_active && !deps.modelImportActive.value) {
        localInstallPending.value = false;
      }
      const wasDownloading = Boolean(staging.value.download?.active);
      staging.value = data;
      if (data.active_session_id) {
        activeServerSessionId.value = data.active_session_id;
      }

      const dl = data.download;
      const trackingDownload = wasDownloading
        || (Boolean(activeTaskTurnId.value) && (activeTaskMode.value === 'download_only' || activeTaskMode.value === 'download_and_install'));
      const trackedCandidateId = dl?.candidate_id ?? activeTaskCandidateId.value ?? null;
      const taskTitle = dl?.title || activeTaskTitle.value || '新音色权重';

      if (dl?.active) {
        scheduleDownloadPolling(DOWNLOAD_POLL_MS);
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
        return;
      }

      stopDownloadPolling();
      if (!dl) return;

      // 优先承接后端自主发起的下载后 AI 续写流（不依赖前端组件存活）。
      if (dl.handoff_started || dl.handoff_run_id) {
        const handoffKey = dl.handoff_run_id || `${dl.download_id ?? dl.candidate_id ?? ''}:handoff`;
        if (!handledHandoffRuns.has(handoffKey) && dl.handoff_status !== 'completed' && dl.handoff_status !== 'failed' && dl.handoff_status !== 'cancelled') {
          handledHandoffRuns.add(handoffKey);
          const targetSid = dl.session_id ?? sessionId.value ?? data.active_session_id ?? null;
          if (dl.error) {
            bannerError.value = sanitizeFinderError(dl.error);
            if (trackedCandidateId && submittedCandidates.value[trackedCandidateId]) {
              submittedCandidates.value[trackedCandidateId] = {
                ...submittedCandidates.value[trackedCandidateId],
                state: 'failed',
              };
            }
          } else if (dl.item_id) {
            lastInstalledItemId.value = dl.item_id;
          }
          if (targetSid) {
            attachContinuationRun(
              targetSid,
              dl.handoff_run_id ?? null,
              dl.error ? '下载未完成，AI 正在分析原因并寻找替代方案…' : '下载完成，AI 正在检查兼容性、补配头像并整理…',
              {
                reuseTaskTurn: Boolean(activeTaskTurnId.value),
                onDone: () => clearActiveTaskTracking(),
              },
            );
          } else {
            clearActiveTaskTracking();
          }
        } else if (dl.stage === 'downloaded' && dl.handoff_status === 'running' && !streaming.value) {
          scheduleDownloadPolling(DOWNLOAD_POLL_MS);
        }
        return;
      }

      if (dl.stage === 'downloaded' && dl.handoff_status === 'running' && !streaming.value) {
        scheduleDownloadPolling(DOWNLOAD_POLL_MS);
        return;
      }

      if (!trackingDownload) return;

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
          turn.status = 'failed';
          turn.error = cleanErr;
          turn.statusSummary = '下载或整理未完成';
          turn.text = `「${taskTitle}」处理未能完成：${cleanErr}`;
          clearActiveTaskTracking();
          bumpScroll();
        }
      } else if (dl.stage === 'installing' || (activeTaskMode.value === 'download_and_install' && dl.item_id)) {
        if (dl.item_id) lastInstalledItemId.value = dl.item_id;
        associatedInstallSessionId.value = dl.session_id ?? sessionId.value;
        if (trackedCandidateId) {
          submittedCandidates.value[trackedCandidateId] = {
            mode: 'download_and_install',
            state: 'installing',
            itemId: dl.item_id ?? null,
            title: taskTitle,
          };
        }
        dismissedImportJobId.value = null;
        showNotice(`「${taskTitle}」下载与预检完成，正在停服适配本机音色…`);
        const turn = findActiveTaskTurn();
        if (turn) {
          activeTaskMode.value = 'install_staging';
          turn.streaming = true;
          turn.currentHint = '已通过兼容性预检，正在暂停语音服务并适配本机…';
          if (!turn.hints.includes(turn.currentHint)) turn.hints.push(turn.currentHint);
          turn.text = `「${taskTitle}」已经下载并通过兼容性预检，正在暂停语音服务进行本机适配，完成后会自动恢复并通知你。`;
          bumpScroll();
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
          turn.status = 'completed';
          turn.statusSummary = '下载与兼容性预检已完成';
          turn.text = `「${taskTitle}」已经下载并通过兼容性预检，存入权重库了。你可以直接点击下方按钮安装到设备，或随时在右上角权重库里管理。`;
          turn.followup = { kind: 'saved', title: taskTitle, itemId: dl.item_id };
          clearActiveTaskTracking();
          bumpScroll();
        }
      } else if (dl.stage === 'downloaded') {
        const targetSid = dl.session_id ?? sessionId.value ?? data.active_session_id ?? null;
        clearActiveTaskTracking();
        if (targetSid) {
          void syncSessionAndAttachIfRunning(targetSid);
        }
      }
    } catch (err) {
      if (disposed) return;
      if (err instanceof ApiError && err.code === 'Unsupported') {
        finderDisabled.value = true;
        stopDownloadPolling();
      } else if (fromPoll && Boolean(staging.value.download?.active) && isTransientPollError(err)) {
        downloadPollErrors += 1;
        if (downloadPollErrors <= DOWNLOAD_POLL_MAX_ERRORS) {
          const backoff = Math.min(
            DOWNLOAD_POLL_MS * (2 ** (downloadPollErrors - 1)),
            DOWNLOAD_POLL_MAX_BACKOFF_MS,
          );
          scheduleDownloadPolling(backoff);
        } else {
          stopDownloadPolling();
          bannerError.value = `下载进度轮询连续失败：${formatError(err)}`;
        }
      } else {
        stopDownloadPolling();
        if (!fromPoll) {
          const msg = formatError(err);
          if (activeOverlay.value === 'staging') overlayError.value = msg;
          else if (!bannerError.value) bannerError.value = msg;
        } else {
          bannerError.value = formatError(err);
        }
      }
    } finally {
      if (!disposed && !fromPoll) stagingLoading.value = false;
    }
  }

  async function syncSessionAndAttachIfRunning(targetSessionId: string): Promise<boolean> {
    try {
      const detail = await client.finderSession(targetSessionId);
      if (disposed) return false;
      if (sessionId.value && sessionId.value !== targetSessionId) return false;
      const prevCount = messages.value.length;
      const hadRunning = detail.running;
      const hasNewReply = detail.messages.length > prevCount
        || (detail.messages.length === prevCount && detail.messages.at(-1)?.text !== messages.value.at(-1)?.text);
      if (hadRunning) {
        await loadAndHydrateSession(targetSessionId, { autoAttach: true });
        return true;
      }
      if (hasNewReply) {
        setSessionId(detail.session_id);
        lastEventSeq.value = detail.last_event_seq ?? lastEventSeq.value;
        activeRunId.value = detail.active_run_id ?? null;
        messages.value = hydrateTurnsFromDetail(detail);
        bumpScroll();
        return true;
      }
      return false;
    } catch (err) {
      if (!disposed && !(err instanceof ApiError && err.code === 'NotFound')) {
        bannerError.value = formatError(err);
      }
      return false;
    }
  }

  function attachInstallFollowupToLatestTurn(imp: ModelImportStatus, label: string) {
    const latestAssistant = [...messages.value].reverse().find(turn => turn.role === 'assistant');
    if (!latestAssistant) return;
    if (imp.state === 'completed') {
      const targetId = completedModelId.value || imp.model_id || null;
      if (targetId) {
        latestAssistant.followup = { kind: 'installed', title: label, modelId: targetId };
      }
    } else if (imp.state === 'failed') {
      const guidance = importFailureGuidance.value;
      if (guidance?.canLowerTier && lastInstalledItemId.value && !latestAssistant.proposals.some(p => p.status === 'pending')) {
        latestAssistant.followup = {
          kind: 'install_failed',
          title: label,
          itemId: lastInstalledItemId.value,
          canLowerTier: true,
        };
      }
    }
  }

  async function pollBackendInstallContinuation(targetSessionId: string, imp: ModelImportStatus, label: string) {
    clearInstallSyncRetries();
    const token = installSyncToken;

    const finalizeLocalFallback = () => {
      const turn = findActiveTaskTurn();
      if (turn && activeTaskMode.value === 'install_staging') {
        turn.streaming = false;
        turn.currentHint = '';
        if (imp.state === 'completed') {
          turn.status = 'completed';
          turn.statusSummary = '已完成本机适配并热重载';
          turn.text = `「${label}」已经安装并载入设备，实时语音服务已恢复。现在就可以直接切换过去，或去 5 秒试音校准。`;
        } else {
          const guidance = importFailureGuidance.value;
          const detail = importFailureDetail.value || '未知错误';
          turn.status = 'failed';
          turn.statusSummary = '本机适配未完成';
          turn.text = guidance
            ? `「${label}」未能完成安装（${guidance.title}）：${guidance.advice}`
            : `「${label}」未能完成安装：${detail}`;
        }
        clearActiveTaskTracking();
      }
      attachInstallFollowupToLatestTurn(imp, label);
      bumpScroll();
    };

    const syncedImmediately = await syncSessionAndAttachIfRunning(targetSessionId);
    if (disposed || token !== installSyncToken) return;
    if (syncedImmediately) {
      clearActiveTaskTracking();
      attachInstallFollowupToLatestTurn(imp, label);
      return;
    }

    for (const delayMs of INSTALL_CONTINUATION_RETRY_DELAYS_MS) {
      await new Promise<void>(resolve => {
        installSyncTimer = setTimeout(() => {
          installSyncTimer = undefined;
          resolve();
        }, delayMs);
      });
      if (disposed || token !== installSyncToken || streaming.value) return;
      const synced = await syncSessionAndAttachIfRunning(targetSessionId);
      if (disposed || token !== installSyncToken) return;
      if (synced) {
        clearActiveTaskTracking();
        attachInstallFollowupToLatestTurn(imp, label);
        return;
      }
    }

    finalizeLocalFallback();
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
      if (activeOverlay.value === 'settings') {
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
      activeServerSessionId.value = data.active_session_id ?? null;
    } catch (err) {
      if (disposed) return;
      overlayError.value = formatError(err);
    } finally {
      if (!disposed) sessionsLoading.value = false;
    }
  }

  function hydrateSettingsForm(cfg: FinderConfig) {
    settingsBaseUrl.value = cfg.llm_base_url;
    settingsModel.value = cfg.llm_model;
    settingsApiKey.value = '';
    settingsClearApiKey.value = false;
    settingsMaxToolSteps.value = Number.isFinite(cfg.max_tool_steps) ? cfg.max_tool_steps : 0;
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
    if (name === 'staging') {
      await Promise.all([refreshStaging(false), loadImportHistory(10)]);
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
    userMutatedSession = true;
    explicitBlankChat = true;
    clearInstallSyncRetries();
    detachLocalStream();
    sessionId.value = null;
    activeRunId.value = null;
    lastEventSeq.value = 0;
    messages.value = [];
    draft.value = '';
    bannerError.value = '';
    completedDownload.value = null;
    clearActiveTaskTracking();
  }

  async function stopStreaming() {
    const sid = sessionId.value;
    detachLocalStream();
    const activeTurn = [...messages.value].reverse().find(turn => turn.role === 'assistant' && turn.streaming);
    if (activeTurn) {
      activeTurn.streaming = false;
      activeTurn.currentHint = '';
      activeTurn.status = 'cancelled';
      if (!activeTurn.text && !activeTurn.cards.length && !activeTurn.proposals.length) {
        activeTurn.text = '已停止本次检索。';
      }
    }
    if (sid) {
      try {
        await client.finderCancelSession(sid);
      } catch (err) {
        if (!disposed && !(err instanceof ApiError && (err.code === 'NotFound' || err.httpStatus === 404))) {
          bannerError.value = formatError(err);
        }
      }
    }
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
      status: 'running',
      error: null,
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
    bumpScroll();
  }

  async function sendPrompt(textOverride?: string) {
    const message = (textOverride ?? draft.value).trim();
    if (!message || streaming.value || composerDisabled.value) return;

    if (needsApiKeyConfig.value) {
      bannerError.value = '请先在右上角「设置」中填写大模型接口地址与密钥后再开始检索。';
      return;
    }

    userMutatedSession = true;
    explicitBlankChat = false;
    clearInstallSyncRetries();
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
      status: 'running',
      error: null,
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
    bumpScroll();

    const controller = new AbortController();
    chatAbort = controller;
    const state = {
      receivedContent: false,
      receivedTerminal: false,
      clearPlaceholderOnFirstDelta: false,
    };

    try {
      await streamFinderChat(
        { session_id: sessionId.value ?? undefined, message },
        event => {
          if (disposed || chatAbort !== controller) return;
          applyStreamEvent(turn, event, state);
        },
        controller.signal,
      );
    } catch (err) {
      if (!disposed && chatAbort === controller) {
        if (err instanceof ApiError && err.code === 'Aborted') {
          turn.status = 'cancelled';
          if (!turn.text && !turn.cards.length && !turn.proposals.length) {
            turn.text = '已停止本次检索。';
          }
        } else {
          const clean = formatError(err);
          bannerError.value = clean;
          turn.error = clean;
          turn.status = 'failed';
        }
      }
    } finally {
      if (!disposed && chatAbort === controller) {
        turn.streaming = false;
        turn.currentHint = '';
        if (!turn.statusSummary && turn.hints.length) {
          turn.statusSummary = `已完成检索 · ${turn.hints.length} 步`;
        }
        streaming.value = false;
        chatAbort = null;
        void refreshStaging(true);
      }
    }
  }

  async function openSession(summary: FinderSessionSummary) {
    overlayError.value = '';
    userMutatedSession = true;
    explicitBlankChat = false;
    clearInstallSyncRetries();
    try {
      await loadAndHydrateSession(summary.session_id, { autoAttach: true });
      if (!disposed) closeOverlay();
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
        writeSavedSessionId(null);
        startNewChat();
      }
    } catch (err) {
      if (!disposed) overlayError.value = formatError(err);
    }
  }

  function openCardConfirm(card: FinderCard, mode: 'download_and_install' | 'download_only' | 'install_staging') {
    bannerError.value = '';
    complianceChecked.value = false;
    confirmAction.value = {
      mode,
      title: card.title,
      source: card.source_name || card.source_id,
      sourceId: card.source_id,
      repoId: card.repo_id ?? null,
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

  function isConfirmModeBlocked(mode: ConfirmAction['mode']): boolean {
    return mode === 'download_only' ? importFrozen.value : installBlocked.value;
  }

  async function executeConfirmedAction() {
    const action = confirmAction.value;
    if (!action || !complianceChecked.value || confirmBusy.value || isConfirmModeBlocked(action.mode)) return;
    confirmBusy.value = true;
    bannerError.value = '';
    overlayError.value = '';
    try {
      if (action.mode === 'download_and_install' || action.mode === 'download_only') {
        if (!action.candidateId) throw new ApiError('缺少候选令牌', 'BadRequest');
        const isAutoInstall = action.mode === 'download_and_install';
        const useHandoff = llmReady.value && !finderDisabled.value;
        const res = await client.finderDownload({
          candidate_id: action.candidateId,
          session_id: sessionId.value ?? undefined,
          auto_install: isAutoInstall,
          confirm_stop_services: isAutoInstall,
          handoff_to_agent: useHandoff,
          confirm_compliance: true,
        });
        if (disposed) return;
        if (res.session_id) setSessionId(res.session_id);
        if (res.item_id) lastInstalledItemId.value = res.item_id;
        completedDownload.value = null;
        submittedCandidates.value[action.candidateId] = {
          mode: action.mode,
          state: 'active',
          itemId: res.item_id ?? null,
          title: action.title,
        };
        confirmAction.value = null;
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
        associatedInstallSessionId.value = sessionId.value;
        dismissedImportJobId.value = null;
        completedDownload.value = null;
        const res = await client.finderInstallStaging(action.itemId, {
          session_id: sessionId.value ?? undefined,
          confirm_stop_services: true,
          confirm_compliance: true,
          tier: action.tier,
        });
        if (disposed) return;
        if (res.session_id) {
          setSessionId(res.session_id);
          associatedInstallSessionId.value = res.session_id;
        }
        localInstallPending.value = true;
        confirmAction.value = null;
        if (activeOverlay.value === 'staging') closeOverlay();
        appendTaskTurn(
          `安装为本机音色：${action.title}`,
          `好的，已提交「${action.title}」的本机适配安装，实时语音服务会短暂暂停，期间仍可继续与 AI 对话检索。`,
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
        turn.status = 'cancelled';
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

  async function cleanupOrphanDownloads() {
    if (cleanupOrphansBusy.value || orphanDownloadBytes.value <= 0) return;
    cleanupOrphansBusy.value = true;
    overlayError.value = '';
    try {
      const res = await client.finderCleanupOrphans();
      if (disposed) return;
      showNotice(`已清理下载缓存，释放 ${formatBytes(res.freed_bytes)}（移除 ${res.removed_dirs} 个目录）。`);
      await refreshStaging(false);
    } catch (err) {
      if (!disposed) overlayError.value = formatError(err);
    } finally {
      if (!disposed) cleanupOrphansBusy.value = false;
    }
  }

  async function confirmProposal(proposal: FinderActionProposal) {
    if (proposalBusy.value[proposal.proposal_id] || proposal.status !== 'pending') return;
    const isInstall = proposal.action_type === 'install_models';
    if (isInstall && (!proposalCompliance.value[proposal.proposal_id] || installBlocked.value)) return;
    proposalBusy.value[proposal.proposal_id] = true;
    bannerError.value = '';
    try {
      if (isInstall && proposal.item_ids.length) {
        lastInstalledItemId.value = proposal.item_ids[0];
        associatedInstallSessionId.value = sessionId.value;
        dismissedImportJobId.value = null;
      }
      const result = await client.finderConfirmProposal(proposal.proposal_id, {
        session_id: sessionId.value ?? undefined,
        confirm_stop_services: isInstall || proposal.requires_stop_services,
        confirm_compliance: isInstall ? true : undefined,
      });
      if (disposed) return;
      proposal.status = result.status === 'rejected' ? 'rejected' : 'confirmed';
      const targetSid = result.session_id ?? sessionId.value;
      if (targetSid) setSessionId(targetSid);
      showNotice(result.message ? sanitizeFinderError(result.message) : (isInstall ? '已提交安装任务，服务将短暂暂停并在完成后自动恢复。' : '已确认并开始执行操作。'));

      if (isInstall) {
        associatedInstallSessionId.value = targetSid;
        localInstallPending.value = true;
        completedDownload.value = null;
        if (result.continuation_started && targetSid) {
          attachContinuationRun(targetSid, result.run_id ?? null, '已提交本机适配安装，AI 正在跟进…');
        } else {
          const label = proposal.items[0]?.label || proposal.summary || '所选音色';
          appendTaskTurn(
            `确认安装：${label}`,
            `好的，已提交「${label}」的本机适配安装，实时语音服务会短暂暂停，期间仍可继续与 AI 对话检索。`,
            '正在暂停语音服务并准备本机适配…',
            'install_staging',
            label,
          );
        }
      } else if (result.continuation_started && targetSid) {
        attachContinuationRun(targetSid, result.run_id ?? null, '操作已执行，AI 正在汇报结果…');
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
      const result = await client.finderRejectProposal(proposal.proposal_id, {
        session_id: sessionId.value ?? undefined,
      });
      if (disposed) return;
      proposal.status = 'rejected';
      const targetSid = result.session_id ?? sessionId.value;
      if (targetSid) setSessionId(targetSid);
      showNotice('已取消该操作。');
      if (result.continuation_started && targetSid) {
        attachContinuationRun(targetSid, result.run_id ?? null, '已取消操作，AI 正在为你调整后续建议…');
      }
    } catch (err) {
      if (!disposed) bannerError.value = formatError(err);
    } finally {
      if (!disposed) proposalBusy.value[proposal.proposal_id] = false;
    }
  }

  async function retryFailedHandoff() {
    const dl = failedHandoffDownload.value;
    if (!dl || streaming.value || composerDisabled.value) return;
    const title = dl.title || '候选音色权重';
    const files = dl.downloaded_files.join('、');
    await sendPrompt(`「${title}」已下载到本地（文件：${files}），但自动检查与整理未能完成。请立即检查这些已下载文件的兼容性并整理入库。`);
  }

  function retryLowerTier() {
    const itemId = lastInstalledItemId.value;
    if (!itemId) return;
    const item = staging.value.items.find(entry => entry.item_id === itemId);
    if (item) {
      openStagingInstallConfirm(item, 'balanced');
      return;
    }
    confirmAction.value = {
      mode: 'install_staging',
      title: deps.modelImport.value?.display_name || deps.modelImport.value?.model_id || '该音色权重',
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
    const parsedSteps = Number(settingsMaxToolSteps.value);
    if (
      !Number.isInteger(parsedSteps)
      || parsedSteps < FINDER_MAX_TOOL_STEPS_MIN
      || parsedSteps > FINDER_MAX_TOOL_STEPS_MAX
    ) {
      overlayError.value = `最大检索步数需为 ${FINDER_MAX_TOOL_STEPS_MIN}～${FINDER_MAX_TOOL_STEPS_MAX} 之间的整数（0 表示不限制）。`;
      return;
    }
    settingsSaving.value = true;
    overlayError.value = '';
    try {
      const patch: FinderConfigPatch = {
        llm_base_url: settingsBaseUrl.value.trim(),
        llm_model: settingsModel.value.trim(),
        max_tool_steps: parsedSteps,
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

  function markAvatarFailed(key: string) {
    failedAvatars.value[key] = true;
  }

  function activate() {
    if (disposed) return;
    if (!initialized) {
      initialized = true;
      void Promise.all([
        loadConfig(),
        refreshStaging(false),
        restoreActiveSession(),
      ]);
      return;
    }
    bumpScroll();
    if (!finderDisabled.value) {
      if (!config.value && !configLoading.value) void loadConfig();
      if (!activeDownload.value) void refreshStaging(true);
    }
  }

  function dispose() {
    disposed = true;
    stopDownloadPolling();
    clearInstallSyncRetries();
    // 仅断开本地流读取器，绝不向后端发 /cancel！
    detachLocalStream();
  }

  // 监听导入状态变化（全程保活，不依赖 WeightFinderTab 挂载态）
  watch(deps.modelImportActive, (active, wasActive) => {
    if (!initialized || disposed) return;
    if (!active && wasActive && (!deps.modelImport.value || deps.modelImport.value.state === 'idle')) {
      void refreshStaging(true);
      void loadImportHistory(10);
      if (!config.value && !finderDisabled.value) {
        void loadConfig();
      }
    }
  });

  watch(deps.modelImport, imp => {
    if (!initialized || disposed || !imp) return;
    if (imp.state !== 'idle') {
      localInstallPending.value = false;
    }
    const label = imp.display_name || activeTaskTitle.value || imp.model_id || '新音色';
    if (isModelImportStateActive(imp.state)) {
      const turn = findActiveTaskTurn();
      if (turn && activeTaskMode.value === 'install_staging') {
        const batchPrefix = imp.batch_total && imp.batch_total > 1
          ? `第 ${imp.batch_index ?? 1}/${imp.batch_total} 个 · `
          : '';
        turn.streaming = true;
        turn.currentHint = `${batchPrefix}${activeImportStageLabel(imp.stage)}（${imp.percent}%）`;
      }
      return;
    }
    if (imp.state === 'completed' || imp.state === 'failed') {
      const key = importJobKey.value || `${imp.state}:${label}`;
      if (handledImportJobs.has(key)) return;
      handledImportJobs.add(key);
      void refreshStaging(true);
      void loadImportHistory(10);
      const targetSid = associatedInstallSessionId.value ?? sessionId.value;
      associatedInstallSessionId.value = null;
      if (targetSid && !streaming.value) {
        void pollBackendInstallContinuation(targetSid, imp, label);
      } else if (activeTaskMode.value === 'install_staging') {
        const turn = findActiveTaskTurn();
        if (turn) {
          turn.streaming = false;
          turn.currentHint = '';
          turn.status = imp.state === 'completed' ? 'completed' : 'failed';
          turn.statusSummary = imp.state === 'completed' ? '已完成本机适配并热重载' : '本机适配未完成';
          clearActiveTaskTracking();
        }
        attachInstallFollowupToLatestTurn(imp, label);
      }
    } else if (imp.state === 'cancelled') {
      const key = importJobKey.value || `cancelled:${label}`;
      if (handledImportJobs.has(key)) return;
      handledImportJobs.add(key);
      associatedInstallSessionId.value = null;
      void refreshStaging(true);
      void loadImportHistory(10);
      const turn = findActiveTaskTurn();
      if (turn && activeTaskMode.value === 'install_staging') {
        turn.streaming = false;
        turn.currentHint = '';
        turn.status = 'cancelled';
        turn.statusSummary = '已取消安装';
        turn.text = '安装已取消，实时语音服务已恢复正常。';
        clearActiveTaskTracking();
        bumpScroll();
      }
    }
  }, { deep: true });

  return {
    config, configLoading, finderDisabled,
    staging, stagingLoading, orphanDownloadBytes,
    sources, sourcesLoading, sortedSources, groupedSources,
    sessions, sessionsLoading, activeServerSessionId,
    importHistory, importHistoryLoading, importHistoryError,
    sessionId, activeRunId, lastEventSeq, messages, draft, streaming, bannerError, scrollVersion,
    activeOverlay, overlayError, confirmAction, complianceChecked, confirmBusy,
    proposalCompliance, proposalBusy, stagingItemBusy, cleanupBusy, cleanupOrphansBusy,
    settingsBaseUrl, settingsModel, settingsApiKey, settingsClearApiKey, settingsMaxToolSteps,
    settingsTokenInputs, settingsTokenClears, settingsEnabledSources, settingsSaving,
    lastInstalledItemId, dismissedImportJobId, failedAvatars, submittedCandidates, completedDownload,
    currentModelId, activeDownload, isCuratingHandoff, curatingDownload, failedHandoffDownload, failedHandoffErrorText, isConversing,
    stagingCount, installedStagingItems, quotaPercent,
    importFrozen, fileConversionActive, installBlocked, tokenSlotEntries, llmReady, needsApiKeyConfig, statusIndicator,
    composerDisabled, importJobKey, showImportRibbon, hasDockContent,
    importStageText, importFailureGuidance, importFailureDetail, completedModelEntry, completedModelId,
    hasActiveBackgroundWork,
    downloadStageText,
    activate, dispose,
    loadConfig, loadSources, loadSessions, loadImportHistory, refreshStaging,
    openOverlay, closeOverlay,
    startNewChat, stopStreaming, sendPrompt,
    openSession, removeSession,
    openCardConfirm, openStagingInstallConfirm, openSavedItemInstallConfirm, executeConfirmedAction,
    cancelActiveDownload, deleteStagingItem, cleanupInstalledStaging, cleanupOrphanDownloads,
    confirmProposal, rejectProposal, retryFailedHandoff, retryLowerTier,
    toggleSourceEnabled, reloadSources, saveSettings,
    markAvatarFailed,
  };
}

export type FinderStore = ReturnType<typeof useFinder>;
export const FINDER_STORE_KEY: InjectionKey<FinderStore> = Symbol('mozart-finder-store');
