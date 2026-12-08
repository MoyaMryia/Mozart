import { computed, onMounted, onUnmounted, ref, watch, type Ref } from 'vue';
import { ApiError, client, deviceNow, downloadResult, type ModelImportSubmitPayload, type ModelMetaPatch } from './api';
import {
  isFileJobActive,
  isFileJobUnfinished,
  isModelImportStateActive,
  isStatusFileConversionActive,
  statusSchema,
  subtitleSchema,
  type ConnectionState,
  type DeviceEntry,
  type DeviceKind,
  type FileJob,
  type Health,
  type ModelEntry,
  type ModelImportState,
  type RvcCalibrateData,
  type Service,
  type Status,
} from './contracts';
import { formatApiError, serviceLabel } from './messages';
import { modelDisplayName } from './models';
import { clamp, formatCalibrateError } from './rvcParams';
import { SubtitleStore, subscribeStream } from './streams';
import type { SubtitleRecord } from './contracts';

const REFRESH_MS = 3000;
const POST_IMPORT_MODEL_RETRY_DELAYS_MS = [1000, 2000, 4000] as const;
export const NOTICE_MS = 3500;
export const CALIBRATE_COUNTDOWN_S = 5;
export type CalibrationPhase = 'idle' | 'capturing' | 'analyzing' | 'preview' | 'applying';
/** 打开页面前这段时间内收到的字幕仍算当前内容，保留正在说的那句。 */
const LIVE_CONTEXT_S = 10;
/** 修订在句子说出后不久到达（桥的复核期限为 30 s）；更早的句子不会再有修订，不必记住。 */
const REVISION_WINDOW_S = 60;
export type ActionArea = 'system' | 'files' | 'devices' | 'params' | 'speech' | 'modelOps' | 'modelImport';
/** 写锁的粒度：同一控件的写入串行，其余控件照常可用；区域之间的冲突由 daemon 仲裁。 */
export type Lock = ActionArea | 'mute' | 'route' | 'translate' | 'model' | 'lifecycle' | 'modelMeta' | 'modelManage';
/** 每个写锁归属的结果区域：未知结果按区域锁定。 */
const AREA_OF_LOCK: Record<Lock, ActionArea> = {
  system: 'system', files: 'files', devices: 'devices', params: 'params', speech: 'speech',
  mute: 'system', route: 'system', translate: 'speech', model: 'system', lifecycle: 'system',
  modelOps: 'modelOps', modelMeta: 'modelOps', modelManage: 'modelOps', modelImport: 'modelImport',
};
export type ErrorKey = Lock | 'connection' | 'status' | 'models' | 'preset' | 'deviceList' | 'fileList' | 'captureBaseline' | 'playbackBaseline' | 'theme';
/** 状态与健康之外，按需重读的数据。 */
type Resource = 'files' | 'models' | 'preset' | 'devices' | 'baselines';
/**
 * poll：定时补查，状态过期或待确认时经 HTTP 补读。
 * write：写入后确认结果；总是经 HTTP 重读状态并保留当前显示，同一控件的重复提交由写锁拦住。
 * full：手动刷新或恢复；经 HTTP 重读状态并按指定范围刷新资源。
 */
type Mode = 'poll' | 'write' | 'full';
interface Scope { mode: Mode; resources: readonly Resource[] }
const FULL_RESOURCES: readonly Resource[] = ['files', 'models', 'preset', 'devices', 'baselines'];
const FULL: Scope = { mode: 'full', resources: FULL_RESOURCES };
const ACTION_AREAS: readonly ActionArea[] = ['system', 'files', 'devices', 'params', 'speech', 'modelOps', 'modelImport'];
/** 写入后除状态外还要重读的资源：仅重拉受该写操作直接影响的资源，不并发重拉设备与模型列表。 */
const REREAD: Partial<Record<Lock, readonly Resource[]>> = {
  model: ['preset'],
  params: ['preset'],
  modelMeta: ['models'],
  modelManage: ['models'],
};

// 就地更新：只写入变化的字段，依赖未变字段的组件不重渲染。
function patch(target: Record<string, unknown>, next: Record<string, unknown>) {
  const isRecord = (value: unknown): value is Record<string, unknown> => typeof value === 'object' && value !== null && !Array.isArray(value);
  for (const key of Object.keys(next)) {
    const value = next[key]; const current = target[key];
    if (isRecord(current) && isRecord(value)) patch(current, value);
    else if (!(Array.isArray(current) && Array.isArray(value) && current.length === value.length && value.every((item, index) => item === current[index]))) target[key] = value;
  }
  for (const key of Object.keys(target)) if (!(key in next)) delete target[key];
}
function update<T extends object>(slot: Ref<T | null>, value: T) {
  if (slot.value) patch(slot.value as unknown as Record<string, unknown>, value as unknown as Record<string, unknown>);
  else slot.value = value;
}

