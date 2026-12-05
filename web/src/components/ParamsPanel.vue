<script setup lang="ts">
import { computed, onUnmounted, reactive, watch } from 'vue';
import type { RvcCalibrateData, RvcParams } from '../contracts';
import { RVC_PARAM_FIELDS, RVC_PARAM_MAP, sliderPercent, type RvcParamKey } from '../rvcParams';
import type { CalibrationPhase } from '../useConsole';
import AlertBanner from './AlertBanner.vue';

const props = withDefaults(defineProps<{
  params: RvcParams | null;
  modelId: string | null;
  manual: boolean;
  manualPending: boolean | null;
  sculptor: boolean;
  ready: boolean;
  blocked: boolean;
  error?: string;
  embedded?: boolean;
  presetDirty: boolean;
  presetBusy: boolean;
  calibrationPhase?: CalibrationPhase;
  calibrationCountdown?: number;
  calibrationResult?: RvcCalibrateData | null;
}>(), {
  calibrationPhase: 'idle',
  calibrationCountdown: 5,
  calibrationResult: null,
});
const emit = defineEmits<{
  set: [key: string, value: string];
  toggleManual: [enabled: boolean];
  save: [];
  restore: [];
  dismissError: [];
  calibrate: [];
  applyCalibration: [];
  dismissCalibration: [];
}>();
// 调节后停顿片刻即应用；连点快捷按钮或拖动滑块只写一次最新值。
const APPLY_MS = 200;
const draft = reactive<Record<RvcParamKey, number>>({ pitch_shift: 0, index_rate: 0, protect: 0, rms_mix_rate: 0 });
const dirty = reactive<Record<RvcParamKey, boolean>>({ pitch_shift: false, index_rate: false, protect: false, rms_mix_rate: false });
// 已发出但未确认的值：报错时只回滚这些字段，不抹掉其他字段正在调节的内容。
const submitted = reactive<Record<RvcParamKey, string | undefined>>({ pitch_shift: undefined, index_rate: undefined, protect: undefined, rms_mix_rate: undefined });
const timers = new Map<RvcParamKey, ReturnType<typeof setTimeout>>();
const liveUi = (key: RvcParamKey) => props.params ? RVC_PARAM_MAP[key].toUi(props.params[key]) : 0;
const reset = (key: RvcParamKey) => { draft[key] = liveUi(key); dirty[key] = false; submitted[key] = undefined; };
const pending = computed(() => RVC_PARAM_FIELDS.some(({ key }) => dirty[key]));
const inputsBlocked = computed(() =>
  props.blocked
  || props.manualPending !== null
  || props.calibrationPhase === 'capturing'
  || props.calibrationPhase === 'analyzing'
  || props.calibrationPhase === 'applying',
);
const controlsDisabled = computed(() => inputsBlocked.value || !props.ready || !props.params);
const calibrateButtonLabel = computed(() => {
  if (props.calibrationPhase === 'capturing') return `采音中 ${props.calibrationCountdown}s`;
  if (props.calibrationPhase === 'analyzing') return '分析中…';
  if (props.calibrationPhase === 'applying') return '应用中…';
  return '一键试音校准';
});
const captureProgress = computed(() => {
  const remaining = Math.max(0, Math.min(5, props.calibrationCountdown));
  return Math.round(((5 - remaining) / 5) * 100);
});
const calibrationSummary = computed(() => {
  const d = props.calibrationResult?.diagnostics;
  if (!d) return '';
  return `你的音高 ${d.user_median_f0_hz.toFixed(1)} Hz → 目标 ${d.target_f0_hz.toFixed(1)} Hz · 有效人声 ${d.voiced_duration_s.toFixed(2)} s`;
});
const diagnosticItems = computed(() => {
  const d = props.calibrationResult?.diagnostics;
  if (!d) return [];
  return [
    { label: '输入中位基频', value: `${d.user_median_f0_hz.toFixed(1)} Hz` },
    { label: '目标模型基频', value: `${d.target_f0_hz.toFixed(1)} Hz` },
    { label: '有效有声帧', value: `${d.voiced_frames} 帧` },
    { label: '有效有声时长', value: `${d.voiced_duration_s.toFixed(2)} s` },
    { label: '输入峰值电平', value: `${d.input_peak_dbfs.toFixed(1)} dBFS` },
    { label: '底噪估计', value: `${d.noise_floor_dbfs.toFixed(1)} dBFS` },
    { label: '信噪比', value: `${d.snr_db.toFixed(1)} dB` },
    { label: '音色索引', value: d.has_index ? '可用' : '缺失' },
  ];
});
function onApplyCalibration() {
  if (!props.ready || !props.modelId || inputsBlocked.value || props.presetBusy || !props.calibrationResult) return;
  discardDraft();
  emit('applyCalibration');
}
function stopTimers() {
  for (const timer of timers.values()) clearTimeout(timer);
  timers.clear();
}
function discardDraft() {
  stopTimers();
  for (const { key } of RVC_PARAM_FIELDS) reset(key);
}
function toggleManual() {
  if (props.manual) discardDraft();
  emit('toggleManual', !props.manual);
}
let resetSubmittedOnUnblock = false;
watch(() => props.params, (params) => {
  if (!params) return;
  for (const field of RVC_PARAM_FIELDS) {
    const backendValue = params[field.key];
    if (submitted[field.key] !== undefined && Number(submitted[field.key]) === Number(backendValue)) {
      submitted[field.key] = undefined;
    }
    const inFlightDifferent = submitted[field.key] !== undefined && Number(submitted[field.key]) !== Number(backendValue);
    // 转换回后端值相等且无异值在途写入时才视为已确认，保留未确认的脏滑块及在途回退前提不被 SSE 覆盖。
    if (!inFlightDifferent && (!dirty[field.key] || field.toBackend(draft[field.key]) === Number(backendValue))) {
      draft[field.key] = field.toUi(backendValue);
      dirty[field.key] = false;
      submitted[field.key] = undefined;
    }
  }
}, { immediate: true, deep: true });
watch(() => props.manual, enabled => { if (!enabled) discardDraft(); });
watch(() => props.error, error => {
  if (!error) return;
  for (const field of RVC_PARAM_FIELDS) {
    if (dirty[field.key] && submitted[field.key] !== undefined && field.toBackendString(draft[field.key]) === submitted[field.key]) {
      reset(field.key);
    }
  }
});
watch(() => props.blocked, blocked => {
  if (blocked) resetSubmittedOnUnblock = true;
}, { immediate: true });
// 结果未知、模式切换或连接未就绪期间停止防抖；恢复可用后只重调未提交的脏草稿，已提交过的未知写入绝不自动重试。
watch(controlsDisabled, disabled => {
  if (disabled) { stopTimers(); return; }
  if (resetSubmittedOnUnblock) {
    resetSubmittedOnUnblock = false;
    for (const field of RVC_PARAM_FIELDS) {
      if (dirty[field.key] && submitted[field.key] !== undefined && field.toBackendString(draft[field.key]) === submitted[field.key]) {
        reset(field.key);
      }
    }
  }
  if (!props.manual) return;
  for (const field of RVC_PARAM_FIELDS) {
    const isUnsubmitted = submitted[field.key] === undefined || field.toBackendString(draft[field.key]) !== submitted[field.key];
    if (dirty[field.key] && Number.isFinite(draft[field.key]) && isUnsubmitted) schedule(field.key);
  }
});
function apply(key: RvcParamKey) {
  timers.delete(key);
  if (inputsBlocked.value || !props.manual || !props.ready || !props.params) return;
  const field = RVC_PARAM_MAP[key];
  const value = field.toBackendString(draft[key]);
  const target = props.params[key];
  if (Number(value) === Number(target) && submitted[key] === undefined) {
    draft[key] = field.toUi(target);
    dirty[key] = false;
    return;
  }
  submitted[key] = value;
  emit('set', 'rvc.' + key, value);
}
function schedule(key: RvcParamKey) { clearTimeout(timers.get(key)); timers.set(key, setTimeout(() => apply(key), APPLY_MS)); }
function onInput(key: RvcParamKey, event: Event) {
  if (controlsDisabled.value || !props.manual) return;
  const raw = Number((event.target as HTMLInputElement).value);
  if (!Number.isFinite(raw)) return;
  draft[key] = RVC_PARAM_MAP[key].clampUi(raw);
  dirty[key] = true;
  schedule(key);
}
function setShortcut(key: RvcParamKey, preset: number) {
  if (controlsDisabled.value || !props.manual) return;
  draft[key] = RVC_PARAM_MAP[key].clampUi(preset);
  dirty[key] = true;
  schedule(key);
}
onUnmounted(stopTimers);
</script>

