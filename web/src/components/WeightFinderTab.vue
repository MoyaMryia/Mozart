<script setup lang="ts">
import { computed, inject, nextTick, onMounted, onUnmounted, ref, toRef, watch } from 'vue';
import { finderStagingAvatarUrl } from '../api';
import type {
  FinderCard,
  FinderStagingItem,
  ModelEntry,
  ModelImportHistoryRecord,
  ModelImportStatus,
} from '../contracts';
import { renderFinderMarkdown } from '../markdown';
import {
  FINDER_MAX_TOOL_STEPS_MAX,
  FINDER_MAX_TOOL_STEPS_MIN,
  FINDER_MAX_TOOL_STEPS_PRESETS,
  MODEL_IMPORT_FAILURE_CLASS_GUIDANCE,
  formatBytes,
  formatImportTimestamp,
  importHistoryStateLabel,
  isSafeExternalUrl,
  isSafeLocalAvatarUrl,
  sanitizeFinderError,
} from '../models';
import { FINDER_STORE_KEY, PROMPT_CHIPS, useFinder } from '../useFinder';
import AlertBanner from './AlertBanner.vue';
import ProgressBar from './ProgressBar.vue';
import RefreshIcon from './RefreshIcon.vue';

const props = defineProps<{
  models: ModelEntry[];
  activeModelId: string;
  modelImport: ModelImportStatus | null;
  modelImportActive: boolean;
  fileConversionActive?: boolean;
  ready: boolean;
  canSwitch: boolean;
}>();

const emit = defineEmits<{
  useModel: [id: string];
  cancelImport: [jobId?: string];
  reloadModels: [];
  goCalibrate: [modelId?: string];
  notify: [message: string];
}>();

const injectedStore = inject(FINDER_STORE_KEY, null);
const ownsStore = injectedStore === null;
const store = injectedStore ?? useFinder({
  models: toRef(props, 'models'),
  activeModelId: computed(() => props.activeModelId),
  modelImport: computed(() => props.modelImport),
  modelImportActive: computed(() => props.modelImportActive),
  fileConversionActive: computed(() => Boolean(props.fileConversionActive)),
  notify: message => emit('notify', message),
  refreshModels: async () => { emit('reloadModels'); },
});

const {
  config,
  finderDisabled,
  staging,
  stagingLoading,
  orphanDownloadBytes,
  sources,
  sourcesLoading,
  groupedSources,
  sessions,
  sessionsLoading,
  importHistory,
  importHistoryLoading,
  importHistoryError,
  sessionId,
  messages,
  draft,
  streaming,
  bannerError,
  scrollVersion,
  activeOverlay,
  overlayError,
  confirmAction,
  complianceChecked,
  confirmBusy,
  proposalCompliance,
  proposalBusy,
  stagingItemBusy,
  cleanupBusy,
  cleanupOrphansBusy,
  settingsBaseUrl,
  settingsModel,
  settingsApiKey,
  settingsClearApiKey,
  settingsMaxToolSteps,
  settingsTokenInputs,
  settingsTokenClears,
  settingsEnabledSources,
  settingsSaving,
  lastInstalledItemId,
  dismissedImportJobId,
  failedAvatars,
  submittedCandidates,
  completedDownload,
  currentModelId,
  activeDownload,
  curatingDownload,
  failedHandoffDownload,
  failedHandoffErrorText,
  isConversing,
  stagingCount,
  installedStagingItems,
  quotaPercent,
  importFrozen,
  fileConversionActive,
  installBlocked,
  tokenSlotEntries,
  needsApiKeyConfig,
  statusIndicator,
  composerDisabled,
  importJobKey,
  showImportRibbon,
  hasDockContent,
  importStageText,
  importFailureGuidance,
  importFailureDetail,
  completedModelId,
} = store;

const bodyRef = ref<HTMLElement | null>(null);
const drawerRef = ref<HTMLElement | null>(null);
const confirmDialogRef = ref<HTMLElement | null>(null);

function scrollToBottom() {
  void nextTick(() => {
    const el = bodyRef.value;
    if (el) el.scrollTop = el.scrollHeight;
  });
}

function cardAvatarUrl(card: FinderCard): string | null {
  const key = `card:${card.candidate_id ?? card.item_id ?? card.title}`;
  if (failedAvatars.value[key]) return null;
  if (card.avatar_url && isSafeLocalAvatarUrl(card.avatar_url)) return card.avatar_url;
  if (card.avatar_item_id) return finderStagingAvatarUrl(card.avatar_item_id);
  return null;
}