export function useConsole() {
  const status = ref<Status | null>(null);
  const health = ref<Health | null>(null);
  const adapterOnline = ref(false);
  const statusFresh = ref(false);
  const statusReadFresh = ref(false);
  const jobs = ref<FileJob[]>([]);
  const paused = ref(false);
  const models = ref<ModelEntry[]>([]);
  const preset = ref<Awaited<ReturnType<typeof client.preset>> | null>(null);
  const devices = ref<DeviceEntry[]>([]);
  // 新打开的页面只显示打开之后收到的字幕，存档回放只推进游标；页面重建时恢复已保存的字幕与游标。
  const subtitles = new SubtitleStore();
  const restored = subtitles.restore();
  const fresh = restored === null;
  // 打开时刻的设备时钟（秒）：undefined 表示尚未探测，null 表示设备未提供。
  let openedAt: number | null | undefined;
  const replayQueue: Array<[SubtitleRecord, string | undefined]> = [];
  // 每次修订都会重写接收时间，被过滤的句子要按编号记住，它的后续修订同样不显示。
  const archivedIds = new Set<string>();
  const records = ref<SubtitleRecord[]>(restored ?? []);
  interface UnknownEntry { message: string; manualConfirm: boolean }
  const unknownEntries = ref<Record<ActionArea, UnknownEntry[]>>({
    system: [], files: [], devices: [], params: [], speech: [], modelOps: [], modelImport: [],
  });
  const unknowns = computed<Record<ActionArea, string[]>>(() => ({
    system: unknownEntries.value.system.map(item => item.message),
    files: unknownEntries.value.files.map(item => item.message),
    devices: unknownEntries.value.devices.map(item => item.message),
    params: unknownEntries.value.params.map(item => item.message),
    speech: unknownEntries.value.speech.map(item => item.message),
    modelOps: unknownEntries.value.modelOps.map(item => item.message),
    modelImport: unknownEntries.value.modelImport.map(item => item.message),
  }));
  const busy = ref<Record<Lock, boolean>>({
    system: false, files: false, devices: false, params: false, speech: false,
    mute: false, route: false, translate: false, model: false, lifecycle: false,
    modelOps: false, modelMeta: false, modelImport: false, modelManage: false,
  });
  const writing = computed(() => Object.values(busy.value).some(Boolean));
  const reloading = ref(false);
  const notice = ref('');
  const noticeId = ref(0);
  const lifecycleAction = ref<'up' | 'down' | null>(null);
  const restartingService = ref<Service | null>(null);
  const switchingModelName = ref<string | null>(null);
  const errors = ref<Record<ErrorKey, string>>({
    system: '', lifecycle: '', route: '', mute: '', model: '', files: '', devices: '', params: '', speech: '', translate: '',
    modelOps: '', modelMeta: '', modelImport: '', modelManage: '',
    connection: '', status: '', models: '', preset: '', deviceList: '', fileList: '', captureBaseline: '', playbackBaseline: '', theme: '',
  });
  const subtitleState = ref<ConnectionState>('connecting');
  const statusStreamState = ref<ConnectionState>('connecting');
  const subtitleError = ref('');
  const subtitleStorageError = ref('');
  const subtitleStreamDegraded = ref('');
  const statusStreamError = ref('');
  const statusStreamDegraded = ref('');
  const filesFresh = ref(false);
  const devicesFresh = ref(false);
  const modelsFresh = ref(false);
  const presetFresh = ref(false);
  const uploadGeneration = ref(0);
  const baselines = ref<Partial<Record<DeviceKind, string>>>({});
  const ready = computed(() => adapterOnline.value && statusFresh.value);
  const downloadSupported = computed(() => status.value?.api_capabilities.includes('file_fetch_safe_errors_v1') ?? false);
  const modelImport = computed(() => status.value?.model_import ?? null);
  const modelImportActive = computed(() => isModelImportStateActive(modelImport.value?.state));
  const fileConversionActive = computed(() =>
    ready.value && (isStatusFileConversionActive(status.value) || jobs.value.some(isFileJobActive)),
  );
  const busyFileModelIds = computed(() =>
    [...new Set(jobs.value.filter(isFileJobUnfinished).map(job => job.model_id))],
  );
  let disposed = false;
  // 状态数据版本号（SSE 与 HTTP 共享，防旧快照或迟到错误倒灌）与 HTTP 主动读取版本号（不随 SSE 推进）解耦。
  let statusDataRevision = 0;
  let statusReadRevision = 0;
  let invalidated = 0;
  let wasOffline = false;
  let statusWasDown = false;
  let filesRevision = 0;
  let modelsRevision = 0;
  let baselineRevision = 0;
  let initializedImportState = false;
  let lastImportState: ModelImportState | null = null;
  let initializedFileActive = false;
  let lastFileActive = false;
  let handledTerminalJobId: string | null = null;
  const importCompletedRevision = ref(0);
  let postImportRetryTimer: ReturnType<typeof setTimeout> | undefined;
  let postImportRetryToken = 0;
  const baselineFresh = ref({ capture: false, playback: false });
  const requiredBaselines = ref<DeviceKind[]>([]);
  const calibrationPhase = ref<CalibrationPhase>('idle');
  const calibrationCountdown = ref(CALIBRATE_COUNTDOWN_S);
  const calibrationResult = ref<RvcCalibrateData | null>(null);
  const calibratedModelId = ref<string | null>(null);
  const calibrationBusy = computed(() =>
    calibrationPhase.value === 'capturing'
    || calibrationPhase.value === 'analyzing'
    || calibrationPhase.value === 'applying',
  );
  let calibrateTimer: ReturnType<typeof setInterval> | undefined;
  let lastStatusAt = 0;
  let inFlight: Promise<void> | undefined;
  let timer: ReturnType<typeof setTimeout> | undefined;
  let noticeTimer: ReturnType<typeof setTimeout> | undefined;
  let noticeRemainingMs = 0;
  let noticeStartedAt = 0;
  let noticePaused = false;
  let stopStatus: (() => void) | undefined;
  let stopSubtitles: (() => void) | undefined;
  const reads = new AbortController();

  function stopCalibrateTimer() {
    if (calibrateTimer !== undefined) {
      clearInterval(calibrateTimer);
      calibrateTimer = undefined;
    }
  }
  function scheduleNoticeDismiss(delayMs: number) {
    clearTimeout(noticeTimer);
    noticeTimer = undefined;
    noticeRemainingMs = delayMs;
    noticeStartedAt = Date.now();
    noticeTimer = setTimeout(() => {
      notice.value = '';
      noticeTimer = undefined;
      noticeRemainingMs = 0;
      noticePaused = false;
    }, delayMs);
  }
  function setNotice(message: string) {
    clearTimeout(noticeTimer);
    noticeTimer = undefined;
    noticePaused = false;
    noticeRemainingMs = 0;
    notice.value = message;
    if (message && !disposed) {
      noticeId.value += 1;
      scheduleNoticeDismiss(NOTICE_MS);
    }
  }
  function pauseNotice() {
    if (!notice.value || noticePaused || noticeTimer === undefined) return;
    clearTimeout(noticeTimer);
    noticeTimer = undefined;
    const elapsed = Date.now() - noticeStartedAt;
    noticeRemainingMs = Math.max(0, noticeRemainingMs - elapsed);
    noticePaused = true;
  }
  function resumeNotice() {
    if (disposed || !notice.value || !noticePaused) return;
    noticePaused = false;
    scheduleNoticeDismiss(noticeRemainingMs > 0 ? noticeRemainingMs : 400);
  }
  function setError(key: ErrorKey, message: string) {
    errors.value[key] = message;
  }
  function dismissNotice() { setNotice(''); }
  function dismissError(key: ErrorKey) { setError(key, ''); }

  async function refreshFiles() {
    const revision = ++filesRevision;
    try {
      const value = await client.files(reads.signal);
      if (disposed || revision !== filesRevision) return;
      // 队列内容未变时保留原数组，文件面板不因轮询重渲染。
      if (JSON.stringify(jobs.value) !== JSON.stringify(value.jobs)) jobs.value = value.jobs;
      paused.value = value.paused;
      filesFresh.value = true;
      errors.value.fileList = '';
    } catch (error) {
      if (!(error instanceof ApiError)) throw error;
      if (!disposed && revision === filesRevision) {
        errors.value.fileList = describe(error);
        filesFresh.value = false;
      }
    }
  }

  async function refreshModels() {
    const revision = ++modelsRevision;
    try {
      const value = await client.models(reads.signal);
      if (disposed || revision !== modelsRevision) return;
      models.value = value.models;
      modelsFresh.value = true;
      errors.value.models = '';
    } catch (error) {
      if (!(error instanceof ApiError)) throw error;
      if (!disposed && revision === modelsRevision) {
        errors.value.models = describe(error);
        modelsFresh.value = false;
      }
    }
  }

  function clearPostImportModelRetry() {
    postImportRetryToken += 1;
    clearTimeout(postImportRetryTimer);
    postImportRetryTimer = undefined;
  }

  async function refreshModelsAfterImport(expectedModelIds: readonly string[]) {
    clearPostImportModelRetry();
    const token = postImportRetryToken;
    const isSatisfied = () =>
      modelsFresh.value
      && expectedModelIds.every(id => models.value.some(item => item.id === id && item.exists));
    await refreshModels();
    if (disposed || token !== postImportRetryToken || isSatisfied()) return;
    for (const delayMs of POST_IMPORT_MODEL_RETRY_DELAYS_MS) {
      await new Promise<void>(resolve => {
        postImportRetryTimer = setTimeout(() => {
          postImportRetryTimer = undefined;
          resolve();
        }, delayMs);
      });
      if (disposed || token !== postImportRetryToken) return;
      await refreshModels();
      if (disposed || token !== postImportRetryToken || isSatisfied()) return;
    }
  }

  const acceptStatus = (value: Status) => {
    const prevImportState = lastImportState;
    const nextImport = value.model_import ?? null;
    const nextImportState = nextImport?.state ?? null;
    const nextJobId = nextImport?.job_id ?? null;
    const isTerminal = nextImportState === 'completed' || nextImportState === 'failed' || nextImportState === 'cancelled';
    const firstSnapshot = !initializedImportState;
    initializedImportState = true;
    lastImportState = nextImportState;
    const prevFileActive = lastFileActive;
    const nextFileActive = isStatusFileConversionActive(value);
    const firstFileSnapshot = !initializedFileActive;
    initializedFileActive = true;
    lastFileActive = nextFileActive;
    if (firstSnapshot && isTerminal && nextJobId) {
      handledTerminalJobId = nextJobId;
    }
    update(status, value);
    statusFresh.value = true;
    adapterOnline.value = true;
    errors.value.status = '';
    statusDataRevision++;
    lastStatusAt = Date.now();
    if (!firstFileSnapshot && prevFileActive && !nextFileActive) {
      void refreshFiles();
    }
    const transitionedFromActive = prevImportState === 'running' || prevImportState === 'cancelling';
    const unseenTerminalJob = !firstSnapshot && isTerminal && nextJobId !== null && nextJobId !== handledTerminalJobId;
    if (isTerminal && (unseenTerminalJob || (transitionedFromActive && nextJobId === null))) {
      if (nextJobId) handledTerminalJobId = nextJobId;
      if (nextImportState === 'completed') {
        importCompletedRevision.value += 1;
        const expectedIds = [
          nextImport?.model_id,
          ...(nextImport?.batch_results ?? []).filter(item => item.state === 'completed').map(item => item.model_id),
        ].filter((id): id is string => Boolean(id));
        void refreshModelsAfterImport([...new Set(expectedIds)]);
        const label = nextImport?.display_name?.trim() || nextImport?.model_id || '新角色';
        setNotice(`「${label}」导入完成`);
      } else {
        void refreshModels();
      }
    }
  };
  const describe = (error: ApiError, sanitize = false) =>
    formatApiError(error, { sanitizeImport: sanitize });

  async function read<T>(load: () => Promise<T>, accept: (value: T) => void, area: keyof typeof errors.value) {
    try {
      const value = await load();
      if (disposed) return;
      accept(value);
      errors.value[area] = '';
    } catch (error) {
      if (!(error instanceof ApiError)) throw error;
      if (!disposed) errors.value[area] = describe(error);
    }
  }

  function invalidateStatus() {
    statusDataRevision++;
    statusReadRevision++;
    invalidated++;
    statusFresh.value = false;
    statusReadFresh.value = false;
  }

  function isAreaBusy(area: ActionArea) {
    return (Object.keys(AREA_OF_LOCK) as Lock[]).some(lock => AREA_OF_LOCK[lock] === area && busy.value[lock]);
  }

  function canConfirm(area: ActionArea) {
    if (isAreaBusy(area)) return false;
    if (area === 'files') return filesFresh.value && ready.value;
    if (area === 'modelImport') return statusReadFresh.value && ready.value;
    if (area === 'modelOps') return statusReadFresh.value && ready.value && (modelsFresh.value || modelImportActive.value);
    return statusReadFresh.value && ready.value && (area !== 'devices' || requiredBaselines.value.every(key => baselineFresh.value[key]));
  }

  function settleIdempotentUnknowns() {
    for (const area of ACTION_AREAS) {
      const entries = unknownEntries.value[area];
      if (!entries.some(item => !item.manualConfirm)) continue;
      if (!canConfirm(area)) continue;
      unknownEntries.value[area] = entries.filter(item => item.manualConfirm);
      if (area === 'devices' && unknownEntries.value.devices.length === 0) {
        requiredBaselines.value = [];
      }
    }
  }

  // 适配器不可达时整体离线，本轮不再读取其他数据。
  async function readHealth() {
    try {
      const value = await client.health(reads.signal);
      if (disposed) return false;
      update(health, value);
      adapterOnline.value = true;
      errors.value.connection = '';
      if (fresh && openedAt === undefined) {
        openedAt = deviceNow();
        let lastCursor: string | undefined;
        let flushed = false;
        for (const [record, cursor] of replayQueue.splice(0)) {
          flushed = true;
          if (cursor) lastCursor = cursor;
          ingestSubtitle(record);
        }
        if (flushed) persistSubtitles(lastCursor);
      }
      return true;
    } catch (error) {
      if (!(error instanceof ApiError)) throw error;
      if (disposed) return false;
      wasOffline = true;
      adapterOnline.value = false;
      statusFresh.value = false;
      statusReadFresh.value = false;
      filesFresh.value = false;
      devicesFresh.value = false;
      modelsFresh.value = false;
      presetFresh.value = false;
      baselineFresh.value = { capture: false, playback: false };
      health.value = null;
      errors.value.connection = describe(error);
      return false;
    }
  }

  function refresh(scope: Scope): Promise<void> {
    if (inFlight) return inFlight;
    inFlight = (async () => {
      const recoveredFromOffline = wasOffline;
      if (!await readHealth()) return;
      const { mode } = scope;
      const resourceSet = new Set<Resource>(scope.resources);
      if (recoveredFromOffline) {
        wasOffline = false;
        for (const item of FULL_RESOURCES) resourceSet.add(item);
      }
      const stale = statusStreamState.value !== 'online'
        || !statusFresh.value
        || !statusReadFresh.value
        || Date.now() - lastStatusAt >= REFRESH_MS;
      if (mode !== 'poll' || stale) {
        // 其他区域的写入结果未知会作废在途读取；写入后的确认读取重新发起，不静默丢弃。
        for (let attempt = 0; ; attempt++) {
          const readRevision = ++statusReadRevision;
          const dataRevision = statusDataRevision;
          const epoch = invalidated;
          try {
            const value = await client.status(reads.signal);
            if (disposed) return;
            // 到上限仍被打断时明确报错，不把未确认的状态当作已确认。
            if (mode === 'write' && epoch !== invalidated) {
              if (attempt < 4) continue;
              if (!disposed) errors.value.status = '写入后的状态确认连续被打断，请刷新状态。';
              break;
            }
            if (readRevision === statusReadRevision && epoch === invalidated) {
              if (dataRevision === statusDataRevision || !statusFresh.value) {
                acceptStatus(value);
              }
              statusReadFresh.value = true;
              if (statusWasDown) {
                statusWasDown = false;
                for (const item of FULL_RESOURCES) resourceSet.add(item);
              }
            }
          } catch (error) {
            if (!(error instanceof ApiError)) throw error;
            if (!disposed && dataRevision === statusDataRevision) {
              errors.value.status = describe(error);
              statusFresh.value = false;
              statusReadFresh.value = false;
              statusWasDown = true;
            }
          }
          break;
        }
      }
      const resources = [...resourceSet];
      if (resources.includes('files')) {
        await refreshFiles();
      }
      if (resources.some(item => item !== 'files')) {
        const revision = baselineRevision;
        const readBaseline = async (key: DeviceKind) => {
          const area = key === 'capture' ? 'captureBaseline' : 'playbackBaseline';
          try {
            const value = await client.deviceConfig(`pre.${key}_device`);
            if (!disposed && revision === baselineRevision) {
              baselines.value[key] = value.value;
              baselineFresh.value[key] = true;
              errors.value[area] = '';
            }
          } catch (error) {
            if (!(error instanceof ApiError)) throw error;
            if (!disposed && revision === baselineRevision) {
              baselineFresh.value[key] = false;
              errors.value[area] = describe(error);
            }
          }
        };
        await Promise.all([
          resources.includes('models') ? refreshModels() : undefined,
          resources.includes('preset') ? read(() => client.preset(reads.signal), value => { preset.value = value; }, 'preset') : undefined,
          resources.includes('devices') ? read(() => client.devices(reads.signal), value => { devices.value = value.devices; }, 'deviceList') : undefined,
          resources.includes('baselines') ? readBaseline('capture') : undefined,
          resources.includes('baselines') ? readBaseline('playback') : undefined,
        ]);
        if (resources.includes('preset')) presetFresh.value = !errors.value.preset;
        if (resources.includes('devices')) devicesFresh.value = !errors.value.deviceList;
      }
      if (!disposed) settleIdempotentUnknowns();
    })().finally(() => { inFlight = undefined; });
    return inFlight;
  }

  // 写入后的读取必须等在途读取结束，不能复用写入前的快照。
  async function settle(scope: Scope) {
    if (inFlight) await inFlight;
    await refresh(scope);
  }
  let reloadPending = 0;
  async function runReload(scope: Scope) {
    reloadPending++;
    reloading.value = true;
    try { await settle(scope); }
    finally {
      reloadPending--;
      reloading.value = reloadPending > 0;
    }
  }
  const reload = () => runReload(FULL);
  const reloadFiles = () => runReload({ mode: 'full', resources: ['files'] });

  async function perform(
    lock: Lock,
    operation: () => Promise<unknown>,
    options: {
      message?: string;
      context?: string;
      baseline?: DeviceKind | 'none';
      resources?: readonly Resource[];
      allowWhenUnknown?: boolean;
      manualConfirm?: boolean;
      onStart?: () => void;
      onFinish?: () => void;
    } = {},
  ) {
    const area = AREA_OF_LOCK[lock];
    const { message = '', context = '本次操作', allowWhenUnknown = false, manualConfirm = false, onStart, onFinish } = options;
    if (busy.value[lock] || (!allowWhenUnknown && unknownEntries.value[area].length)) return false;
    busy.value[lock] = true;
    onStart?.();
    setNotice('');
    setError(lock, '');
    try {
      await operation();
      if (disposed) return false;
      if (message) setNotice(message);
      const resources = new Set<Resource>(area === 'files' ? ['files'] : []);
      for (const item of REREAD[lock] ?? []) resources.add(item);
      for (const item of options.resources ?? []) resources.add(item);
      await settle({ mode: 'write', resources: [...resources] });
      return true;
    } catch (error) {
      if (!(error instanceof ApiError)) throw error;
      if (!disposed) {
        const sanitize = lock === 'modelImport' || lock === 'modelManage';
        if (error.resultUnknown) {
          unknownEntries.value[area].push({
            message: `${context}：${describe(error, sanitize)}`,
            manualConfirm,
          });
          if (area === 'files') { filesRevision++; filesFresh.value = false; }
          else {
            invalidateStatus();
            if (area === 'modelOps') {
              modelsRevision++;
              modelsFresh.value = false;
            }
            if (area === 'devices' && options.baseline !== 'none') {
              baselineRevision++;
              baselineFresh.value = { capture: false, playback: false };
              const needed: DeviceKind[] = options.baseline ? [options.baseline] : ['capture', 'playback'];
              requiredBaselines.value = [...new Set([...requiredBaselines.value, ...needed])];
            }
          }
        } else setError(lock, describe(error, sanitize));
      }
      return false;
    } finally {
      busy.value[lock] = false;
      onFinish?.();
    }
  }

  function modelNameFor(id: string): string {
    const matched = models.value.find(item => item.id === id);
    return matched ? modelDisplayName(matched) : id;
  }

  function deviceNameFor(kind: DeviceKind, id: string): string {
    return devices.value.find(item => item.kind === kind && item.id === id)?.label ?? id;
  }

  const systemUp = () => perform('lifecycle', client.up, {
    resources: FULL_RESOURCES,
    context: '启动系统',
    onStart: () => { lifecycleAction.value = 'up'; },
    onFinish: () => { lifecycleAction.value = null; },
  });
  const systemDown = () => perform('lifecycle', client.down, {
    context: '停止系统',
    onStart: () => { lifecycleAction.value = 'down'; },
    onFinish: () => { lifecycleAction.value = null; },
  });
  const useModel = (id: string) => {
    const label = modelNameFor(id);
    return perform('model', () => client.useModel(id), {
      message: `已切换至「${label}」`,
      resources: ['models'],
      context: '切换角色',
      onStart: () => { switchingModelName.value = label; },
      onFinish: () => { switchingModelName.value = null; },
    });
  };
  // 重启推理进程会改变模型列表里的已加载标记并恢复默认预设。
  const restart = (service: Service) => perform('system', () => client.restart(service), {
    resources: service === 'rvc' ? ['models', 'preset'] : undefined,
    context: `重启${serviceLabel(service)}`,
    onStart: () => { restartingService.value = service; },
    onFinish: () => { restartingService.value = null; },
  });

  const saveModelMeta = (id: string, patch: ModelMetaPatch) =>
    perform('modelMeta', () => client.setModelMeta(id, patch), {
      message: '角色资料已保存',
      context: `保存角色 ${id} 资料`,
    });

  const uploadModelAvatar = (id: string, file: File) =>
    perform('modelMeta', () => client.uploadModelAvatar(id, file), {
      message: '角色头像已更新',
      context: `上传角色 ${id} 头像`,
    });

  const clearModelAvatar = (id: string) =>
    perform('modelMeta', () => client.clearModelAvatar(id), {
      message: '角色头像已清除',
      context: `清除角色 ${id} 头像`,
    });

  const submitModelImport = (payload: ModelImportSubmitPayload) =>
    perform('modelImport', async () => {
      const result = await client.submitModelImport(payload);
      const label = payload.display_name?.trim() || result.model_id;
      setNotice(`已开始导入「${label}」，完成后自动恢复服务`);
    }, {
      message: '',
      context: `导入模型 ${payload.display_name || payload.file.name}`,
      manualConfirm: true,
    });

  const cancelModelImport = (jobId?: string) =>
    perform('modelImport', () => client.cancelModelImport(jobId), {
      message: '已取消导入，正在恢复服务',
      context: '取消模型导入',
      // 提交结果未知但状态已确认任务在跑时，允许按明确 job_id 触发取消止损。
      allowWhenUnknown: Boolean(jobId && modelImport.value?.state === 'running'),
    });

  const removeModel = (id: string) => {
    const label = modelNameFor(id);
    return perform('modelManage', async () => {
      const result = await client.removeModel(id);
      setNotice(result.deleted_files ? `已删除角色「${label}」` : `已从列表移除「${label}」（保留外部文件）`);
    }, {
      message: '',
      context: `删除角色 ${label}`,
    });
  };

  const reloadModels = () =>
    perform('modelManage', async () => {
      const result = await client.reloadModels();
      setNotice(`已刷新角色列表（共 ${result.count} 个）`);
    }, {
      message: '',
      context: '刷新角色列表',
    });

  async function setConfig(key: string, value: string, area: 'devices' | 'params') {
    const baseline = key === 'pre.capture_device' ? 'capture' : key === 'pre.playback_device' ? 'playback' : undefined;
    await perform(area, async () => {
      const effect = await client.setConfig(key, value);
      if (baseline) baselines.value[baseline] = value;
      if (effect.restart_required && effect.affected.length) {
        for (const service of effect.affected) await client.restart(service as Service);
        setNotice(`已设为默认设备，并重启${effect.affected.map(serviceLabel).join('、')}`);
      } else if (baseline) {
        setNotice(`已设为默认${baseline === 'capture' ? '输入' : '输出'}设备`);
      }
    }, { message: '', baseline: baseline ?? 'none', resources: baseline ? ['baselines'] : undefined });
  }

  async function useDevice(kind: DeviceKind, device: string) {
    const label = kind === 'capture' ? '输入' : '输出';
    await perform('devices', async () => {
      const result = await client.useDevice(kind, device);
      setNotice(`已切换${label}设备：${deviceNameFor(kind, result.device)}`);
    }, { message: '', context: `切换${label}设备`, baseline: 'none' });
  }

  async function setMicMixer(payload: { volume_percent?: number; agc_enabled?: boolean }) {
    await perform('devices', () => client.setMicMixer(payload), {
      message: '',
      context: '调节麦克风混音器',
      baseline: 'none',
    });
  }

  // 连续调节参数时按顺序写入，同一参数只写最新值；前一次还在途时排队，不丢弃。
  const pendingParams = new Map<string, string>();
  const manualPending = ref<boolean | null>(null);
  let paramWrites = Promise.resolve();
  watch(() => status.value?.rvc?.model_id ?? null, (nextModelId) => {
    if (calibrationPhase.value === 'preview' && (!nextModelId || nextModelId !== calibratedModelId.value)) {
      calibrationResult.value = null;
      calibratedModelId.value = null;
      calibrationPhase.value = 'idle';
    }
  });
  function setParam(key: string, value: string) {
    if (calibrationBusy.value || manualPending.value !== null || unknowns.value.params.length) return;
    pendingParams.set(key, value);
    // 上一条写入意外失败不能阻塞后续参数写入。
    paramWrites = paramWrites.catch(() => undefined).then(async () => {
      const latest = pendingParams.get(key);
      if (latest === undefined) return;
      pendingParams.delete(key);
      await setConfig(key, latest, 'params');
    });
  }

  function setManualParams(enabled: boolean) {
    if (calibrationBusy.value || manualPending.value !== null || unknowns.value.params.length) return;
    manualPending.value = enabled;
    if (!enabled) pendingParams.clear();
    // 已经发出的请求先收尾；尚未发送的旋钮请求不应越过关闭操作。
    paramWrites = paramWrites.catch(() => undefined)
      .then(() => setConfig('rvc.manual_params', String(enabled), 'params'))
      .finally(() => { manualPending.value = null; });
    return paramWrites;
  }

  async function calibrate(): Promise<boolean> {
    if (calibrationBusy.value || busy.value.params || manualPending.value !== null || unknowns.value.params.length) return false;
    const startModelId = status.value?.rvc?.model_id ?? null;
    busy.value.params = true;
    calibrationPhase.value = 'capturing';
    calibrationCountdown.value = CALIBRATE_COUNTDOWN_S;
    calibrationResult.value = null;
    calibratedModelId.value = null;
    setNotice('');
    setError('params', '');
    stopCalibrateTimer();
    calibrateTimer = setInterval(() => {
      if (disposed || calibrationPhase.value !== 'capturing') {
        stopCalibrateTimer();
        return;
      }
      if (calibrationCountdown.value > 1) {
        calibrationCountdown.value -= 1;
      } else {
        calibrationCountdown.value = 0;
        calibrationPhase.value = 'analyzing';
        stopCalibrateTimer();
      }
    }, 1000);
    try {
      const data = await client.rvcCalibrate();
      stopCalibrateTimer();
      if (disposed) return false;
      const currentModelId = status.value?.rvc?.model_id ?? null;
      if (!startModelId || currentModelId !== startModelId) {
        calibrationResult.value = null;
        calibratedModelId.value = null;
        calibrationPhase.value = 'idle';
        setError('params', '当前模型已变更，请重新试音校准。');
        await settle({ mode: 'write', resources: ['preset'] });
        return false;
      }
      calibratedModelId.value = startModelId;
      calibrationResult.value = data;
      calibrationPhase.value = 'preview';
      await settle({ mode: 'write', resources: ['preset'] });
      if (disposed) return false;
      const settledModelId = status.value?.rvc?.model_id ?? null;
      if (settledModelId !== startModelId) {
        calibrationResult.value = null;
        calibratedModelId.value = null;
        calibrationPhase.value = 'idle';
        setError('params', '当前模型已变更，请重新试音校准。');
        return false;
      }
      return true;
    } catch (error) {
      stopCalibrateTimer();
      if (!(error instanceof ApiError)) throw error;
      if (!disposed) {
        calibrationPhase.value = 'idle';
        if (error.resultUnknown) {
          unknownEntries.value.params.push({
            message: `一键试音校准：${formatCalibrateError(error.code, error.message, true)}`,
            manualConfirm: false,
          });
          invalidateStatus();
        } else {
          setError('params', formatCalibrateError(error.code, error.message, false));
          await settle({ mode: 'write', resources: [] });
        }
      }
      return false;
    } finally {
      stopCalibrateTimer();
      busy.value.params = false;
      const phase = calibrationPhase.value as CalibrationPhase;
      if (!disposed && (phase === 'capturing' || phase === 'analyzing')) {
        calibrationPhase.value = 'idle';
      }
    }
  }

  function applyCalibration() {
    if (calibrationBusy.value || manualPending.value !== null || unknowns.value.params.length || !calibrationResult.value) {
      return Promise.resolve(false);
    }
    const currentModelId = status.value?.rvc?.model_id ?? null;
    if (!currentModelId || currentModelId !== calibratedModelId.value) {
      calibrationResult.value = null;
      calibratedModelId.value = null;
      calibrationPhase.value = 'idle';
      setError('params', '当前模型已变更，请重新试音校准。');
      return Promise.resolve(false);
    }
    pendingParams.clear();
    calibrationPhase.value = 'applying';
    setNotice('');
    setError('params', '');
    const normalizeZero = (value: number) => (value === 0 ? 0 : value);
    const task = paramWrites.catch(() => undefined).then(async () => {
      const data = calibrationResult.value;
      if (disposed || busy.value.params || unknowns.value.params.length || !data) {
        if (!disposed && calibrationPhase.value === 'applying') {
          calibrationPhase.value = calibrationResult.value ? 'preview' : 'idle';
        }
        return false;
      }
      const latestModelId = status.value?.rvc?.model_id ?? null;
      if (!latestModelId || latestModelId !== calibratedModelId.value) {
        calibrationResult.value = null;
        calibratedModelId.value = null;
        calibrationPhase.value = 'idle';
        setError('params', '当前模型已变更，请重新试音校准。');
        return false;
      }
      setError('params', '');
      busy.value.params = true;
      const steps: ReadonlyArray<readonly [string, string]> = [
        ['rvc.pitch_shift', String(normalizeZero(Math.round(clamp(data.pitch_shift, -12, 12))))],
        ['rvc.index_rate', String(normalizeZero(Number(clamp(data.index_rate, 0, 1).toFixed(2))))],
        ['rvc.protect', String(normalizeZero(Number(clamp(data.protect, 0, 0.5).toFixed(3))))],
        ['rvc.rms_mix_rate', String(normalizeZero(Number(clamp(data.rms_mix_rate, 0, 1).toFixed(2))))],
        ['rvc.manual_params', 'true'],
      ];
      try {
        for (const [key, value] of steps) {
          await client.setConfig(key, value);
          if (disposed) return false;
        }
        setNotice('已应用推荐参数，点击保存按钮可设为默认');
        await settle({ mode: 'write', resources: ['preset'] });
        if (!disposed) {
          calibrationResult.value = null;
          calibratedModelId.value = null;
          calibrationPhase.value = 'idle';
        }
        return true;
      } catch (error) {
        if (!(error instanceof ApiError)) throw error;
        if (!disposed) {
          if (error.resultUnknown) {
            unknownEntries.value.params.push({
              message: `应用推荐参数：${describe(error)}`,
              manualConfirm: false,
            });
            invalidateStatus();
            calibrationPhase.value = 'preview';
          } else {
            setError('params', describe(error));
            calibrationPhase.value = 'preview';
            await settle({ mode: 'write', resources: ['preset'] });
          }
        }
        return false;
      } finally {
        busy.value.params = false;
        if (!disposed && calibrationPhase.value === 'applying') {
          calibrationPhase.value = calibrationResult.value ? 'preview' : 'idle';
        }
      }
    });
    paramWrites = task.then(() => undefined);
    return task;
  }

  function dismissCalibration() {
    if (calibrationBusy.value) return;
    calibrationResult.value = null;
    calibratedModelId.value = null;
    calibrationPhase.value = 'idle';
  }

  async function submit(file: File, modelId?: string) {
    const accepted = await perform('files', async () => {
      await client.submit(file, modelId);
      setNotice(`已加入转换队列：${file.name}`);
    }, { message: '', context: `提交 ${file.name}`, manualConfirm: true });
    if (accepted) uploadGeneration.value++;
  }

  async function download(jobId: string) {
    if (busy.value.files) return;
    try {
      const { blob, name } = await downloadResult(jobId);
      const url = URL.createObjectURL(blob);
      const anchor = document.createElement('a');
      anchor.href = url; anchor.download = name; anchor.click();
      setTimeout(() => URL.revokeObjectURL(url), 0);
    } catch (error) {
      if (!(error instanceof ApiError)) throw error;
      setError('files', describe(error));
    }
  }

  // 游标与读模型作为同一快照保存；存储被浏览器拒绝时提示，刷新后退回只显示新字幕。
  function persistSubtitles(cursor?: string) {
    // 推送每收到一条记录都会清空推送错误，存储提示单独保存。
    subtitleStorageError.value = subtitles.save(cursor, records.value) ? '' : '浏览器拒绝保存字幕进度；刷新后只显示新字幕。';
  }
  function ingestSubtitle(value: SubtitleRecord) {
    if (fresh && typeof openedAt === 'number') {
      // 存档回放只推进游标，不进入显示。
      const archived = value.received_at < openedAt - LIVE_CONTEXT_S;
      if (archived && openedAt - value.received_at <= REVISION_WINDOW_S) archivedIds.add(value.utterance_id);
      if (archived || archivedIds.has(value.utterance_id)) return;
    }
    records.value = subtitles.accept(value);
  }
  function acceptSubtitle(value: SubtitleRecord, cursor?: string) {
    if (fresh && openedAt === undefined) {
      replayQueue.push([value, cursor]);
      return;
    }
    ingestSubtitle(value);
    persistSubtitles(cursor);
  }

  function pollScope(): Scope {
    const resources: Resource[] = ['files'];
    if (unknownEntries.value.devices.length && requiredBaselines.value.length) resources.push('baselines');
    if (unknownEntries.value.modelOps.length) resources.push('models');
    return { mode: 'poll', resources };
  }
  async function tick() {
    await refresh(pollScope());
    if (!disposed) timer = setTimeout(() => void tick(), REFRESH_MS);
  }
  onMounted(() => {
    void refresh(FULL).then(() => { if (!disposed) timer = setTimeout(() => void tick(), REFRESH_MS); });
    stopStatus = subscribeStream({
      path: '/events/status', event: 'status', schema: statusSchema, accept: acceptStatus,
      state: state => { statusStreamState.value = state; if (state === 'offline') statusFresh.value = false; },
      error: reason => { statusStreamError.value = reason; },
      degraded: reason => { statusStreamDegraded.value = reason; },
    });
    stopSubtitles = subscribeStream({
      path: '/events/subtitles', event: 'subtitle', schema: subtitleSchema, cursor: subtitles.current, tail: true,
      accept: acceptSubtitle,
      reset: () => { subtitles.clear(); records.value = []; replayQueue.length = 0; archivedIds.clear(); },
      state: state => { subtitleState.value = state; },
      error: reason => { subtitleError.value = reason; },
      degraded: reason => { subtitleStreamDegraded.value = reason; },
    });
  });
  onUnmounted(() => {
    disposed = true;
    clearTimeout(timer);
    clearTimeout(noticeTimer);
    clearPostImportModelRetry();
    stopCalibrateTimer();
    reads.abort();
    stopStatus?.(); stopSubtitles?.();
  });

  function needsManualAck(area: ActionArea) {
    return unknownEntries.value[area].some(item => item.manualConfirm);
  }

  function canAcknowledge(area: ActionArea) {
    return unknownEntries.value[area].length > 0 && canConfirm(area);
  }

  return {
    status, health, adapterOnline, ready, jobs, paused, models, preset, devices, records, busy, writing, reloading, errors, notice, noticeId,
    lifecycleAction, restartingService, switchingModelName,
    subtitleState, subtitleError, subtitleStorageError, subtitleStreamDegraded, statusStreamState, statusStreamError, statusStreamDegraded, downloadSupported,
    uploadGeneration, baselines, filesFresh, devicesFresh, modelsFresh, presetFresh, unknowns,
    modelImport, modelImportActive, fileConversionActive, busyFileModelIds, importCompletedRevision,
    needsManualAck,
    canAcknowledge,
    acknowledge: (area: ActionArea) => {
      if (!canAcknowledge(area)) return;
      unknownEntries.value[area] = [];
      if (area === 'devices') requiredBaselines.value = [];
    },
    dismissNotice, pauseNotice, resumeNotice, dismissError, setError, setNotice,
    reload, reloadFiles, refreshModels, perform, systemUp, systemDown, useModel, restart, setConfig, useDevice, setMicMixer, setParam, manualPending, setManualParams, submit, download,
    calibrationPhase, calibrationCountdown, calibrationResult, calibrationBusy, calibrate, applyCalibration, dismissCalibration,
    saveModelMeta, uploadModelAvatar, clearModelAvatar, submitModelImport, cancelModelImport, removeModel, reloadModels,
  };
}
