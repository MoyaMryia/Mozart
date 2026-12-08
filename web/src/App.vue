<script setup lang="ts">
import { computed, nextTick, onMounted, onUnmounted, provide, ref, watch } from 'vue';
import { client, modelAvatarUrl } from './api';
import { applyAvatarTheme, clearAvatarTheme, extractAvatarVibrantHsl } from './avatarTheme';
import { NOTICE_MS, useConsole } from './useConsole';
import { FINDER_STORE_KEY, useFinder } from './useFinder';
import { serviceLabel } from './messages';
import { activeImportStageLabel, findCurrentModel, modelsHashFor, parseModelsHash, type ModelWorkspaceTab } from './models';
import { systemActivity } from './system';
import RefreshIcon from './components/RefreshIcon.vue';
import ResourceStats from './components/ResourceStats.vue';
import ConnectionLog from './components/ConnectionLog.vue';
import SystemPanel from './components/SystemPanel.vue';
import FilesPanel from './components/FilesPanel.vue';
import DevicesPanel from './components/DevicesPanel.vue';
import ActiveModelCard from './components/ActiveModelCard.vue';
import ModelsWorkspace from './components/ModelsWorkspace.vue';
import ParamsPanel from './components/ParamsPanel.vue';
import BroadcastPanel from './components/BroadcastPanel.vue';
import SubtitlesPanel from './components/SubtitlesPanel.vue';
import PendingResult from './components/PendingResult.vue';
import AlertBanner from './components/AlertBanner.vue';
import SystemBanner, { type SystemBannerItem } from './components/SystemBanner.vue';
import ToastStack, { type ToastItem } from './components/ToastStack.vue';
import MobileNav, { MOBILE_SECTIONS, type MobileSection } from './components/MobileNav.vue';
import { services, type OutputMode, type OutputPhase } from './contracts';

const MODE_LABELS: Record<OutputMode, string> = {
  direct: '直出',
  rvc: '变声',
  broadcast: '翻译播报',
};
const MODE_OPTIONS: ReadonlyArray<{ value: OutputMode; label: string }> = [
  { value: 'direct', label: MODE_LABELS.direct },
  { value: 'rvc', label: MODE_LABELS.rvc },
  { value: 'broadcast', label: MODE_LABELS.broadcast },
];
const PHASE_LABELS: Record<Exclude<OutputPhase, 'applied'>, string> = {
  closing_speech: '停止播报中',
  configuring_playout: '切换输出中',
  routing: '切换路由中',
  opening_speech: '开启播报中',
  reattaching_playout: '恢复输出中',
};

const ERROR_GROUPS = {
  files: ['files', 'fileList'],
  devices: ['mute', 'devices', 'deviceList', 'captureBaseline', 'playbackBaseline'],
  voiceSwitch: ['model', 'models', 'modelManage'],
  voiceImport: ['modelImport', 'modelManage'],
  activeCard: ['model', 'models', 'modelManage', 'modelImport'],
} as const;

const ui = useConsole();
const { status, health, ready, adapterOnline, busy, writing, reloading, notice, noticeId, errors, models, preset, devices, jobs, paused,
  lifecycleAction, restartingService, switchingModelName,
  records, subtitleState, subtitleError, subtitleStorageError, subtitleStreamDegraded, statusStreamState, statusStreamError, statusStreamDegraded, downloadSupported,
  uploadGeneration, baselines, filesFresh, devicesFresh, modelsFresh, presetFresh, unknowns, manualPending,
  calibrationPhase, calibrationCountdown, calibrationResult, calibrationBusy,
  modelImport, modelImportActive, fileConversionActive, busyFileModelIds, importCompletedRevision } = ui;