function isStagingItemIncompatible(item: FinderStagingItem): boolean {
  return item.preflight === 'incompatible' || item.preflight_ok === false;
}

function stagingItemPreflightStatus(item: FinderStagingItem): { text: string; cls: string } {
  if (item.preflight === 'ok' || item.preflight_ok === true) return { text: '可用', cls: 'text-micro font-bold state-ok' };
  if (isStagingItemIncompatible(item)) return { text: '不兼容', cls: 'chip chip-err' };
  if (item.preflight === 'pending') return { text: '检测中', cls: 'text-micro font-bold state-warn' };
  return { text: '待检测', cls: 'text-micro text-ink-3' };
}

function sourceKindLabel(kinds: readonly string[]): string {
  const hasRvc = kinds.includes('rvc');
  const hasAvatar = kinds.includes('avatar');
  if (hasRvc && hasAvatar) return '音色源 · 图源';
  if (hasAvatar) return '图源';
  return '音色源';
}

function importHistoryGuidanceText(record: ModelImportHistoryRecord): string {
  if (record.state !== 'failed') return '';
  if (record.failure_class && record.failure_class in MODEL_IMPORT_FAILURE_CLASS_GUIDANCE) {
    const g = MODEL_IMPORT_FAILURE_CLASS_GUIDANCE[record.failure_class];
    return `${g.title}：${g.advice}`;
  }
  return sanitizeFinderError(record.error);
}

function onComposerKeydown(event: KeyboardEvent) {
  if (event.key === 'Enter' && !event.shiftKey && !event.isComposing) {
    event.preventDefault();
    void store.sendPrompt();
  }
}

function onGlobalKeydown(event: KeyboardEvent) {
  if (event.key !== 'Escape') return;
  if (confirmAction.value && !confirmBusy.value) {
    confirmAction.value = null;
  } else if (activeOverlay.value) {
    store.closeOverlay();
  }
}

watch(scrollVersion, () => {
  scrollToBottom();
});

watch(activeOverlay, async next => {
  if (next) {
    await nextTick();
    drawerRef.value?.focus();
  }
});

watch(confirmAction, async next => {
  if (next) {
    await nextTick();
    confirmDialogRef.value?.focus();
  }
});

onMounted(() => {
  window.addEventListener('keydown', onGlobalKeydown);
  store.activate();
  scrollToBottom();
});

onUnmounted(() => {
  window.removeEventListener('keydown', onGlobalKeydown);
  // 切换分页或返回控制台时保留注入的共享 store、SSE 流与下载轮询；仅在无根提供者的独立挂载下释放本地实例。
  if (ownsStore) {
    store.dispose();
  }
});
</script>

