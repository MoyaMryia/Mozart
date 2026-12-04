<script setup lang="ts">
import { computed } from 'vue';
import type { ModelEntry, ModelImportStatus } from '../contracts';
import {
  MODEL_IMPORT_STAGE_LABELS,
  VOICE_HINT_LABELS,
  findCurrentModel,
  formatSampleRate,
  modelDisplayName,
  modelVisibleTags,
  type ModelWorkspaceTab,
} from '../models';
import AlertBanner from './AlertBanner.vue';
import ModelAvatar from './ModelAvatar.vue';
import PendingResult from './PendingResult.vue';

const MAX_COMPACT_TAGS = 3;

const props = defineProps<{
  models: ModelEntry[];
  activeModelId: string;
  modelImport: ModelImportStatus | null;
  modelImportActive: boolean;
  ready: boolean;
  modelsFresh: boolean;
  error: string;
  unknowns: string[];
  ackReady: boolean;
  busyOps: boolean;
  importUnknowns: string[];
  ackImportReady: boolean;
  busyImport: boolean;
}>();

const emit = defineEmits<{
  openModels: [tab: ModelWorkspaceTab];
  acknowledge: [];
  acknowledgeImport: [];
  dismissError: [];
}>();

const currentModel = computed(() => findCurrentModel(props.models, props.activeModelId));
const displayName = computed(() => {
  if (!props.ready) return '状态未知';
  if (currentModel.value) return modelDisplayName(currentModel.value);
  return props.activeModelId || '未加载角色模型';
});
const subId = computed(() => {
  if (!props.ready) return '等待设备状态连接';
  if (currentModel.value) return currentModel.value.id;
  if (props.activeModelId) return props.activeModelId;
  return '点击右侧入口切换或导入本地模型';
});
const statusChip = computed(() => {
  if (!props.ready) return { text: '未知', cls: 'chip-muted' };
  if (currentModel.value && !currentModel.value.exists) return { text: '缺失', cls: 'chip-err' };
  if (currentModel.value || props.activeModelId) return { text: '当前', cls: 'chip-ok' };
  return { text: '未加载', cls: 'chip-muted' };
});
const allTags = computed(() => currentModel.value ? modelVisibleTags(currentModel.value) : []);
const shownTags = computed(() => allTags.value.slice(0, MAX_COMPACT_TAGS));
const overflowTagCount = computed(() => Math.max(0, allTags.value.length - MAX_COMPACT_TAGS));
const activeImportStageText = computed(() => {
  const stage = props.modelImport?.stage;
  if (stage && stage in MODEL_IMPORT_STAGE_LABELS) return MODEL_IMPORT_STAGE_LABELS[stage];
  return '正在处理模型导入';
});
</script>

<template>
  <section id="sec-voice" class="card p-4 md:p-3.5 space-y-2.5 scroll-mt-4" aria-label="变声音色">
    <div class="flex items-center justify-between gap-2 min-w-0">
      <div class="flex items-center gap-2 min-w-0">
        <h2 class="text-sm md:text-base font-extrabold tracking-wider text-ink uppercase section-title shrink-0">变声音色</h2>
        <span :class="['chip shrink-0', statusChip.cls]">{{ statusChip.text }}</span>
      </div>
      <span v-if="ready && modelsFresh && models.length" class="text-micro font-mono text-ink-3 tabular-nums shrink-0">
        共 {{ models.length }} 个角色
      </span>
    </div>

    <!-- 紧凑主体：左侧当前 1 个模型，右侧 3 个独立页跳转入口 -->
    <div class="flex flex-col sm:flex-row sm:items-center gap-3 min-w-0">
      <div
        class="flex items-center gap-3 min-w-0 flex-1"
        :data-active-model-id="currentModel?.id ?? (activeModelId || undefined)"
      >
        <ModelAvatar
          :model-id="currentModel?.id ?? (activeModelId || 'none')"
          :display-name="currentModel ? modelDisplayName(currentModel) : (ready ? '未' : '?')"
          :avatar-version="currentModel?.meta?.avatar_version"
          size="lg"
          :active="ready && Boolean(currentModel || activeModelId)"
        />
        <div class="min-w-0 flex-1">
          <div class="flex items-baseline gap-2 min-w-0">
            <h3 class="text-sm md:text-base font-extrabold text-ink truncate" :title="displayName">{{ displayName }}</h3>
            <span v-if="currentModel" class="text-micro font-mono text-ink-3 truncate shrink-0" translate="no">{{ currentModel.id }}</span>
          </div>
          <p v-if="!currentModel" class="text-xs text-ink-3 truncate mt-0.5">{{ subId }}</p>
          <template v-else>
            <div class="flex flex-wrap items-center gap-1 mt-1">
              <span v-if="currentModel.capabilities?.sample_rate" class="chip chip-muted">{{ formatSampleRate(currentModel.capabilities.sample_rate) }}</span>
              <span v-if="currentModel.capabilities?.has_sculptor" class="chip chip-info">自动塑形</span>
              <span v-if="currentModel.capabilities?.has_file && !currentModel.capabilities?.has_realtime" class="chip chip-warn">仅文件</span>
              <span v-if="currentModel.meta?.voice_hint" class="chip chip-muted">{{ VOICE_HINT_LABELS[currentModel.meta.voice_hint] }}</span>
              <span v-for="tag in shownTags" :key="tag" class="chip chip-muted">{{ tag }}</span>
              <span v-if="overflowTagCount" class="chip chip-muted">+{{ overflowTagCount }}</span>
            </div>
            <p v-if="currentModel.meta?.note" class="text-xs text-ink-2 truncate mt-1" :title="currentModel.meta.note">{{ currentModel.meta.note }}</p>
          </template>
        </div>
      </div>

      <!-- 三个分层跳转按钮：切换/管理（主）、导入（次，带进度点）、定制训练（次） -->
      <div class="flex flex-wrap items-center gap-1.5 sm:justify-end shrink-0">
        <button
          type="button"
          class="btn btn-accent btn-sm"
          @click="emit('openModels', 'switch')"
        >
          切换 / 管理
        </button>
        <button
          type="button"
          class="btn btn-outline btn-sm"
          @click="emit('openModels', 'import')"
        >
          <span v-if="modelImportActive" class="model-tab-dot dot-pulse" aria-hidden="true"></span>
          <span>{{ modelImportActive ? `导入中 ${modelImport?.percent ?? 0}%` : '导入' }}</span>
        </button>
        <button
          type="button"
          class="btn btn-outline btn-sm"
          @click="emit('openModels', 'training')"
        >
          定制训练
        </button>
      </div>
    </div>

    <!-- 后台导入进行中状态提示条 -->
    <div
      v-if="modelImportActive"
      class="alert-box alert-box-warn items-center"
      role="status"
    >
      <p class="alert-text font-bold">{{ activeImportStageText }}（{{ modelImport?.percent ?? 0 }}%）· 导入期间暂不可切换角色</p>
      <button type="button" class="btn btn-outline btn-sm shrink-0" @click="emit('openModels', 'import')">查看进度</button>
    </div>

    <AlertBanner :message="error" dismissible @dismiss="emit('dismissError')" />
    <PendingResult :messages="unknowns" :enabled="ackReady" :busy="busyOps" @acknowledge="emit('acknowledge')" />
    <PendingResult :messages="importUnknowns" :enabled="ackImportReady" :busy="busyImport" @acknowledge="emit('acknowledgeImport')" />
  </section>
</template>