const activeModelId = computed(() => status.value?.rvc?.model_id ?? models.value.find(item => item.loaded)?.id ?? '');
const activeModel = computed(() => (ready.value ? findCurrentModel(models.value, activeModelId.value) : null));
const activeAvatarUrl = computed(() => {
  const model = activeModel.value;
  const version = model?.meta?.avatar_version;
  if (!ready.value || !model || !version) return null;
  return modelAvatarUrl(model.id, version);
});
// 将 AI 找音色状态提升至应用根生命周期：切分页或返回控制台绝不断流、不丢会话状态。
const finder = useFinder({
  models,
  activeModelId,
  modelImport,
  modelImportActive,
  fileConversionActive,
  notify: ui.setNotice,
  refreshModels: ui.refreshModels,
});
provide(FINDER_STORE_KEY, finder);
const needsModelRefreshOnSwitch = ref(false);
watch(importCompletedRevision, () => {
  needsModelRefreshOnSwitch.value = true;
});
const theme = ref<'light' | 'dark'>('light');
const activeSection = ref<MobileSection>('live');
const initialHashTab = typeof window !== 'undefined' ? parseModelsHash(window.location.hash) : null;
const view = ref<'console' | 'models'>(initialHashTab ? 'models' : 'console');
const modelTab = ref<ModelWorkspaceTab>(initialHashTab ?? 'switch');
const activity = computed(() => systemActivity(status.value, ready.value));
const modeValue = computed<OutputMode | ''>(() => {
  if (!ready.value || !status.value) return '';
  if (status.value.output_mode) return status.value.output_mode.requested;
  return status.value.bridge?.speech_enabled ? 'broadcast' : status.value.route.desired;
});
const modeActual = computed(() => {
  if (!ready.value || !status.value) return { text: '实际：未知', visible: true };
  const om = status.value.output_mode;
  if (om) {
    if (om.applied) return { text: `实际：${MODE_LABELS[om.applied]}`, visible: om.applied !== om.requested };
    return { text: '', visible: false };
  }
  const base = `实际：${MODE_LABELS[status.value.route.active]}`;
  const text = status.value.bridge?.speech_enabled ? `${base} + 播报` : base;
  return { text, visible: status.value.route.active !== status.value.route.desired };
});
const routeTransitionText = computed(() => {
  if (ready.value && status.value?.output_mode && !status.value.output_mode.applied) {
    const om = status.value.output_mode;
    const target = MODE_LABELS[om.requested];
    const phase = om.phase === 'applied' ? '同步中' : PHASE_LABELS[om.phase];
    return `正在切换至${target} · ${phase}`;
  }
  if (busy.value.route) return '正在切换输出模式…';
  return '';
});
const anyServiceStarting = computed(() =>
  ready.value && !!status.value && services.some(name => status.value?.processes[name]?.state === 'starting'),
);
const restartingNames = computed(() => {
  if (restartingService.value) return serviceLabel(restartingService.value);
  if (!ready.value || !status.value) return '';
  const active = services
    .filter(name => status.value?.processes[name]?.state === 'restarting')
    .map(serviceLabel);
  return active.join('、');
});
const translateEnabled = computed(() => ready.value && !!status.value?.bridge?.translate_enabled);
const broadcastVisible = computed(() => ready.value && !!status.value && (
  status.value.output_mode?.requested === 'broadcast'
  || status.value.output_mode?.applied === 'broadcast'
  || (status.value.output_mode == null && !!status.value.bridge?.speech_enabled)
));
const muted = computed(() => ready.value && !!status.value?.mute);
const systemBlocked = computed(() => !ready.value || !!unknowns.value.system.length);
const routeDisabled = computed(() =>
  busy.value.route || systemBlocked.value || !status.value || modelImportActive.value || calibrationBusy.value,
);
const joinErrors = (keys: readonly (keyof typeof errors.value)[]) => keys.map(key => errors.value[key]).filter(Boolean).join('\n');
const filesError = computed(() => joinErrors(ERROR_GROUPS.files));
const devicesError = computed(() => joinErrors(ERROR_GROUPS.devices));
const voiceSwitchError = computed(() => joinErrors(ERROR_GROUPS.voiceSwitch));
const voiceImportError = computed(() => joinErrors(ERROR_GROUPS.voiceImport));
const activeCardError = computed(() => joinErrors(ERROR_GROUPS.activeCard));
const subtitleProblem = computed(() => [subtitleError.value, subtitleStorageError.value].filter(Boolean).join('；'));
// 与默认预设的差异同时看服务端标记和当前生效参数，页面外的改动也能及时反映。
const presetDirty = computed(() => !!preset.value && presetFresh.value &&
  (preset.value.dirty || (status.value?.rvc_params ? JSON.stringify(preset.value.preset_values) !== JSON.stringify(status.value.rvc_params) : false)));

const systemBanners = computed<SystemBannerItem[]>(() => {
  const list: SystemBannerItem[] = [];
  if (!adapterOnline.value) {
    list.push({
      id: 'offline',
      tone: 'error',
      message: errors.value.connection || '未连接到设备服务，当前状态已暂停更新',
      retryable: true,
    });
  } else if (errors.value.status) {
    list.push({
      id: 'status',
      tone: 'error',
      message: errors.value.status,
      retryable: true,
    });
  }
  if (statusStreamDegraded.value) {
    list.push({ id: 'status-degraded', tone: 'warn', message: `实时状态同步异常：${statusStreamDegraded.value}` });
  }
  if (subtitleStreamDegraded.value) {
    list.push({ id: 'subtitle-degraded', tone: 'warn', message: `实时字幕同步异常：${subtitleStreamDegraded.value}` });
  }
  if (health.value?.uploads.retained) {
    list.push({
      id: 'retained',
      tone: 'warn',
      message: `有 ${health.value.uploads.retained} 个未确认的上传暂存：${health.value.uploads.reasons.join('；')}`,
    });
  }
  return list;
});