<template>
  <div :class="['finder-stage', { 'is-conversing': isConversing }]" aria-label="AI 找音色主交互区">
    <!-- 顶部极简状态栏：左侧 AI 状态点 + 新对话，右侧 3 个顶角轻弹层触发胶囊 -->
    <div class="finder-topbar">
      <div class="flex items-center gap-2.5 min-w-0">
        <span class="inline-flex items-center gap-1.5 text-xs font-bold text-ink-2">
          <span :class="['finder-status-dot', statusIndicator.cls, { 'dot-pulse': streaming }]" aria-hidden="true"></span>
          <span>{{ statusIndicator.label }}</span>
        </span>
        <button
          type="button"
          class="finder-pill-btn"
          :disabled="!messages.length && !sessionId && !streaming"
          @click="store.startNewChat()"
        >
          新对话
        </button>
      </div>

      <div class="flex flex-wrap items-center gap-1.5">
        <button
          type="button"
          class="finder-pill-btn"
          aria-label="打开权重库"
          @click="store.openOverlay('staging')"
        >
          <span>权重库</span>
          <span v-if="stagingCount > 0" class="finder-pill-badge">{{ stagingCount }}</span>
          <span v-if="activeDownload" class="finder-pill-alert-dot dot-pulse" aria-hidden="true"></span>
        </button>
        <button
          type="button"
          class="finder-pill-btn"
          aria-label="打开历史对话"
          @click="store.openOverlay('history')"
        >
          历史
        </button>
        <button
          type="button"
          class="finder-pill-btn"
          aria-label="打开找音色设置"
          @click="store.openOverlay('settings')"
        >
          <span>设置</span>
          <span v-if="needsApiKeyConfig" class="finder-pill-alert-dot" aria-hidden="true"></span>
        </button>
      </div>
    </div>

    <!-- 未配置大模型密钥时的一步直达轻量引导 -->
    <div v-if="needsApiKeyConfig" class="finder-setup-strip" role="status">
      <span class="font-bold">填入大模型接口地址与密钥后，即可用自然语言检索并安装公开音色。</span>
      <button type="button" class="btn btn-outline btn-sm shrink-0" @click="store.openOverlay('settings')">去配置</button>
    </div>

    <!-- 固定在视口内的状态与进度停靠区（绝不随消息流滚走） -->
    <div v-if="hasDockContent" class="finder-dock">
      <AlertBanner
        v-if="finderDisabled"
        tone="warn"
        message="当前设备未启用 AI 找音色功能，请检查设备配置后开启。"
      />
      <div v-if="importFrozen" class="finder-import-notice" role="status">
        当前有模型正在编译安装，仍可继续对话检索（暂不可发起新下载或并发安装）。
      </div>
      <div v-else-if="fileConversionActive" class="finder-import-notice" role="status">
        当前有文件转换任务正在运行，仍可继续对话检索或保存到权重库，转换完成后可发起安装。
      </div>
      <AlertBanner
        :message="bannerError"
        dismissible
        @dismiss="bannerError = ''"
      />

      <!-- 内嵌流动进度光带：下载中 / 校验整理 / 存入完成 / 编译适配 / 装后闭环 -->
      <div v-if="activeDownload" class="finder-ribbon" role="status" aria-label="权重下载进度">
        <div class="flex items-center justify-between gap-2 min-w-0">
          <div class="min-w-0">
            <p class="text-sm font-extrabold text-ink truncate">
              {{ store.downloadStageText(activeDownload) }}：{{ activeDownload.title || '候选音色权重' }}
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
            <button type="button" class="btn btn-outline btn-sm" @click="store.cancelActiveDownload()">取消下载</button>
          </div>
        </div>
        <ProgressBar
          :value="activeDownload.percent ?? undefined"
          :indeterminate="activeDownload.percent == null"
          :label="`${store.downloadStageText(activeDownload)}：${activeDownload.title || '候选音色权重'}`"
        />
      </div>

      <div v-if="curatingDownload && !activeDownload" class="finder-ribbon" role="status" aria-label="权重检查与整理进度">
        <div class="flex items-center justify-between gap-2 min-w-0">
          <div class="min-w-0">
            <p class="text-sm font-extrabold text-ink truncate">
              正在检查兼容性并整理：{{ curatingDownload.title || '候选音色权重' }}
            </p>
            <p class="text-xs text-ink-2 mt-0.5">下载已完成，AI 正在核验权重结构、补配头像并整理入库。</p>
          </div>
        </div>
        <ProgressBar
          :indeterminate="true"
          :label="`正在检查兼容性并整理：${curatingDownload.title || '候选音色权重'}`"
        />
      </div>

      <div v-if="failedHandoffDownload && !activeDownload" class="finder-ribbon is-error" role="alert" aria-label="权重整理未完成">
        <div class="flex flex-wrap items-center justify-between gap-2 min-w-0">
          <div class="min-w-0 flex-1 space-y-0.5">
            <p class="text-sm font-extrabold state-err">
              「{{ failedHandoffDownload.title || '候选音色权重' }}」已下载完成，但自动检查与整理未能完成：{{ failedHandoffErrorText }}
            </p>
            <p class="text-xs text-ink-3">原始文件已保留在本地，可一键让 AI 重新检查并整理入库。</p>
          </div>
          <div class="flex flex-wrap items-center gap-2 shrink-0">
            <button
              type="button"
              class="btn btn-finder-luminous btn-sm"
              :disabled="streaming || composerDisabled"
              @click="store.retryFailedHandoff()"
            >
              重新检查并整理
            </button>
          </div>
        </div>
      </div>

      <div v-if="completedDownload && !activeDownload && !importFrozen" class="finder-ribbon" role="status" aria-label="权重保存完成">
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
              :disabled="installBlocked"
              @click="store.openSavedItemInstallConfirm(completedDownload.itemId, completedDownload.title)"
            >
              立即安装为模型
            </button>
            <button type="button" class="btn btn-outline btn-sm" @click="store.openOverlay('staging')">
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
            <div class="flex flex-wrap items-center gap-x-2 gap-y-0.5 min-w-0">
              <span class="text-sm font-extrabold text-ink truncate">
                {{ modelImport.display_name || modelImport.model_id || '新音色' }}
              </span>
              <span
                v-if="modelImport.batch_total && modelImport.batch_total > 1"
                class="text-xs font-mono text-ink-3 shrink-0"
              >
                第 {{ modelImport.batch_index ?? 1 }} / {{ modelImport.batch_total }} 个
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

        <ProgressBar
          v-if="modelImportActive"
          :value="modelImport.percent"
          :indeterminate="modelImport.state === 'cancelling'"
          :label="`${modelImport.display_name || modelImport.model_id || '新音色'} ${importStageText}`"
        />

        <!-- 批安装单项结果摘要 -->
        <div v-if="modelImport.batch_results.length > 1" class="flex flex-wrap items-center gap-x-3 gap-y-1 text-xs">
          <span
            v-for="item in modelImport.batch_results"
            :key="item.model_id"
            :class="item.state === 'completed' ? 'state-ok font-bold' : item.state === 'failed' ? 'state-err font-bold' : 'text-ink-3'"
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
            <button type="button" class="btn btn-finder-luminous btn-sm" :disabled="installBlocked" @click="store.retryLowerTier()">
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
          <span v-else class="text-xs font-bold state-ok">已切换为当前音色</span>
          <button
            type="button"
            class="btn btn-outline btn-sm"
            :disabled="fileConversionActive"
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
            @click="store.sendPrompt(chip.prompt)"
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
            <div v-else-if="turn.statusSummary || turn.hints.length" class="space-y-1.5">
              <button
                type="button"
                class="finder-summary-pill"
                :aria-expanded="Boolean(turn.hintsExpanded)"
                @click="turn.hintsExpanded = !turn.hintsExpanded"
              >
                <span>{{ turn.statusSummary || `检索步骤 · ${turn.hints.length} 步` }}</span>
                <span v-if="turn.hints.length" class="text-micro">{{ turn.hintsExpanded ? '收起' : '展开过程' }}</span>
              </button>
              <ul
                v-if="turn.hintsExpanded && turn.hints.length"
                class="pl-3 space-y-1 text-xs text-ink-3 list-disc list-inside"
              >
                <li v-for="(step, idx) in turn.hints" :key="idx">{{ step }}</li>
              </ul>
            </div>

            <!-- AI 自然语言回复正文（严格转义的安全轻量 Markdown） -->
            <div
              v-if="turn.text"
              class="finder-assistant-text finder-assistant-md"
              v-html="renderFinderMarkdown(turn.text)"
            />

            <!-- 持久化/单轮异常说明（即使正文为空也清晰可见，避免历史中出现空白轮次） -->
            <div
              v-if="turn.error || (!turn.streaming && turn.status === 'failed')"
              class="finder-turn-error"
              role="alert"
            >
              <svg class="w-4 h-4 shrink-0 mt-0.5" aria-hidden="true" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" viewBox="0 0 24 24">
                <circle cx="12" cy="12" r="10"/>
                <path d="M12 8v4"/>
                <path d="M12 16h.01"/>
              </svg>
              <span>{{ turn.error || '本轮处理未能完成，请重试或换个说法继续。' }}</span>
            </div>
            <p v-else-if="!turn.streaming && turn.status === 'cancelled' && !turn.text" class="text-xs text-ink-3">
              已停止本次检索。
            </p>

            <!-- 卡片操作后的对话内跟进动作按钮 -->
            <div v-if="turn.followup" class="flex flex-wrap items-center gap-2">
              <template v-if="turn.followup.kind === 'saved' && turn.followup.itemId">
                <button
                  type="button"
                  class="btn btn-finder-luminous btn-sm"
                  :disabled="installBlocked"
                  @click="store.openSavedItemInstallConfirm(turn.followup.itemId, turn.followup.title)"
                >
                  立即停服并安装
                </button>
                <button
                  type="button"
                  class="btn btn-outline btn-sm"
                  @click="store.openOverlay('staging')"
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
                <span v-else class="text-xs font-bold state-ok">已切换为当前音色</span>
                <button
                  type="button"
                  class="btn btn-outline btn-sm"
                  :disabled="fileConversionActive"
                  @click="emit('goCalibrate', turn.followup.modelId)"
                >
                  去 5 s 试音校准
                </button>
              </template>
              <template v-else-if="turn.followup.kind === 'install_failed' && turn.followup.canLowerTier">
                <button
                  type="button"
                  class="btn btn-finder-luminous btn-sm"
                  :disabled="installBlocked"
                  @click="store.retryLowerTier()"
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
                      @error="store.markAvatarFailed(`card:${card.candidate_id ?? card.item_id ?? card.title}`)"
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
                      <span v-if="card.installed" class="text-micro font-bold state-ok shrink-0">已安装</span>
                    </div>

                    <div class="flex flex-wrap items-center gap-x-2 gap-y-1 text-xs text-ink-3">
                      <span v-if="card.source_name || card.source_id">{{ card.source_name || card.source_id }}</span>
                      <span v-if="card.license">{{ card.license }}</span>
                      <span v-if="card.size_bytes != null && card.size_bytes > 0" class="font-mono">
                        {{ formatBytes(card.size_bytes) }}
                      </span>
                      <span v-if="card.preflight_ok === false" class="chip chip-err">不兼容</span>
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
                        :disabled="installBlocked"
                        @click="store.openSavedItemInstallConfirm(submittedCandidates[card.candidate_id].itemId!, card.title)"
                      >
                        已存入 · 安装为模型
                      </button>
                      <button
                        type="button"
                        class="btn btn-outline btn-sm"
                        @click="store.openOverlay('staging')"
                      >
                        权重库
                      </button>
                    </template>
                    <template v-else>
                      <button
                        type="button"
                        class="btn btn-finder-luminous btn-sm flex-1"
                        :disabled="Boolean(activeDownload) || installBlocked"
                        @click="store.openCardConfirm(card, 'download_and_install')"
                      >
                        下载并安装
                      </button>
                      <button
                        type="button"
                        class="btn btn-outline btn-sm"
                        :disabled="Boolean(activeDownload) || importFrozen"
                        @click="store.openCardConfirm(card, 'download_only')"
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
                      :disabled="card.preflight_ok === false || installBlocked"
                      @click="store.openCardConfirm(card, 'install_staging')"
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
                    'text-xs font-bold shrink-0',
                    proposal.status === 'confirmed' || proposal.status === 'executed' ? 'state-ok'
                      : proposal.status === 'rejected' ? 'text-ink-3'
                        : proposal.status === 'failed' ? 'state-err' : 'state-warn',
                  ]"
                >
                  {{
                    proposal.status === 'confirmed' || proposal.status === 'executed' ? '已确认执行'
                      : proposal.status === 'rejected' ? '已取消'
                        : proposal.status === 'failed' ? '执行失败' : '等待确认'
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
                  @click="store.rejectProposal(proposal)"
                >
                  取消
                </button>
                <button
                  type="button"
                  :class="['btn btn-sm', proposal.action_type === 'delete_staging' ? 'btn-danger' : 'btn-finder-luminous']"
                  :disabled="
                    Boolean(proposalBusy[proposal.proposal_id])
                    || (proposal.action_type === 'install_models' && (!proposalCompliance[proposal.proposal_id] || installBlocked))
                  "
                  @click="store.confirmProposal(proposal)"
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
    <form class="finder-composer" @submit.prevent="store.sendPrompt()">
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
          @click="store.stopStreaming()"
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
        @click.self="store.closeOverlay()"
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
              @click="store.closeOverlay()"
            >
              <svg class="w-4 h-4" aria-hidden="true" fill="none" stroke="currentColor" stroke-width="2" viewBox="0 0 24 24">
                <path d="M18 6 6 18"/><path d="m6 6 12 12"/>
              </svg>
            </button>
          </div>

          <div class="finder-drawer-body space-y-4">
            <div v-if="importFrozen" class="finder-import-notice" role="status">
              当前有模型正在编译安装，仍可继续对话检索与查看记录（暂不可发起新下载或并发安装）。
            </div>
            <div v-else-if="fileConversionActive" class="finder-import-notice" role="status">
              当前有文件转换任务正在运行，仍可继续对话检索与查看记录，转换完成后可发起安装。
            </div>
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
                <ProgressBar :value="quotaPercent" label="权重库已用配额" />
                <div class="flex flex-wrap items-center justify-between gap-2 pt-1">
                  <button
                    type="button"
                    class="btn btn-outline btn-sm"
                    :disabled="stagingLoading"
                    @click="store.refreshStaging(false); store.loadImportHistory(10)"
                  >
                    <RefreshIcon :spinning="stagingLoading" size-class="w-3.5 h-3.5" />
                    <span>刷新</span>
                  </button>
                  <button
                    v-if="installedStagingItems.length"
                    type="button"
                    class="btn btn-outline btn-sm"
                    :disabled="cleanupBusy"
                    @click="store.cleanupInstalledStaging()"
                  >
                    {{ cleanupBusy ? '清理中…' : `清理已安装原件（${installedStagingItems.length}）` }}
                  </button>
                </div>
                <div
                  v-if="orphanDownloadBytes > 0"
                  class="flex flex-wrap items-center justify-between gap-2 pt-2 border-t border-edge-soft text-xs"
                >
                  <span class="text-ink-2">
                    未清理下载缓存：<span class="font-mono font-bold text-ink">{{ formatBytes(orphanDownloadBytes) }}</span>
                  </span>
                  <button
                    type="button"
                    class="btn btn-outline btn-sm"
                    :disabled="cleanupOrphansBusy"
                    @click="store.cleanupOrphanDownloads()"
                  >
                    {{ cleanupOrphansBusy ? '清理中…' : '清理下载缓存' }}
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
                        @error="store.markAvatarFailed(`stg:${item.item_id}`)"
                      >
                      <svg v-else class="w-4 h-4" aria-hidden="true" fill="none" stroke="currentColor" stroke-width="1.8" viewBox="0 0 24 24">
                        <path d="M9 18V5l12-2v13"/><circle cx="6" cy="18" r="3"/><circle cx="18" cy="16" r="3"/>
                      </svg>
                    </div>
                    <div class="min-w-0 flex-1 space-y-1">
                      <div class="flex items-center gap-1.5 min-w-0">
                        <span class="text-xs font-extrabold text-ink truncate">{{ item.display_name }}</span>
                        <span :class="['shrink-0', stagingItemPreflightStatus(item).cls]">
                          {{ stagingItemPreflightStatus(item).text }}
                        </span>
                        <span v-if="item.installed" class="text-micro font-bold state-ok shrink-0">已安装</span>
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
                      :disabled="isStagingItemIncompatible(item) || installBlocked"
                      @click="store.openStagingInstallConfirm(item)"
                    >
                      安装为模型
                    </button>
                    <button
                      type="button"
                      class="btn btn-outline btn-sm"
                      :disabled="Boolean(stagingItemBusy[item.item_id])"
                      @click="store.deleteStagingItem(item)"
                    >
                      {{ stagingItemBusy[item.item_id] ? '删除中…' : '删除原件' }}
                    </button>
                  </div>
                </li>
              </ul>

              <!-- 最近安装记录（紧凑展示成功/失败/取消 + 时间 + 失败建议） -->
              <section class="space-y-2 pt-3 border-t border-edge-soft" aria-label="最近安装记录">
                <div class="flex items-center justify-between gap-2">
                  <h4 class="text-xs font-extrabold text-ink uppercase tracking-wider">最近安装记录</h4>
                  <span v-if="importHistory.length" class="text-micro font-mono text-ink-3">
                    {{ importHistory.length }} 条
                  </span>
                </div>
                <p v-if="importHistoryError" class="text-xs state-err">{{ importHistoryError }}</p>
                <p v-else-if="importHistoryLoading && !importHistory.length" class="text-xs text-ink-3">正在读取安装记录…</p>
                <p v-else-if="!importHistory.length" class="text-xs text-ink-3">暂无最近安装记录</p>
                <ul v-else class="space-y-1.5 list-none">
                  <li
                    v-for="rec in importHistory"
                    :key="`${rec.job_id}:${rec.model_id}`"
                    class="rounded-xl border border-edge bg-surface px-3 py-2 space-y-1"
                  >
                    <div class="flex items-center justify-between gap-2 min-w-0">
                      <span class="text-xs font-bold text-ink truncate">{{ rec.display_name || rec.model_id }}</span>
                      <div class="flex items-center gap-2 shrink-0">
                        <span
                          :class="[
                            'text-micro font-bold',
                            rec.state === 'completed' ? 'state-ok'
                              : rec.state === 'failed' ? 'state-err' : 'text-ink-3',
                          ]"
                        >
                          {{ importHistoryStateLabel(rec.state) }}
                        </span>
                        <span
                          v-if="formatImportTimestamp(rec.finished_unix_ms ?? rec.started_unix_ms)"
                          class="text-micro font-mono text-ink-3 tabular-nums"
                        >
                          {{ formatImportTimestamp(rec.finished_unix_ms ?? rec.started_unix_ms) }}
                        </span>
                      </div>
                    </div>
                    <p v-if="importHistoryGuidanceText(rec)" class="text-micro state-err leading-relaxed">
                      {{ importHistoryGuidanceText(rec) }}
                    </p>
                  </li>
                </ul>
              </section>
            </template>

            <!-- 弹层 2：历史对话 -->
            <template v-else-if="activeOverlay === 'history'">
              <p class="text-xs text-ink-3">进入页面会自动恢复进行中或最近对话；点击「新对话」可随时开启空白会话，也可在此切换过往记录。</p>
              <div v-if="sessionsLoading" class="py-8 text-center text-xs text-ink-3">正在读取历史记录…</div>
              <div v-else-if="!sessions.length" class="rounded-xl border border-edge bg-surface px-4 py-8 text-center text-xs text-ink-3">
                暂无历史对话记录
              </div>
              <ul v-else class="space-y-2 list-none">
                <li
                  v-for="item in sessions"
                  :key="item.session_id"
                  :class="['rounded-xl border border-edge bg-surface p-3 flex items-center gap-2', { 'border-[color:var(--state-ok)]': item.session_id === sessionId }]"
                >
                  <button
                    type="button"
                    class="flex-1 min-w-0 text-left bg-transparent border-0 p-0 cursor-pointer"
                    :aria-label="`恢复历史 ${item.title || '未命名对话'}`"
                    @click="store.openSession(item)"
                  >
                    <div class="flex items-center gap-1.5 min-w-0">
                      <p class="text-xs font-extrabold text-ink truncate">{{ item.title || '未命名对话' }}</p>
                      <span v-if="item.running" class="finder-live-badge shrink-0">进行中</span>
                    </div>
                    <p class="text-micro text-ink-3 mt-0.5">
                      {{ item.message_count }} 条消息
                      <template v-if="item.updated_at"> · {{ item.updated_at }}</template>
                    </p>
                  </button>
                  <button
                    type="button"
                    class="btn btn-outline btn-sm shrink-0"
                    :aria-label="`删除历史 ${item.title}`"
                    @click="store.removeSession(item)"
                  >
                    删除
                  </button>
                </li>
              </ul>
            </template>

            <!-- 弹层 3：设置（BYOK 接口、检索步数、可选站点令牌、分组数据源开关） -->
            <template v-else-if="activeOverlay === 'settings'">
              <form class="space-y-4" @submit.prevent="store.saveSettings()">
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
                        <span class="text-micro font-mono font-bold state-ok">{{ config.api_key_hint || '已配置' }}</span>
                        <button
                          type="button"
                          class="link-muted text-micro"
                          @click="settingsClearApiKey = true; settingsApiKey = ''"
                        >
                          清除密钥
                        </button>
                      </div>
                      <span v-else-if="settingsClearApiKey" class="text-micro font-bold state-warn">保存后将清除</span>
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

                  <div class="space-y-1.5 pt-1">
                    <div class="flex items-center justify-between gap-2">
                      <label for="finder-max-tool-steps" class="form-label">最大检索步数</label>
                      <span class="text-micro font-mono text-ink-3">
                        {{ settingsMaxToolSteps === 0 ? '不限制（默认）' : `${settingsMaxToolSteps} 步` }}
                      </span>
                    </div>
                    <div class="flex flex-wrap items-center gap-1.5">
                      <button
                        v-for="preset in FINDER_MAX_TOOL_STEPS_PRESETS"
                        :key="preset.value"
                        type="button"
                        :class="['finder-step-preset', { 'is-active': settingsMaxToolSteps === preset.value }]"
                        @click="settingsMaxToolSteps = preset.value"
                      >
                        {{ preset.label }}
                      </button>
                      <input
                        id="finder-max-tool-steps"
                        v-model.number="settingsMaxToolSteps"
                        type="number"
                        :min="FINDER_MAX_TOOL_STEPS_MIN"
                        :max="FINDER_MAX_TOOL_STEPS_MAX"
                        step="1"
                        class="field w-20 px-2.5 py-1.5 text-xs font-mono ml-auto"
                        aria-label="自定义最大检索步数"
                      >
                    </div>
                    <p class="text-micro text-ink-3 leading-relaxed">
                      0 表示不限制（默认）；设为 1～200 时，到达上限后会自动整理已有结果再收尾。
                    </p>
                  </div>
                </div>

                <div class="space-y-2.5 pt-3 border-t border-edge-soft">
                  <h4 class="text-xs font-extrabold text-ink uppercase tracking-wider">可选社区令牌</h4>
                  <div v-for="slot in tokenSlotEntries" :key="slot.slot" class="space-y-1">
                    <div class="flex items-center justify-between gap-2">
                      <label :for="`finder-token-${slot.slot}`" class="form-label">{{ slot.label }}</label>
                      <div v-if="config?.token_slots?.[slot.slot]?.configured && !settingsTokenClears[slot.slot]" class="flex items-center gap-1.5">
                        <span class="text-micro font-mono font-bold state-ok">{{ config.token_slots[slot.slot].hint || '已配置' }}</span>
                        <button
                          type="button"
                          class="link-muted text-micro"
                          @click="settingsTokenClears[slot.slot] = true; settingsTokenInputs[slot.slot] = ''"
                        >
                          清除
                        </button>
                      </div>
                      <span v-else-if="settingsTokenClears[slot.slot]" class="text-micro font-bold state-warn">保存后清除</span>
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

                <div class="space-y-3 pt-3 border-t border-edge-soft">
                  <div class="flex items-center justify-between gap-2">
                    <h4 class="text-xs font-extrabold text-ink uppercase tracking-wider">公开数据源</h4>
                    <button
                      type="button"
                      class="btn btn-outline btn-sm"
                      :disabled="sourcesLoading"
                      @click="store.reloadSources()"
                    >
                      <RefreshIcon :spinning="sourcesLoading" size-class="w-3.5 h-3.5" />
                      <span>刷新数据源</span>
                    </button>
                  </div>
                  <div v-if="!sources.length" class="text-xs text-ink-3">暂无可用数据源</div>
                  <div v-else class="space-y-3">
                    <div v-for="group in groupedSources" :key="group.key" class="space-y-1.5">
                      <p v-if="groupedSources.length > 1" class="text-micro font-bold text-ink-3">
                        {{ group.label }}
                      </p>
                      <ul class="space-y-1.5 list-none">
                        <li
                          v-for="src in group.sources"
                          :key="src.name"
                          class="rounded-xl border border-edge bg-surface px-3 py-2 flex items-center justify-between gap-2"
                        >
                          <label class="flex items-center gap-2 text-xs font-bold text-ink cursor-pointer min-w-0 flex-1">
                            <input
                              type="checkbox"
                              :checked="settingsEnabledSources.includes(src.name)"
                              class="accent-[color:var(--state-ok)]"
                              @change="store.toggleSourceEnabled(src.name)"
                            >
                            <span class="truncate">{{ src.display_name }}</span>
                          </label>
                          <div class="flex items-center gap-1.5 shrink-0 text-micro text-ink-3">
                            <span v-if="src.default_enabled === false" class="text-ink-3">默认关闭</span>
                            <span v-if="src.region === 'domestic'" class="font-bold state-ok">国内首选</span>
                            <span v-else-if="src.region === 'global'">国际备选</span>
                            <span>{{ sourceKindLabel(src.asset_kinds) }}</span>
                          </div>
                        </li>
                      </ul>
                    </div>
                  </div>
                </div>

                <div class="flex items-center justify-end gap-2 pt-2 border-t border-edge-soft">
                  <button type="button" class="btn btn-outline btn-md" :disabled="settingsSaving" @click="store.closeOverlay()">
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
                安装与本机适配期间将短暂暂停实时音频与变声服务，完成后自动恢复并载入角色列表；期间仍可继续与 AI 对话检索。
              </template>
            </p>
          </div>

          <dl class="rounded-xl bg-subtle p-3 text-xs space-y-1.5">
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
              :disabled="!complianceChecked || confirmBusy || (confirmAction.mode === 'download_only' ? importFrozen : installBlocked)"
              @click="store.executeConfirmedAction()"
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
