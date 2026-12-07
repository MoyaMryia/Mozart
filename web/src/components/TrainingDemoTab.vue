<script setup lang="ts">
import { computed, onUnmounted, ref } from 'vue';
import { formatBytes } from '../models';
import AlertBanner from './AlertBanner.vue';
import ProgressBar from './ProgressBar.vue';

// 纯前端独立演示页：绝不调用后端 API，绝不修改真实模型列表或设备状态。
const emit = defineEmits<{ goImport: [] }>();

interface SampleClip {
  name: string;
  size: number;
}

type QualityTier = '40k' | '48k';
type PlanTier = 'single' | 'pack';
type DemoPhase = 'idle' | 'running' | 'completed';

const DEMO_STEPS = [
  { title: '素材预处理与人声提取', targetPercent: 34 },
  { title: '音色特征建模与 Mozart 配方校准', targetPercent: 72 },
  { title: '封装私有交付包并启用自动塑形配置', targetPercent: 100 },
] as const;

const QUALITY_OPTIONS: ReadonlyArray<{ id: QualityTier; title: string; detail: string }> = [
  { id: '40k', title: '标准 40 kHz', detail: '均衡实时延迟与音色自然度 · 自动塑形默认开启' },
  { id: '48k', title: '高保真 48 kHz', detail: '保留更多高频齿音细节 · 自动塑形默认开启' },
];

const PLAN_OPTIONS: ReadonlyArray<{ id: PlanTier; title: string; price: string; detail: string }> = [
  { id: 'single', title: '按次定制', price: '¥19 / 次（演示价格）', detail: '单角色快速定制，生成后仅限本人设备下载导入' },
  { id: 'pack', title: '积分包', price: '¥69 / 5 次（演示价格）', detail: '多角色通用额度，支持随时更换自备素材重训' },
];

const clips = ref<SampleClip[]>([]);
const consent = ref(false);
const quality = ref<QualityTier>('40k');
const plan = ref<PlanTier>('single');
const phase = ref<DemoPhase>('idle');
const stepIndex = ref(0);
const percent = ref(0);
const audioInput = ref<HTMLInputElement | null>(null);
let timer: ReturnType<typeof setInterval> | undefined;

const totalSize = computed(() => clips.value.reduce((sum, item) => sum + item.size, 0));
const canStart = computed(() => phase.value === 'idle' && clips.value.length > 0 && consent.value);
const currentStep = computed(() => DEMO_STEPS[Math.min(stepIndex.value, DEMO_STEPS.length - 1)]);
const selectedQualityLabel = computed(() => QUALITY_OPTIONS.find(item => item.id === quality.value)?.title ?? '');
const selectedPlanLabel = computed(() => PLAN_OPTIONS.find(item => item.id === plan.value)?.title ?? '');

function stopTimer() {
  if (timer !== undefined) {
    clearInterval(timer);
    timer = undefined;
  }
}

onUnmounted(stopTimer);

function onPickAudio(event: Event) {
  const input = event.target as HTMLInputElement;
  const files = Array.from(input.files ?? []);
  input.value = '';
  if (!files.length) return;
  clips.value = files.map(file => ({ name: file.name, size: file.size }));
}

function loadSampleClips() {
  clips.value = [
    { name: 'sample-voice-clean-01.wav', size: 18_400_000 },
    { name: 'sample-voice-clean-02.wav', size: 14_200_000 },
  ];
}

function stepIndexForPercent(value: number): number {
  const index = DEMO_STEPS.findIndex(step => value < step.targetPercent);
  return index === -1 ? DEMO_STEPS.length - 1 : index;
}

function startDemo() {
  if (!canStart.value) return;
  stopTimer();
  phase.value = 'running';
  percent.value = 12;
  stepIndex.value = stepIndexForPercent(percent.value);
  timer = setInterval(() => {
    const next = Math.min(100, percent.value + 16);
    percent.value = next;
    stepIndex.value = stepIndexForPercent(next);
    if (next >= 100) {
      stopTimer();
      phase.value = 'completed';
    }
  }, 550);
}