const toasts = computed<ToastItem[]>(() => {
  const list: ToastItem[] = [];
  if (routeTransitionText.value) {
    list.push({ id: 'process-route', tone: 'progress', message: routeTransitionText.value });
  }
  if (busy.value.lifecycle || anyServiceStarting.value) {
    list.push({
      id: 'process-lifecycle',
      tone: 'progress',
      message: lifecycleAction.value === 'down' ? '正在停止系统服务…' : '正在启动系统服务…',
    });
  }
  if (restartingNames.value) {
    list.push({ id: 'process-restart', tone: 'progress', message: `正在重启${restartingNames.value}…` });
  }
  if (busy.value.model) {
    list.push({
      id: 'process-model',
      tone: 'progress',
      message: switchingModelName.value ? `正在切换至「${switchingModelName.value}」…` : '正在切换角色…',
    });
  }
  if (manualPending.value !== null) {
    list.push({
      id: 'process-manual',
      tone: 'progress',
      message: manualPending.value ? '正在开启手动调参…' : '正在切换为自动模式…',
    });
  }
  if (modelImportActive.value && !(view.value === 'models' && (modelTab.value === 'import' || modelTab.value === 'finder'))) {
    const percent = modelImport.value?.percent ?? 0;
    const stage = activeImportStageLabel(modelImport.value?.stage);
    list.push({
      id: 'process-import',
      tone: 'progress',
      message: `角色导入中（${percent}%）· ${stage}`,
      progress: percent,
      actionLabel: '查看进度',
    });
  }
  if (errors.value.lifecycle) list.push({ id: 'lifecycle', tone: 'error', message: errors.value.lifecycle, dismissible: true });
  if (errors.value.theme) list.push({ id: 'theme', tone: 'warn', message: errors.value.theme, dismissible: true });
  if (notice.value) {
    list.push({
      id: `notice-${noticeId.value}`,
      tone: 'info',
      message: notice.value,
      dismissible: true,
      durationMs: NOTICE_MS,
    });
  }
  return list;
});

const sectionAlerts = computed<Record<MobileSection, boolean>>(() => ({
  live: Boolean(errors.value.route || errors.value.translate || errors.value.speech || unknowns.value.speech.length || unknowns.value.system.length || (ready.value && status.value?.output_mode?.last_error)),
  voice: Boolean(voiceSwitchError.value || voiceImportError.value || errors.value.modelMeta || errors.value.preset || errors.value.params || devicesError.value || unknowns.value.params.length || unknowns.value.devices.length || unknowns.value.modelOps.length || unknowns.value.modelImport.length),
  files: Boolean(filesError.value || unknowns.value.files.length),
  system: Boolean(errors.value.system || (ready.value && status.value?.degraded.length)),
}));

function chooseMode(value: OutputMode) {
  if (routeDisabled.value || value === modeValue.value) return;
  void ui.perform('route', () => client.mode(value), { context: '切换路由' });
}
function dismissToast(id: string) {
  if (id.startsWith('notice-')) ui.dismissNotice();
  else if (id === 'lifecycle') ui.dismissError('lifecycle');
  else if (id === 'theme') ui.dismissError('theme');
}
function onToastAction(id: string) {
  if (id === 'process-import') openModels('import');
}
function onToastPause(id: string) {
  if (id.startsWith('notice-')) ui.pauseNotice();
}
function onToastResume(id: string) {
  if (id.startsWith('notice-')) ui.resumeNotice();
}
function dismissErrorGroup(group: keyof typeof ERROR_GROUPS) {
  for (const key of ERROR_GROUPS[group]) ui.dismissError(key);
}

function skipToContent(event: MouseEvent) {
  event.preventDefault();
  const main = document.getElementById('content');
  main?.focus();
  main?.scrollIntoView?.({ block: 'start' });
}

function openModels(tab: ModelWorkspaceTab) {
  modelTab.value = tab;
  view.value = 'models';
  const targetHash = modelsHashFor(tab);
  if (typeof window !== 'undefined' && window.location.hash !== targetHash) {
    window.history.pushState(null, '', targetHash);
  }
}

function setModelTab(tab: ModelWorkspaceTab) {
  modelTab.value = tab;
  const targetHash = modelsHashFor(tab);
  if (typeof window !== 'undefined' && view.value === 'models' && window.location.hash !== targetHash) {
    window.history.replaceState(null, '', targetHash);
  }
}

function closeModels() {
  view.value = 'console';
  if (typeof window !== 'undefined' && parseModelsHash(window.location.hash) !== null) {
    window.history.pushState(null, '', `${window.location.pathname}${window.location.search}`);
  }
}

