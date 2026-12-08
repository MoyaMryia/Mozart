<script setup lang="ts">
import { computed, nextTick, onUnmounted, ref, watch } from 'vue';
import type { ModelEntry, ModelImportStatus } from '../contracts';
import {
  findCurrentModel,
  matchesModelQuery,
  modelDisplayName,
  resolveCurrentModelId,
  type ModelWorkspaceTab,
} from '../models';
import AlertBanner from './AlertBanner.vue';
import ModelAvatar from './ModelAvatar.vue';
import PendingResult from './PendingResult.vue';

const props = withDefaults(defineProps<{
  models: ModelEntry[];
  activeModelId: string;
  modelImport: ModelImportStatus | null;
  modelImportActive: boolean;
  fileConversionActive?: boolean;
  ready: boolean;
  modelsFresh: boolean;
  systemBlocked?: boolean;
  busySwitch?: boolean;
  reloading?: boolean;
  refreshBlocked?: boolean;
  error: string;
  unknowns: string[];
  importUnknowns: string[];
  systemUnknowns?: string[];
  ackImportReady: boolean;
  manualImportAck?: boolean;
  busyImport: boolean;
}>(), {
  fileConversionActive: false,
  systemBlocked: false,
  busySwitch: false,
  reloading: false,
  refreshBlocked: false,
  systemUnknowns: () => [],
});

const emit = defineEmits<{
  useModel: [id: string];
  openModels: [tab: ModelWorkspaceTab];
  refreshStatus: [];
  acknowledgeImport: [];
  dismissError: [];
}>();

const pickerOpen = ref(false);
const pickerQuery = ref('');
const pickerDialogRef = ref<HTMLElement | null>(null);

const currentModel = computed(() => props.ready ? findCurrentModel(props.models, props.activeModelId) : null);
const currentModelId = computed(() => resolveCurrentModelId(props.models, props.activeModelId));
const displayName = computed(() => {
  if (!props.ready) return '状态未知';
  if (currentModel.value) return modelDisplayName(currentModel.value);
  return props.activeModelId || '未加载角色模型';
});
const emptySubtext = computed(() => {
  if (!props.ready) return '等待设备状态连接';
  return props.activeModelId || '点击头像快速切换或导入本地模型';
});
const hasCurrentAvatar = computed(() => Boolean(currentModel.value?.meta?.avatar_version));
const isAvatarActive = computed(() => props.ready && Boolean(currentModel.value || props.activeModelId));
const statusAlert = computed(() => {
  if (!props.ready) return { text: '未连接', cls: 'chip-muted' };
  if (currentModel.value && !currentModel.value.exists) return { text: '缺失', cls: 'chip-err' };
  return null;
});
const canOpenPicker = computed(() => props.ready && props.modelsFresh && !props.modelImportActive && !props.fileConversionActive && props.models.length > 0);
const canSwitchAny = computed(() => props.ready && props.modelsFresh && !props.systemBlocked && !props.busySwitch);
const filteredModels = computed(() => props.models.filter(item => matchesModelQuery(item, pickerQuery.value)));

function openPicker() {
  pickerQuery.value = '';
  pickerOpen.value = true;
}

function closePicker() {
  pickerOpen.value = false;
  pickerQuery.value = '';
}

function selectQuickModel(item: ModelEntry) {
  emit('useModel', item.id);
  closePicker();
}

function goManageModels() {
  closePicker();
  emit('openModels', 'switch');
}

function onWindowKeydown(event: KeyboardEvent) {
  if (event.key === 'Escape') closePicker();
}

watch(pickerOpen, async open => {
  if (open) {
    window.addEventListener('keydown', onWindowKeydown);
    await nextTick();
    pickerDialogRef.value?.focus();
  } else {
    window.removeEventListener('keydown', onWindowKeydown);
  }
});

watch(() => props.modelImportActive || props.fileConversionActive, active => {
  if (active && pickerOpen.value) closePicker();
});

onUnmounted(() => {
  window.removeEventListener('keydown', onWindowKeydown);
});
</script>