<template>
  <section :class="embedded ? 'border-t border-edge-soft pt-4 md:pt-3 mt-4 md:mt-3' : 'card p-5 md:p-3'" :aria-label="embedded ? undefined : '变声参数'">
    <div class="flex items-center gap-2 mb-2.5 md:mb-2 min-w-0">
      <h2 class="text-sm font-extrabold tracking-wider text-ink uppercase section-title shrink-0">参数</h2>
      <!-- 与 default 预设不同时才出现：保存为默认、恢复默认。 -->
      <div v-if="manual" class="preset-actions" :class="{ 'is-visible': presetDirty }" :aria-hidden="!presetDirty">
        <button type="button" class="icon-button icon-button-accent" aria-label="保存为 default 预设" title="把当前参数保存为 default 预设" :disabled="!presetDirty || presetBusy || pending || inputsBlocked || !ready" @click="emit('save')">
          <svg class="w-4 h-4" aria-hidden="true" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" viewBox="0 0 24 24"><path d="M15.2 3a2 2 0 0 1 1.4.6l3.8 3.8a2 2 0 0 1 .6 1.4V19a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2z"/><path d="M17 21v-7a1 1 0 0 0-1-1H8a1 1 0 0 0-1 1v7"/><path d="M7 3v4a1 1 0 0 0 1 1h7"/></svg>
        </button>
        <button type="button" class="icon-button" aria-label="恢复 default 预设" title="重新载入 default 预设" :disabled="!presetDirty || presetBusy || pending || inputsBlocked || !ready" @click="emit('restore')">
          <svg class="w-4 h-4" aria-hidden="true" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" viewBox="0 0 24 24"><path d="M3 12a9 9 0 1 0 9-9 9.75 9.75 0 0 0-6.74 2.74L3 8"/><path d="M3 3v5h5"/></svg>
        </button>
      </div>
      <span v-if="!embedded" class="text-micro font-mono font-bold text-ink-2 bg-surface border border-edge rounded-md px-2 py-1 max-w-[60%] truncate ml-auto shrink-0" translate="no">{{ modelId ?? '未加载模型' }}</span>
    </div>
    <div class="flex flex-wrap items-center justify-between gap-2 mb-3 md:mb-2.5">
      <button type="button" role="switch" :aria-checked="manual" class="btn btn-sm" :class="{ 'btn-accent': manual }" :disabled="!ready || inputsBlocked || presetBusy" @click="toggleManual">
        手动调参（备用）
      </button>
      <span class="text-xs text-ink-3">{{ manualPending !== null ? '切换中…' : !ready ? '状态未知' : manual ? '手动调参已开启' : sculptor ? '自动塑形 · L2 已就绪' : '默认基线' }}</span>
    </div>
    <AlertBanner :message="error" dismissible class="mb-3 md:mb-2.5" @dismiss="emit('dismissError')" />
    <div class="calibrate-box mb-3 md:mb-2.5">
      <div class="calibrate-header">
        <div class="min-w-0">
          <div class="flex items-center gap-1.5">
            <svg class="w-3.5 h-3.5 text-ink-2 shrink-0" aria-hidden="true" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" viewBox="0 0 24 24"><path d="M12 2a3 3 0 0 0-3 3v7a3 3 0 0 0 6 0V5a3 3 0 0 0-3-3Z"/><path d="M19 10v2a7 7 0 0 1-14 0v-2"/><line x1="12" x2="12" y1="19" y2="22"/></svg>
            <span class="text-xs font-extrabold text-ink">快速试音校准</span>
          </div>
          <p class="text-micro text-ink-3 mt-0.5 leading-snug">点击后自然说话或唱歌约 5 秒，无需固定念词。</p>
        </div>
        <button
          type="button"
          class="btn btn-sm shrink-0"
          :class="calibrationPhase === 'capturing' || calibrationPhase === 'analyzing' ? 'btn-accent' : 'btn-outline'"
          :disabled="!ready || !modelId || inputsBlocked || presetBusy"
          @click="emit('calibrate')"
        >{{ calibrateButtonLabel }}</button>
      </div>
      <div v-if="calibrationPhase === 'capturing' || calibrationPhase === 'analyzing'" class="calibrate-status mt-2.5" role="status" aria-live="polite">
        <template v-if="calibrationPhase === 'capturing'">
          <div class="flex items-center justify-between gap-2">
            <div class="flex items-center gap-2 min-w-0">
              <span class="calibrate-live-dot" aria-hidden="true" />
              <p class="text-xs font-extrabold text-ink tabular-nums">采音倒计时 {{ calibrationCountdown }} s</p>
            </div>
            <span class="calibrate-badge">扬声器已静音</span>
          </div>
          <div class="calibrate-progress-track mt-2" aria-hidden="true">
            <div class="calibrate-progress-fill" :style="{ width: `${captureProgress}%` }" />
          </div>
          <p class="text-micro text-ink-3 mt-1.5">采音期间扬声器输出已临时静音，请自然说话或唱歌…</p>
        </template>
        <template v-else>
          <div class="flex items-center gap-2">
            <svg class="w-3.5 h-3.5 text-ink-2 icon-spin shrink-0" aria-hidden="true" fill="none" stroke="currentColor" stroke-width="2.2" stroke-linecap="round" viewBox="0 0 24 24"><path d="M21 12a9 9 0 1 1-6.219-8.56"/></svg>
            <p class="text-xs font-extrabold text-ink">正在闭环分析评分…</p>
          </div>
          <p class="text-micro text-ink-3 mt-1">正在评估音高与音色参数，扬声器将在完成后自动恢复。</p>
        </template>
      </div>
      <div v-else-if="calibrationResult && (calibrationPhase === 'preview' || calibrationPhase === 'applying')" class="calibrate-preview mt-2.5" aria-label="试音校准推荐结果">
        <div class="flex items-start justify-between gap-2 mb-2.5">
          <div class="min-w-0">
            <h3 class="text-xs font-extrabold text-ink">校准推荐参数</h3>
            <p class="text-micro text-ink-3 mt-0.5">尚未写入，点击下方按钮后生效</p>
          </div>
          <button
            type="button"
            class="link-muted text-micro shrink-0"
            :disabled="calibrationPhase === 'applying'"
            @click="emit('dismissCalibration')"
          >关闭</button>
        </div>
        <dl class="calibrate-param-grid">
          <div v-for="field in RVC_PARAM_FIELDS" :key="field.key" class="calibrate-param-tile">
            <dt class="text-micro text-ink-3 truncate">{{ field.label }}</dt>
            <dd class="calibrate-param-val font-mono font-extrabold text-ink tabular-nums">{{ field.format(field.toUi(calibrationResult[field.key])) }}</dd>
          </div>
        </dl>
        <p class="calibrate-summary mt-2 tabular-nums">{{ calibrationSummary }}</p>
        <div v-if="!calibrationResult.diagnostics.has_index" class="alert-box alert-box-warn mt-2" role="status">
          <p class="alert-text">当前模型无有效 .index，已跳过索引与保护搜索，保持默认回退（0% / 34%）。</p>
        </div>
        <details class="calibrate-diag-details mt-2">
          <summary class="calibrate-diag-summary">
            <svg class="w-3 h-3 console-chevron shrink-0" aria-hidden="true" fill="none" stroke="currentColor" stroke-width="2.2" stroke-linecap="round" stroke-linejoin="round" viewBox="0 0 24 24"><path d="m9 18 6-6-6-6"/></svg>
            <span>查看详细检测数据</span>
          </summary>
          <dl class="calibrate-diag-grid mt-2">
            <div v-for="item in diagnosticItems" :key="item.label" class="calibrate-kv">
              <dt class="text-micro text-ink-3 truncate">{{ item.label }}</dt>
              <dd class="text-micro font-mono font-bold text-ink-2 tabular-nums">{{ item.value }}</dd>
            </div>
          </dl>
        </details>
        <button
          type="button"
          class="btn btn-accent btn-sm w-full mt-2.5"
          :disabled="!ready || !modelId || inputsBlocked || presetBusy"
          @click="onApplyCalibration"
        >{{ calibrationPhase === 'applying' ? '应用中…' : '应用推荐参数' }}</button>
      </div>
    </div>
    <template v-if="manual">
      <div class="param-list">
        <div v-for="field in RVC_PARAM_FIELDS" :key="field.key" class="param-row">
          <div class="flex flex-wrap items-center justify-between gap-2 mb-1.5">
            <label :for="'param-' + field.key" class="text-sm md:text-xs font-bold text-ink-2 truncate">{{ field.label }}</label>
            <div class="flex items-center gap-2 shrink-0">
              <div v-if="field.shortcuts?.length" class="pitch-shortcuts" role="group" :aria-label="field.label + '快捷按钮'">
                <button
                  v-for="preset in field.shortcuts"
                  :key="preset"
                  type="button"
                  class="pitch-shortcut-btn"
                  :class="{ 'is-active': draft[field.key] === preset }"
                  :aria-pressed="draft[field.key] === preset"
                  :title="'设为 ' + field.format(preset)"
                  :disabled="controlsDisabled"
                  @click="setShortcut(field.key, preset)"
                >{{ preset > 0 ? '+' + preset : String(preset) }}</button>
              </div>
              <span class="param-readout font-mono text-xs font-extrabold text-ink tabular-nums" :data-param-readout="field.key">{{ field.format(draft[field.key]) }}</span>
            </div>
          </div>
          <input
            :id="'param-' + field.key"
            type="range"
            :min="field.min"
            :max="field.max"
            :step="field.step"
            :value="draft[field.key]"
            :aria-valuetext="field.ariaValueText(draft[field.key])"
            :style="{ '--slider-pct': `${sliderPercent(field, draft[field.key])}%` }"
            class="param-slider w-full"
            :disabled="controlsDisabled"
            @input="onInput(field.key, $event)"
          >
        </div>
      </div>
      <p class="text-micro text-ink-3 mt-2.5 text-right">音高提取：{{ params?.f0_method ?? '未知' }}</p>
    </template>
  </section>
</template>