async function goCalibrate(modelId?: string) {
  if (modelId && modelId !== activeModelId.value) {
    await ui.useModel(modelId);
  }
  closeModels();
  await nextTick();
  document.querySelector('section[aria-label="变声参数"]')?.scrollIntoView?.({ behavior: 'smooth', block: 'center' });
  ui.setNotice('已回到控制台变声参数，点击「一键试音校准」即可开始 5 秒试音。');
}

function syncFromHash() {
  if (typeof window === 'undefined') return;
  if (window.location.hash === '#content') return;
  const tab = parseModelsHash(window.location.hash);
  if (tab) {
    modelTab.value = tab;
    view.value = 'models';
  } else {
    view.value = 'console';
  }
}

function jumpSection(section: MobileSection) {
  activeSection.value = section;
  const target = document.getElementById(`sec-${section}`);
  target?.scrollIntoView({ behavior: 'smooth', block: 'start' });
}

function resolveInitialTheme(): 'light' | 'dark' {
  if (document.documentElement.dataset.theme === 'dark') return 'dark';
  if (typeof window !== 'undefined' && typeof window.matchMedia === 'function') {
    return window.matchMedia('(prefers-color-scheme: dark)').matches ? 'dark' : 'light';
  }
  return 'light';
}
function syncMetaThemeColor() {
  if (typeof document === 'undefined') return;
  const bg = getComputedStyle(document.documentElement).getPropertyValue('--bg').trim();
  if (bg) document.getElementById('meta-theme-color')?.setAttribute('content', bg);
}
function applyTheme() {
  document.documentElement.dataset.theme = theme.value;
  syncMetaThemeColor();
}
let avatarThemeGen = 0;
watch([activeAvatarUrl, theme], ([url, mode]) => {
  if (typeof document === 'undefined') return;
  const gen = ++avatarThemeGen;
  if (!url) {
    clearAvatarTheme(document.documentElement);
    syncMetaThemeColor();
    return;
  }
  void extractAvatarVibrantHsl(url).then(hsl => {
    if (gen !== avatarThemeGen) return;
    applyAvatarTheme(document.documentElement, hsl, mode);
    syncMetaThemeColor();
  });
}, { immediate: true });
function toggleTheme() {
  theme.value = theme.value === 'light' ? 'dark' : 'light';
  applyTheme();
  try { localStorage.setItem('mozart-theme', theme.value); ui.dismissError('theme'); }
  catch (error) {
    if (!(error instanceof DOMException && error.name === 'SecurityError')) throw error;
    ui.setError('theme', '浏览器拒绝保存主题；本次选择仅在当前页面有效。');
  }
}

const scrolledPastHeader = ref(false);
function syncHeaderScroll() {
  scrolledPastHeader.value = typeof window !== 'undefined' && window.scrollY > 120;
}

let sectionObserver: IntersectionObserver | undefined;
function connectSectionObserver() {
  sectionObserver?.disconnect();
  sectionObserver = undefined;
  if (view.value !== 'console' || typeof IntersectionObserver === 'undefined') return;
  const visibleSections = new Set<MobileSection>();
  sectionObserver = new IntersectionObserver(entries => {
    for (const entry of entries) {
      const id = entry.target.id.slice('sec-'.length) as MobileSection;
      if (entry.isIntersecting) visibleSections.add(id);
      else visibleSections.delete(id);
    }
    const next = MOBILE_SECTIONS.find(id => visibleSections.has(id));
    if (next) activeSection.value = next;
  }, { rootMargin: '-12% 0px -65% 0px', threshold: 0 });
  for (const id of MOBILE_SECTIONS) {
    const el = document.getElementById(`sec-${id}`);
    if (el) sectionObserver.observe(el);
  }
}
watch([view, modelTab], ([nextView, nextTab]) => {
  if (nextView === 'models' && nextTab === 'switch' && ready.value && (!modelsFresh.value || needsModelRefreshOnSwitch.value)) {
    needsModelRefreshOnSwitch.value = false;
    void ui.refreshModels();
  }
});
watch(view, () => {
  connectSectionObserver();
  syncHeaderScroll();
}, { flush: 'post' });
onMounted(() => {
  try {
    const saved = localStorage.getItem('mozart-theme');
    if (saved === 'dark' || saved === 'light') theme.value = saved;
    else if (saved !== null) {
      theme.value = resolveInitialTheme();
      ui.setError('theme', '已保存的主题值无效，已回退为默认主题。');
    } else {
      theme.value = resolveInitialTheme();
    }
  } catch (error) {
    if (!(error instanceof DOMException && error.name === 'SecurityError')) throw error;
    theme.value = resolveInitialTheme();
    ui.setError('theme', '浏览器拒绝读取主题设置。');
  }
  applyTheme();
  syncHeaderScroll();
  window.addEventListener('scroll', syncHeaderScroll, { passive: true });
  window.addEventListener('hashchange', syncFromHash);
  window.addEventListener('popstate', syncFromHash);
  connectSectionObserver();
});
onUnmounted(() => {
  avatarThemeGen += 1;
  if (typeof document !== 'undefined') clearAvatarTheme(document.documentElement);
  finder.dispose();
  window.removeEventListener('scroll', syncHeaderScroll);
  window.removeEventListener('hashchange', syncFromHash);
  window.removeEventListener('popstate', syncFromHash);
  sectionObserver?.disconnect();
});
</script>