function fastForward() {
  stopTimer();
  stepIndex.value = DEMO_STEPS.length - 1;
  percent.value = 100;
  phase.value = 'completed';
}

function resetDemo() {
  stopTimer();
  phase.value = 'idle';
  stepIndex.value = 0;
  percent.value = 0;
}
</script>

<template>
  <div class="space-y-4 max-w-4xl mx-auto">
    <!-- 醒目演示标识与隔离声明 -->
    <AlertBanner tone="warn">
      <div class="space-y-1">
        <div class="flex items-center gap-2 flex-wrap">
          <span class="chip chip-warn">演示预览</span>
          <span class="text-xs font-extrabold">私密音色定制流程预览</span>
        </div>
        <p class="alert-text">
          本页仅用于展示私密定制流程，不发起真实训练，不会上传音频，也不会修改设备状态或模型列表。
        </p>
      </div>
    </AlertBanner>

    <!-- 步骤 1：本地干声与声明 -->
    <div class="rounded-xl border border-edge bg-surface/75 p-3.5 space-y-3">
      <div class="flex items-center justify-between gap-2 flex-wrap">
        <h3 class="text-xs font-extrabold tracking-wider text-ink uppercase section-title">1. 自备干声素材</h3>
        <div class="flex items-center gap-2">
          <input ref="audioInput" type="file" accept="audio/*" multiple aria-label="选择本地示例干声" class="sr-only" :disabled="phase === 'running'" @change="onPickAudio">
          <button type="button" class="btn btn-outline btn-sm" :disabled="phase === 'running'" @click="audioInput?.click()">选择本地音频</button>
          <button type="button" class="btn btn-outline btn-sm" :disabled="phase === 'running'" @click="loadSampleClips">载入示例干声</button>
        </div>
      </div>

      <div v-if="clips.length" class="rounded-lg bg-subtle/70 border border-edge-soft px-3 py-2 space-y-1">
        <div v-for="clip in clips" :key="clip.name" class="flex items-center justify-between gap-2 text-xs">
          <span class="font-mono text-ink truncate">{{ clip.name }}</span>
          <span class="text-micro font-mono text-ink-3 shrink-0">{{ formatBytes(clip.size) }}</span>
        </div>
        <div class="text-micro text-ink-3 pt-1 border-t border-edge-soft">
          仅本地读取文件名与大小（共 {{ clips.length }} 段，{{ formatBytes(totalSize) }}），不会上传到设备或外部服务。
        </div>
      </div>
      <p v-else class="text-xs text-ink-3">尚未选择音频，可选择本地干声或点击「载入示例干声」体验流程。</p>

      <label class="flex items-start gap-2.5 text-xs text-ink-2 cursor-pointer select-none">
        <input v-model="consent" type="checkbox" class="mt-0.5 shrink-0" :disabled="phase === 'running'">
        <span>确认素材自备，定制产物仅限本人设备配置、不公开分发</span>
      </label>
    </div>

    <!-- 步骤 2：Mozart 适配档位与演示套餐 -->
    <div class="grid grid-cols-1 sm:grid-cols-2 gap-3">
      <div class="rounded-xl border border-edge bg-surface/75 p-3.5 space-y-2.5">
        <h3 class="text-xs font-extrabold tracking-wider text-ink uppercase section-title">2. Mozart 适配档位</h3>
        <div class="space-y-2" role="radiogroup" aria-label="Mozart 适配档位">
          <button
            v-for="opt in QUALITY_OPTIONS"
            :key="opt.id"
            type="button"
            role="radio"
            :aria-checked="quality === opt.id"
            :class="['demo-option-card', { 'is-active': quality === opt.id }]"
            :disabled="phase === 'running'"
            @click="quality = opt.id"
          >
            <div class="text-xs font-extrabold text-ink">{{ opt.title }}</div>
            <div class="text-micro text-ink-3 mt-0.5">{{ opt.detail }}</div>
          </button>
        </div>
      </div>

      <div class="rounded-xl border border-edge bg-surface/75 p-3.5 space-y-2.5">
        <h3 class="text-xs font-extrabold tracking-wider text-ink uppercase section-title">3. 轻量化定制档位</h3>
        <div class="space-y-2" role="radiogroup" aria-label="演示付费档位">
          <button
            v-for="opt in PLAN_OPTIONS"
            :key="opt.id"
            type="button"
            role="radio"
            :aria-checked="plan === opt.id"
            :class="['demo-option-card', { 'is-active': plan === opt.id }]"
            :disabled="phase === 'running'"
            @click="plan = opt.id"
          >
            <div class="flex items-center justify-between gap-2">
              <span class="text-xs font-extrabold text-ink">{{ opt.title }}</span>
              <span class="text-micro font-mono font-bold text-ink-2">{{ opt.price }}</span>
            </div>
            <div class="text-micro text-ink-3 mt-0.5">{{ opt.detail }}</div>
          </button>
        </div>
      </div>
    </div>

    <!-- 步骤 3：简化 3 步进度演示 -->
    <div class="rounded-xl border border-edge bg-surface p-3.5 space-y-3">
      <div class="flex flex-wrap items-center justify-between gap-2">
        <div class="space-y-0.5">
          <h3 class="text-xs font-extrabold tracking-wider text-ink uppercase section-title">模拟定制进度</h3>
          <p class="text-xs text-ink-2">
            <template v-if="phase === 'idle'">准备就绪后点击开始模拟，共 3 个简化阶段。</template>
            <template v-else-if="phase === 'running'">步骤 {{ stepIndex + 1 }}/3：{{ currentStep.title }}</template>
            <template v-else>演示完成：已生成模拟私有交付包。</template>
          </p>
        </div>
        <span class="text-xs font-mono font-bold text-ink-2 tabular-nums">{{ percent }}%</span>
      </div>

      <ProgressBar size="md" :value="percent" label="模拟定制进度" />

      <ol class="grid grid-cols-1 sm:grid-cols-3 gap-2 list-none">
        <li
          v-for="(step, idx) in DEMO_STEPS"
          :key="step.title"
          :class="[
            'rounded-lg border px-2.5 py-2 text-micro',
            phase !== 'idle' && (phase === 'completed' || idx <= stepIndex)
              ? 'border-[color:var(--state-ok)] bg-[color:var(--ok-bg)] text-[color:var(--ok-text)] font-bold'
              : 'border-edge bg-subtle/50 text-ink-3',
          ]"
        >
          {{ idx + 1 }}. {{ step.title }}
        </li>
      </ol>

      <div class="flex flex-wrap items-center gap-2">
        <button v-if="phase === 'idle'" type="button" class="btn btn-accent btn-md" :disabled="!canStart" @click="startDemo">
          开始演示定制
        </button>
        <button v-if="phase === 'running'" type="button" class="btn btn-accent btn-sm" @click="fastForward">
          一键快进
        </button>
        <button v-if="phase !== 'idle'" type="button" class="btn btn-outline btn-sm" @click="resetDemo">
          重置演示
        </button>
      </div>
    </div>

    <!-- 步骤 4：私有交付预览卡片 -->
    <div v-if="phase === 'completed'" class="rounded-xl border-2 border-[color:var(--state-ok)] bg-[color:var(--ok-bg)] p-4 space-y-2.5">
      <div class="flex items-center justify-between gap-2 flex-wrap">
        <span class="text-sm font-extrabold text-[color:var(--ok-text)]">私有交付预览（仅限本人导入，下载后自动销毁）</span>
        <span class="chip chip-ok">演示预览</span>
      </div>
      <p class="text-xs text-ink-2 leading-relaxed">
        配方摘要：{{ selectedQualityLabel }} · {{ selectedPlanLabel }} · 自动塑形已启用 · 自备素材 {{ clips.length }} 段。
        当前为演示预览，未向真实角色清单添加任何项目；如需导入本地模型包，请前往「导入与管理」。
      </p>
      <div class="flex flex-wrap items-center gap-2 pt-0.5">
        <button type="button" class="btn btn-accent btn-md" @click="emit('goImport')">前往导入与管理</button>
        <button type="button" class="btn btn-outline btn-sm" @click="resetDemo">再次演示</button>
      </div>
    </div>
  </div>
</template>