<template>
  <section id="sec-voice" class="card voice-stage-card shrink-0 p-4 md:p-4 space-y-2.5 scroll-mt-4" aria-label="变声音色">
    <div class="voice-stage-ambient" aria-hidden="true" />

    <div class="relative z-[1] flex items-center justify-between gap-2 min-w-0">
      <div class="flex items-center gap-2 min-w-0">
        <h2 class="text-xs font-extrabold tracking-widest text-ink-3 uppercase section-title shrink-0">变声音色</h2>
        <span v-if="statusAlert" :class="['chip shrink-0', statusAlert.cls]">{{ statusAlert.text }}</span>
      </div>
      <span v-if="ready && modelsFresh && models.length" class="text-micro font-mono text-ink-3 tabular-nums shrink-0">
        共 {{ models.length }} 个角色
      </span>
    </div>

    <!-- 主角舞台：可点击大尺寸头像直接快速切换角色 + 醒目展示名 + 紧凑次级导航入口 -->
    <div
      class="relative z-[1] grid grid-cols-[auto_minmax(0,1fr)] items-center gap-x-4 gap-y-3 sm:gap-y-2.5 md:gap-x-5 min-w-0"
      :data-active-model-id="ready ? (currentModel?.id ?? (activeModelId || undefined)) : undefined"
    >
      <button
        type="button"
        class="voice-avatar-trigger sm:row-span-2 self-center"
        :disabled="!canOpenPicker"
        :aria-label="canOpenPicker ? '点击头像快速切换角色' : fileConversionActive ? '文件转换进行中，暂不可切换角色' : '当前不可切换角色'"
        :title="canOpenPicker ? '点击头像快速切换角色' : fileConversionActive ? '文件转换进行中，暂不可切换角色' : undefined"
        @click="openPicker"
      >
        <ModelAvatar
          v-if="hasCurrentAvatar"
          :model-id="currentModel?.id ?? ''"
          :display-name="currentModel ? modelDisplayName(currentModel) : ''"
          :avatar-version="currentModel?.meta?.avatar_version ?? null"
          size="lg"
          :active="isAvatarActive"
        />
        <span
          v-else
          :class="[
            'voice-avatar-fallback inline-flex items-center justify-center rounded-[1.375rem] w-[6.5rem] h-[6.5rem] md:w-[7.25rem] md:h-[7.25rem] bg-subtle shrink-0',
            isAvatarActive
              ? 'is-active border-2 border-[color:var(--state-ok)] text-ink'
              : 'border-[1.5px] border-edge text-ink-3',
          ]"
          aria-hidden="true"
        >
          <svg class="w-8 h-8" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" viewBox="0 0 24 24">
            <path d="M12 2a3 3 0 0 0-3 3v7a3 3 0 0 0 6 0V5a3 3 0 0 0-3-3Z"/><path d="M19 10v2a7 7 0 0 1-14 0v-2"/><line x1="12" x2="12" y1="19" y2="22"/>
          </svg>
        </span>
        <span v-if="canOpenPicker" class="voice-avatar-badge" aria-hidden="true">
          <svg class="w-3.5 h-3.5" fill="none" stroke="currentColor" stroke-width="2.2" stroke-linecap="round" stroke-linejoin="round" viewBox="0 0 24 24">
            <path d="m16 3 4 4-4 4"/><path d="M20 7H4"/><path d="m8 21-4-4 4-4"/><path d="M4 17h16"/>
          </svg>
        </span>
      </button>

      <div class="min-w-0 space-y-1 sm:self-end">
        <h3 class="voice-hero-name text-ink truncate" :title="displayName">{{ displayName }}</h3>
        <p v-if="currentModel" class="voice-hero-id font-mono text-ink-3 truncate" translate="no">{{ currentModel.id }}</p>
        <p v-if="!currentModel" class="text-xs text-ink-3 truncate">{{ emptySubtext }}</p>
        <p v-else-if="currentModel.meta?.note" class="text-xs md:text-[13px] text-ink-2 model-card-note" :title="currentModel.meta.note">{{ currentModel.meta.note }}</p>
      </div>

      <!-- 次级入口跳往独立模型整页 -->
      <div class="col-span-2 sm:col-span-1 sm:self-start flex flex-wrap items-center gap-1.5">
        <button
          type="button"
          class="btn btn-outline btn-sm"
          @click="emit('openModels', 'switch')"
        >
          切换 / 管理
        </button>
        <button
          type="button"
          class="btn btn-outline btn-sm"
          @click="emit('openModels', 'finder')"
        >
          <svg class="w-3.5 h-3.5 text-[color:var(--state-ok)]" aria-hidden="true" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" viewBox="0 0 24 24">
            <path d="m12 3-1.9 5.8a2 2 0 0 1-1.3 1.3L3 12l5.8 1.9a2 2 0 0 1 1.3 1.3L12 21l1.9-5.8a2 2 0 0 1 1.3-1.3L21 12l-5.8-1.9a2 2 0 0 1-1.3-1.3Z"/>
          </svg>
          <span>AI 找音色</span>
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

    <AlertBanner :message="error" dismissible class="relative z-[1]" @dismiss="emit('dismissError')" />
    <PendingResult :messages="unknowns" :manual="false" :can-refresh="true" :reloading="reloading" :refresh-blocked="refreshBlocked" class="relative z-[1]" @refresh="emit('refreshStatus')" />
    <PendingResult :messages="importUnknowns" :enabled="ackImportReady" :busy="busyImport" :manual="manualImportAck ?? true" :can-refresh="true" :reloading="reloading" :refresh-blocked="refreshBlocked" class="relative z-[1]" @refresh="emit('refreshStatus')" @acknowledge="emit('acknowledgeImport')" />

    <!-- 主页快速选角弹窗（Teleport 至 body 顶层） -->
    <Teleport to="body">
      <div
        v-if="pickerOpen"
        class="modal-backdrop"
        @click.self="closePicker"
      >
        <div
          ref="pickerDialogRef"
          tabindex="-1"
          class="modal-panel voice-picker-modal card p-5 space-y-3.5 outline-none"
          role="dialog"
          aria-modal="true"
          aria-label="快速切换角色"
        >
          <div class="flex items-center justify-between gap-2">
            <div class="flex items-center gap-2 min-w-0">
              <h3 class="text-base font-extrabold text-ink truncate">快速切换角色</h3>
              <span class="text-micro font-mono text-ink-3 tabular-nums shrink-0">{{ models.length }} 个</span>
            </div>
            <button
              type="button"
              class="icon-button"
              aria-label="关闭快速切换"
              @click="closePicker"
            >
              <svg class="w-4 h-4" aria-hidden="true" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" viewBox="0 0 24 24"><path d="M18 6 6 18"/><path d="m6 6 12 12"/></svg>
            </button>
          </div>

          <PendingResult :messages="systemUnknowns" :manual="false" :can-refresh="true" :reloading="reloading" :refresh-blocked="refreshBlocked" @refresh="emit('refreshStatus')" />

          <div class="relative min-w-0">
            <label for="quick-model-search" class="sr-only">搜索角色</label>
            <input
              id="quick-model-search"
              v-model="pickerQuery"
              type="search"
              class="field w-full px-3 py-2 text-xs pr-8"
              placeholder="搜索角色名、ID、标签或备注…"
              autocomplete="off"
            >
            <button
              v-if="pickerQuery"
              type="button"
              class="absolute right-2 top-1/2 -translate-y-1/2 text-ink-3 hover:text-ink p-1"
              aria-label="清空快速搜索"
              @click="pickerQuery = ''"
            >
              <svg class="w-3.5 h-3.5" aria-hidden="true" fill="none" stroke="currentColor" stroke-width="2" viewBox="0 0 24 24"><path d="M18 6 6 18"/><path d="m6 6 12 12"/></svg>
            </button>
          </div>

          <div v-if="!filteredModels.length" class="rounded-xl border border-edge bg-surface px-4 py-6 text-center space-y-1.5">
            <p class="text-xs text-ink-3">未找到匹配「{{ pickerQuery }}」的角色</p>
            <button type="button" class="link-muted text-xs" @click="pickerQuery = ''">清空搜索条件</button>
          </div>
          <div v-else class="voice-picker-list">
            <button
              v-for="item in filteredModels"
              :key="item.id"
              type="button"
              :data-quick-model-id="item.id"
              :aria-label="`快速切换模型 ${item.id}`"
              :class="['voice-picker-item', { 'is-active': item.id === currentModelId, 'is-missing': !item.exists }]"
              :disabled="!item.exists || item.id === currentModelId || !canSwitchAny"
              @click="selectQuickModel(item)"
            >
              <ModelAvatar
                :model-id="item.id"
                :display-name="modelDisplayName(item)"
                :avatar-version="item.meta?.avatar_version"
                size="md"
                :active="item.id === currentModelId"
              />
              <div class="min-w-0 flex-1 text-left">
                <div class="flex items-center gap-1.5 min-w-0">
                  <span class="text-base font-extrabold text-ink truncate">{{ modelDisplayName(item) }}</span>
                </div>
                <p class="text-micro font-mono text-ink-3 truncate mt-0.5" translate="no">{{ item.id }}</p>
                <p v-if="item.meta?.note" class="text-xs text-ink-2 truncate mt-1">{{ item.meta.note }}</p>
              </div>
              <span v-if="item.id === currentModelId" class="chip chip-ok shrink-0">当前</span>
              <span v-else-if="!item.exists" class="chip chip-err shrink-0">缺失</span>
              <span v-else class="text-xs font-extrabold text-ink-2 shrink-0">切换</span>
            </button>
          </div>

          <div class="flex items-center justify-between gap-2 pt-2 border-t border-edge-soft">
            <button type="button" class="btn btn-outline btn-sm" @click="goManageModels">管理全部角色</button>
            <button type="button" class="btn btn-outline btn-sm" @click="closePicker">取消</button>
          </div>
        </div>
      </div>
    </Teleport>
  </section>
</template>