<template>
  <a href="#content" class="sr-only focus:not-sr-only focus:absolute focus:top-2 focus:left-2 skip-link focus:px-4 focus:py-2 focus:z-50 rounded-sm text-xs font-mono shadow-md" @click="skipToContent">跳到控制台</a>

  <div class="app-frame md:flex-1 md:min-h-0">
  <!-- 顶部状态导航条：移动端 3 行清晰分组，桌面端单行居中。 -->
  <header class="app-header grid grid-cols-[1fr_auto_auto] md:flex md:flex-nowrap items-center md:justify-center gap-x-2 gap-y-3.5 md:gap-3 px-4 pt-[max(1rem,env(safe-area-inset-top))] pb-3.5 md:px-8 md:py-3.5 bg-app shrink-0">
    <div class="flex items-center gap-2.5 md:gap-2 min-w-0 pl-2.5 md:pl-0 md:order-1">
      <h1 class="text-2xl md:text-lg font-extrabold tracking-tight text-ink shrink-0" translate="no">
        <button
          v-if="view === 'models'"
          type="button"
          class="bg-transparent border-0 p-0 text-inherit font-inherit tracking-inherit cursor-pointer rounded-sm focus-visible:outline focus-visible:outline-2 focus-visible:outline-[color:var(--ink)] focus-visible:outline-offset-2"
          aria-label="MOZART，返回控制台"
          title="返回控制台"
          @click="closeModels"
        >MOZART</button>
        <template v-else>MOZART</template>
      </h1>
      <div class="flex items-center gap-1.5 min-w-0" :title="activity.stateText" :aria-label="activity.stateText" role="img">
        <span class="relative inline-flex items-center justify-center shrink-0">
          <svg v-if="activity.running || activity.starting" :class="['system-state-icon', activity.stateTone, { 'state-pulse': activity.starting }]" aria-hidden="true" fill="currentColor" viewBox="0 0 48 48"><path d="M24 2a22 22 0 1 0 0 44 22 22 0 0 0 0-44Z"/><path fill="#fff" d="m20 15 14 9-14 9V15Z"/></svg>
          <svg v-else :class="['system-state-icon', activity.stateTone]" aria-hidden="true" fill="currentColor" viewBox="0 0 48 48"><path d="M24 2a22 22 0 1 0 0 44 22 22 0 0 0 0-44Z"/><path fill="#fff" d="M16 16h16v16H16V16Z"/></svg>
        </span>
        <span :class="['md:hidden text-xs font-bold truncate', activity.stateTone]">{{ activity.stateText }}</span>
      </div>
    </div>

    <div class="col-span-3 md:col-span-1 md:order-2 transport-control transport-control-2 transport-compact shrink-0" role="group" aria-label="系统运行控制">
      <button type="button" data-state="running" class="transport-button" aria-label="启动系统" title="启动业务服务组" :aria-pressed="activity.running" :class="{ 'is-active': activity.running }" :disabled="busy.lifecycle || !!unknowns.system.length || modelImportActive" @click="ui.systemUp()">
        <svg class="w-[18px] h-[18px] md:w-4 md:h-4" aria-hidden="true" fill="currentColor" viewBox="0 0 24 24"><path d="M8 5v14l11-7L8 5Z"/></svg>
        <span class="text-sm md:text-tiny font-bold">启动系统</span>
      </button>
      <button type="button" data-state="stopped" class="transport-button" aria-label="停止系统" :title="fileConversionActive ? '文件转换进行中，暂不可停止业务服务' : '停止业务服务组；daemon 与页面保持在线'" :aria-pressed="ready && !!status && !activity.running" :class="{ 'is-active': ready && !!status && !activity.running }" :disabled="busy.lifecycle || systemBlocked || !status || modelImportActive || fileConversionActive" @click="ui.systemDown()">
        <svg class="w-[18px] h-[18px] md:w-4 md:h-4" aria-hidden="true" fill="currentColor" viewBox="0 0 24 24"><path d="M6 6h12v12H6V6Z"/></svg>
        <span class="text-sm md:text-tiny font-bold">停止系统</span>
      </button>
    </div>

    <button type="button" class="col-start-2 row-start-1 md:order-3 icon-button shrink-0" aria-label="刷新" title="刷新状态" :disabled="writing || reloading" @click="ui.reload()">
      <RefreshIcon :spinning="reloading" size-class="w-[22px] h-[22px] md:w-4 md:h-4" />
    </button>

    <ResourceStats class="col-span-3 md:col-span-1 md:order-4" :online="adapterOnline" :ready="ready" :status="status" />

    <button type="button" class="col-start-3 row-start-1 md:order-5 icon-button theme-toggle shrink-0" :aria-pressed="theme === 'dark'" aria-label="切换亮暗主题" :title="theme === 'dark' ? '切换到亮色主题' : '切换到暗色主题'" @click="toggleTheme">
      <svg v-if="theme === 'dark'" class="w-[22px] h-[22px] md:w-4 md:h-4" aria-hidden="true" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" viewBox="0 0 24 24"><circle cx="12" cy="12" r="4"/><path d="M12 2v2m0 16v2M4.93 4.93l1.41 1.41m11.32 11.32 1.41 1.41M2 12h2m16 0h2M4.93 19.07l1.41-1.41M17.66 6.34l1.41-1.41"/></svg>
      <svg v-else class="w-[22px] h-[22px] md:w-4 md:h-4" aria-hidden="true" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" viewBox="0 0 24 24"><path d="M21 12.79A9 9 0 1 1 11.21 3 7 7 0 0 0 21 12.79Z"/></svg>
    </button>
  </header>

  <SystemBanner :items="systemBanners" :reloading="reloading" :refresh-blocked="writing" @retry="ui.reload()" />

  <!-- 独立模型整页视图：保留顶栏，隐藏主页字幕/文件/右侧栏与底部导航 -->
  <main v-if="view === 'models'" id="content" tabindex="-1" class="flex-1 min-h-0 flex flex-col px-4 pt-1.5 pb-6 md:px-5 md:py-4 bg-app overflow-visible md:overflow-y-auto outline-none">
    <ModelsWorkspace
      :active-tab="modelTab"
      :finder-active="finder.hasActiveBackgroundWork.value"
      :models="models"
      :active-model-id="activeModelId"
      :model-import="modelImport"
      :model-import-active="modelImportActive"
      :file-conversion-active="fileConversionActive"
      :busy-file-model-ids="busyFileModelIds"
      :ready="ready"
      :models-fresh="modelsFresh"
      :system-blocked="systemBlocked"
      :busy-switch="busy.model || calibrationBusy"
      :busy-meta="busy.modelMeta"
      :busy-import="busy.modelImport"
      :busy-manage="busy.modelManage"
      :reloading="reloading"
      :refresh-blocked="writing"
      :switch-error="voiceSwitchError"
      :meta-error="errors.modelMeta"
      :import-error="voiceImportError"
      :manage-error="errors.modelManage"
      :unknowns="unknowns.modelOps"
      :import-unknowns="unknowns.modelImport"
      :ack-import-ready="ui.canAcknowledge('modelImport')"
      :manual-import-ack="ui.needsManualAck('modelImport')"
      :system-unknowns="unknowns.system"
      @update:active-tab="setModelTab"
      @back="closeModels"
      @use-model="ui.useModel"
      @save-meta="(id, patch, done) => void ui.saveModelMeta(id, patch).then(done)"
      @upload-avatar="(id, file, done) => void ui.uploadModelAvatar(id, file).then(done)"
      @clear-avatar="(id, done) => void ui.clearModelAvatar(id).then(done)"
      @submit-import="(payload, done) => void ui.submitModelImport(payload).then(done)"
      @cancel-import="jobId => void ui.cancelModelImport(jobId)"
      @remove-model="(id, done) => void ui.removeModel(id).then(done)"
      @reload-models="() => void ui.reloadModels()"
      @refresh-status="ui.reload()"
      @go-calibrate="modelId => void goCalibrate(modelId)"
      @notify="ui.setNotice"
      @acknowledge-import="ui.acknowledge('modelImport')"
      @dismiss-switch-error="dismissErrorGroup('voiceSwitch')"
      @dismiss-meta-error="ui.dismissError('modelMeta')"
      @dismiss-import-error="dismissErrorGroup('voiceImport')"
      @dismiss-manage-error="ui.dismissError('modelManage')"
    />
  </main>

  <!-- 主页控制台：移动端按实时操作优先级单列排布；桌面端左会话文件 / 右控制设备 -->
  <main v-else id="content" tabindex="-1" class="flex-1 min-h-0 flex flex-col gap-5 px-4 pt-1.5 pb-[calc(6rem+env(safe-area-inset-bottom))] md:p-0 md:gap-0 md:grid md:grid-cols-[1fr_340px] bg-app overflow-visible md:overflow-hidden outline-none">

    <div class="workspace contents md:flex md:flex-col md:flex-1 md:min-h-0 md:gap-3 md:px-5 md:py-4 md:w-full md:overflow-y-auto md:h-full">
      <ActiveModelCard
        class="order-3 md:order-none"
        :models="models"
        :active-model-id="activeModelId"
        :model-import="modelImport"
        :model-import-active="modelImportActive"
        :file-conversion-active="fileConversionActive"
        :ready="ready"
        :models-fresh="modelsFresh"
        :system-blocked="systemBlocked"
        :busy-switch="busy.model || calibrationBusy"
        :reloading="reloading"
        :refresh-blocked="writing"
        :error="activeCardError"
        :unknowns="unknowns.modelOps"
        :import-unknowns="unknowns.modelImport"
        :system-unknowns="unknowns.system"
        :ack-import-ready="ui.canAcknowledge('modelImport')"
        :manual-import-ack="ui.needsManualAck('modelImport')"
        :busy-import="busy.modelImport"
        @use-model="ui.useModel"
        @open-models="openModels"
        @refresh-status="ui.reload()"
        @acknowledge-import="ui.acknowledge('modelImport')"
        @dismiss-error="dismissErrorGroup('activeCard')"
      />
      <SubtitlesPanel class="order-2 md:order-none" :records="records" :state="subtitleState" />
      <div id="sec-files" class="order-5 md:order-none scroll-mt-4">
        <FilesPanel :key="uploadGeneration" :jobs="jobs" :paused="paused" :ready="ready && filesFresh && !modelImportActive" :busy="busy.files" :reloading="reloading" :refresh-blocked="writing"
          :ack-ready="ui.canAcknowledge('files')" :manual-ack="ui.needsManualAck('files')" :download-supported="downloadSupported" :error="filesError" :unknowns="unknowns.files" @acknowledge="ui.acknowledge('files')"
          @submit="ui.submit" @cancel="jobId => ui.perform('files', () => client.cancel(jobId), { message: '已取消转换任务', context: '取消转换任务' })"
          @pause="value => ui.perform('files', () => client.pause(value), { context: value ? '暂停队列' : '继续队列' })" @refresh="ui.reloadFiles()" @download="ui.download"
          @dismiss-error="dismissErrorGroup('files')" />
      </div>
      <ConnectionLog class="order-7 md:order-none" :status="status" :ready="ready" :status-stream-state="statusStreamState" :status-stream-error="statusStreamError" :subtitle-state="subtitleState" :subtitle-error="subtitleProblem" />
    </div>

    <aside class="right-sidebar contents md:flex md:flex-col md:gap-5 md:p-4 md:border-l md:border-edge-soft bg-app md:overflow-y-auto md:h-full" aria-label="控制与设备">
      <div id="sec-live" class="order-1 md:order-none scroll-mt-4">
        <PendingResult class="mb-3" :messages="unknowns.system" :manual="false" :can-refresh="true" :reloading="reloading" :refresh-blocked="writing" @refresh="ui.reload()" />
        <!-- 路由切换与独立翻译开关 -->
        <section class="card p-5 md:p-3" aria-label="路由切换">
          <div class="flex items-center justify-between gap-2 mb-3 md:mb-2 min-w-0">
            <h2 class="text-base font-extrabold tracking-wider text-ink uppercase section-title shrink-0">路由</h2>
            <span v-if="modeActual.visible" class="text-micro font-mono truncate text-ink-3">{{ modeActual.text }}</span>
          </div>
          <AlertBanner :message="errors.route" dismissible class="mb-3 md:mb-2.5" @dismiss="ui.dismissError('route')" />
          <AlertBanner :message="errors.translate" dismissible class="mb-3 md:mb-2.5" @dismiss="ui.dismissError('translate')" />
          <AlertBanner v-if="ready && status?.output_mode?.last_error" :message="status.output_mode.last_error" tone="warn" class="mb-3 md:mb-2.5" />
          <div id="system-route" class="mode-segmented" role="radiogroup" aria-label="路由模式">
            <button
              v-for="opt in MODE_OPTIONS"
              :key="opt.value"
              type="button"
              role="radio"
              :data-mode="opt.value"
              :aria-checked="modeValue === opt.value"
              :class="['mode-segmented-btn', { 'is-active': modeValue === opt.value }]"
              :disabled="routeDisabled"
              @click="chooseMode(opt.value)"
            >
              {{ opt.label }}
            </button>
          </div>
          <button
            type="button"
            class="translate-toggle mt-3 md:mt-2.5"
            :class="{ 'is-active': translateEnabled }"
            :aria-pressed="translateEnabled"
            :disabled="busy.translate || !!unknowns.speech.length || !ready || !status?.bridge"
            @click="ui.perform('translate', () => client.translate(!translateEnabled), { context: '切换翻译' })"
          >
            <span class="translate-toggle-dot" aria-hidden="true"></span>
            <span>翻译</span>
            <span class="translate-toggle-state">{{ ready && status?.bridge ? (translateEnabled ? '已开启' : '已关闭') : '未知' }}</span>
          </button>
        </section>
        <PendingResult class="mt-3" :messages="unknowns.speech" :manual="false" :can-refresh="true" :reloading="reloading" :refresh-blocked="writing" @refresh="ui.reload()" />
        <Transition name="card-reveal">
          <div v-if="broadcastVisible" class="card-reveal-wrap">
            <div class="card-reveal-inner pt-5">
              <BroadcastPanel
                :status="ready ? status : null"
                :ready="ready"
                :busy="busy.speech || !!unknowns.speech.length"
                :error="errors.speech"
                @clear="ui.perform('speech', client.speechClear, { message: '已清空播报队列', context: '清除播报队列' })"
                @dismiss-error="ui.dismissError('speech')"
              />
            </div>
          </div>
        </Transition>
      </div>

      <!-- 变声参数：default 预设与手动参数 -->
      <section class="card p-5 md:p-3 order-3 md:order-none" aria-label="变声参数">
        <ParamsPanel embedded :params="ready ? status?.rvc_params ?? null : null" :model-id="ready ? status?.rvc?.model_id ?? null : null" :ready="ready" :blocked="!!unknowns.params.length || modelImportActive || calibrationBusy || fileConversionActive" :error="errors.params"
          :manual="status?.rvc_manual_params ?? false" :manual-pending="manualPending" :sculptor="status?.rvc?.capabilities?.includes('sculptor') ?? false"
          :preset-dirty="presetDirty" :preset-busy="busy.model || busy.system || busy.params || !!unknowns.system.length"
          :calibration-phase="calibrationPhase" :calibration-countdown="calibrationCountdown" :calibration-result="calibrationResult"
          @toggle-manual="ui.setManualParams"
          @set="ui.setParam"
          @calibrate="ui.calibrate"
          @apply-calibration="ui.applyCalibration"
          @dismiss-calibration="ui.dismissCalibration"
          @save="ui.perform('model', client.savePreset, { message: '已保存为默认参数', context: '保存预设' })"
          @restore="ui.perform('model', client.usePreset, { message: '已恢复默认参数', context: '恢复预设' })"
          @dismiss-error="ui.dismissError('params')">
          <template #alerts>
            <AlertBanner :message="errors.preset" dismissible class="mb-2.5" @dismiss="ui.dismissError('preset')" />
            <PendingResult class="mb-2.5" :messages="unknowns.params" :manual="false" :can-refresh="true" :reloading="reloading" :refresh-blocked="writing" @refresh="ui.reload()" />
          </template>
        </ParamsPanel>
      </section>

      <div class="order-4 md:order-none space-y-3">
        <PendingResult :messages="unknowns.devices" :manual="false" :can-refresh="true" :reloading="reloading" :refresh-blocked="writing" @refresh="ui.reload()" />
        <DevicesPanel :devices="devices" :status="ready ? status : null" :baselines="baselines" :ready="ready && devicesFresh" :busy="busy.devices || !!unknowns.devices.length || modelImportActive"
          :error="devicesError"
          :muted="muted" :mute-blocked="busy.mute || !!unknowns.system.length || modelImportActive"
          @use="ui.useDevice"
          @set="(key, value) => ui.setConfig(key, value, 'devices')"
          @mixer="ui.setMicMixer"
          @mute="value => ui.perform('mute', () => client.mute(value), { context: value ? '静音' : '取消静音' })"
          @dismiss-error="dismissErrorGroup('devices')" />
      </div>

      <SystemPanel id="sec-system" class="order-6 md:order-none scroll-mt-4" :status="status" :connected="ready" :busy="busy.system" :write-blocked="!!unknowns.system.length || modelImportActive || fileConversionActive" :error="errors.system"
        @restart="ui.restart" @dismiss-error="ui.dismissError('system')" />
    </aside>
  </main>

  <ToastStack :items="toasts" :below-header="!scrolledPastHeader" @dismiss="dismissToast" @action="onToastAction" @pause="onToastPause" @resume="onToastResume" />
  <MobileNav v-if="view === 'console'" :active="activeSection" :alerts="sectionAlerts" :has-subtitles="records.length > 0 && subtitleState === 'online'" @select="jumpSection" />
  </div>
</template>
