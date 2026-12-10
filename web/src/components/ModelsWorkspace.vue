<script setup lang="ts">
import { computed, nextTick, onUnmounted, ref, watch } from 'vue';
import type { ModelImportSubmitPayload, ModelMetaPatch } from '../api';
import type { ModelEntry, ModelImportStatus } from '../contracts';
import {
  canSwitchModels,
  matchesModelQuery,
  modelDisplayName,
  modelRemoveBlockedReason,
  resolveCurrentModelId,
  type ModelWorkspaceTab,
} from '../models';
import AlertBanner from './AlertBanner.vue';
import ModelAvatar from './ModelAvatar.vue';
import ModelImportTab from './ModelImportTab.vue';
import ModelMetaEditor from './ModelMetaEditor.vue';
import PendingResult from './PendingResult.vue';
import RefreshIcon from './RefreshIcon.vue';
import TrainingDemoTab from './TrainingDemoTab.vue';
import WeightFinderTab from './WeightFinderTab.vue';

const props = defineProps<{
  activeTab: ModelWorkspaceTab;
  finderActive?: boolean;
  models: ModelEntry[];
  activeModelId: string;
  modelImport: ModelImportStatus | null;
  modelImportActive: boolean;
  fileConversionActive?: boolean;
  busyFileModelIds?: readonly string[];
  ready: boolean;
  modelsFresh: boolean;
  systemBlocked: boolean;
  busySwitch: boolean;
  busyMeta: boolean;
  busyImport: boolean;
  busyManage: boolean;
  reloading?: boolean;
  refreshBlocked?: boolean;
  switchError: string;
  metaError: string;
  importError: string;
  manageError: string;
  unknowns: string[];
  importUnknowns: string[];
  ackImportReady: boolean;
  manualImportAck?: boolean;
  systemUnknowns: string[];
}>();

const emit = defineEmits<{
  'update:activeTab': [tab: ModelWorkspaceTab];
  back: [];
  useModel: [id: string];
  saveMeta: [id: string, patch: ModelMetaPatch, done: (ok: boolean) => void];
  uploadAvatar: [id: string, file: File, done: (ok: boolean) => void];
  clearAvatar: [id: string, done: (ok: boolean) => void];
  submitImport: [payload: ModelImportSubmitPayload, done: (ok: boolean) => void];
  cancelImport: [jobId?: string];
  removeModel: [id: string, done: (ok: boolean) => void];
  reloadModels: [];
  refreshStatus: [];
  goCalibrate: [modelId?: string];
  notify: [message: string];
  acknowledgeImport: [];
  dismissSwitchError: [];
  dismissMetaError: [];
  dismissImportError: [];
  dismissManageError: [];
}>();

const TABS: ReadonlyArray<{ id: ModelWorkspaceTab; label: string }> = [
  { id: 'switch', label: '角色切换' },
  { id: 'finder', label: 'AI 找音色' },
  { id: 'import', label: '导入与管理' },
  { id: 'training', label: '定制训练' },
];

const searchQuery = ref('');
const editingModelId = ref<string | null>(null);
const removingModel = ref<ModelEntry | null>(null);
const removeDialogRef = ref<HTMLElement | null>(null);
const tabRefs = ref<Array<HTMLButtonElement | null>>([]);

const currentModelId = computed(() => resolveCurrentModelId(props.models, props.activeModelId));
const filteredModels = computed(() => props.models.filter(item => matchesModelQuery(item, searchQuery.value)));
const editingModel = computed(() => editingModelId.value ? (props.models.find(item => item.id === editingModelId.value) ?? null) : null);
const opsBlocked = computed(() => !!props.unknowns.length);
const importBlocked = computed(() => !!props.importUnknowns.length);
const canSwitchAny = computed(() => canSwitchModels({
  ready: props.ready,
  modelsFresh: props.modelsFresh,
  systemBlocked: props.systemBlocked,
  busySwitch: props.busySwitch,
  modelImportActive: props.modelImportActive,
  fileConversionActive: props.fileConversionActive,
}));
function removeBlockedReason(item: ModelEntry) {
  return modelRemoveBlockedReason(item, currentModelId.value, props.busyFileModelIds ?? []);
}

function setTab(tab: ModelWorkspaceTab) {
  emit('update:activeTab', tab);
}

function setTabRef(index: number, el: unknown) {
  tabRefs.value[index] = el instanceof HTMLButtonElement ? el : null;
}

function isModelCurrent(item: ModelEntry) {
  return item.id === currentModelId.value;
}

function canSwitchTo(item: ModelEntry) {
  return item.exists && !isModelCurrent(item) && canSwitchAny.value;
}

function onSelectModel(item: ModelEntry) {
  if (!canSwitchTo(item)) return;
  emit('useModel', item.id);
}

function openEditor(item: ModelEntry) {
  emit('dismissMetaError');
  editingModelId.value = item.id;
}

function openRemoveConfirm(item: ModelEntry) {
  emit('dismissManageError');
  removingModel.value = item;
}

function confirmRemove() {
  const target = removingModel.value;
  if (!target || props.busyManage || opsBlocked.value) return;
  emit('removeModel', target.id, ok => {
    if (ok) removingModel.value = null;
  });
}

function onTabKeydown(event: KeyboardEvent, index: number) {
  let next: number | null = null;
  if (event.key === 'ArrowRight') next = (index + 1) % TABS.length;
  else if (event.key === 'ArrowLeft') next = (index + TABS.length - 1) % TABS.length;
  else if (event.key === 'Home') next = 0;
  else if (event.key === 'End') next = TABS.length - 1;
  if (next === null) return;
  event.preventDefault();
  setTab(TABS[next].id);
  tabRefs.value[next]?.focus();
}

function onRemoveWindowKeydown(event: KeyboardEvent) {
  if (event.key === 'Escape' && !props.busyManage) removingModel.value = null;
}

watch(removingModel, async target => {
  if (target) {
    window.addEventListener('keydown', onRemoveWindowKeydown);
    await nextTick();
    removeDialogRef.value?.focus();
  } else {
    window.removeEventListener('keydown', onRemoveWindowKeydown);
  }
});

onUnmounted(() => {
  window.removeEventListener('keydown', onRemoveWindowKeydown);
});
</script>

<template>
  <section :class="['card p-5 md:p-5 space-y-4', { 'finder-workspace-card': activeTab === 'finder' }]" aria-label="变声音色与模型管理">
    <!-- 独立模型页顶部栏：左侧返回控制台 + 标题 + 当前角色徽章，右侧 3 分页切换 -->
    <div class="flex flex-wrap items-center gap-2.5 min-w-0 pb-3 border-b border-edge-soft">
      <div class="flex flex-wrap items-center gap-2 min-w-0">
        <button
          type="button"
          class="btn btn-outline btn-sm shrink-0"
          @click="emit('back')"
        >
          <svg class="w-3.5 h-3.5" aria-hidden="true" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" viewBox="0 0 24 24">
            <path d="m15 18-6-6 6-6"/>
          </svg>
          <span>返回控制台</span>
        </button>
        <h2 class="text-base md:text-lg font-extrabold text-ink shrink-0">变声音色与模型管理</h2>
      </div>

      <div class="model-tabs ml-auto" role="tablist" aria-label="变声音色功能分页">
        <button
          v-for="(tab, idx) in TABS"
          :id="`tab-models-${tab.id}`"
          :key="tab.id"
          :ref="el => setTabRef(idx, el)"
          type="button"
          role="tab"
          :tabindex="activeTab === tab.id ? 0 : -1"
          :aria-selected="activeTab === tab.id"
          :aria-controls="`panel-models-${tab.id}`"
          :class="['model-tab', { 'is-active': activeTab === tab.id }]"
          @click="setTab(tab.id)"
          @keydown="onTabKeydown($event, idx)"
        >
          <span>{{ tab.label }}</span>
          <span v-if="tab.id === 'import' && modelImportActive" class="model-tab-dot" aria-hidden="true"></span>
          <span v-else-if="tab.id === 'finder' && finderActive && activeTab !== 'finder'" class="model-tab-dot model-tab-dot-live dot-pulse" aria-hidden="true"></span>
        </button>
      </div>
    </div>

    <PendingResult :messages="systemUnknowns" :manual="false" :can-refresh="true" :reloading="reloading" :refresh-blocked="refreshBlocked" @refresh="emit('refreshStatus')" />
    <PendingResult :messages="unknowns" :manual="false" :can-refresh="true" :reloading="reloading" :refresh-blocked="refreshBlocked" @refresh="emit('refreshStatus')" />
    <PendingResult
      :messages="importUnknowns"
      :enabled="ackImportReady"
      :busy="busyImport"
      :manual="manualImportAck ?? true"
      :can-refresh="true"
      :reloading="reloading"
      :refresh-blocked="refreshBlocked"
      @refresh="emit('refreshStatus')"
      @acknowledge="emit('acknowledgeImport')"
    />

    <!-- 分页 1：角色切换（整页 1 / 2 / 3 列舒展网格） -->
    <div
      v-if="activeTab === 'switch'"
      id="panel-models-switch"
      role="tabpanel"
      aria-labelledby="tab-models-switch"
      class="space-y-3.5"
    >
      <AlertBanner :message="switchError" dismissible @dismiss="emit('dismissSwitchError')" />

      <div class="flex items-center gap-2 min-w-0">
        <div class="relative flex-1 max-w-md min-w-0">
          <label for="model-search" class="sr-only">搜索角色</label>
          <input
            id="model-search"
            v-model="searchQuery"
            type="search"
            class="field w-full px-3 py-2 text-xs pr-8"
            placeholder="搜索角色名、ID、标签或备注…"
            autocomplete="off"
          >
          <button
            v-if="searchQuery"
            type="button"
            class="absolute right-2 top-1/2 -translate-y-1/2 text-ink-3 hover:text-ink p-1"
            aria-label="清空搜索"
            @click="searchQuery = ''"
          >
            <svg class="w-3.5 h-3.5" aria-hidden="true" fill="none" stroke="currentColor" stroke-width="2" viewBox="0 0 24 24"><path d="M18 6 6 18"/><path d="m6 6 12 12"/></svg>
          </button>
        </div>
        <span class="text-micro font-mono text-ink-3 tabular-nums shrink-0 ml-auto">
          {{ searchQuery.trim() ? `${filteredModels.length}/${models.length}` : `${models.length} 个` }}
        </span>
        <button
          type="button"
          class="icon-button"
          aria-label="重载模型列表"
          title="重载模型注册表并刷新列表"
          :disabled="!ready || busyManage || modelImportActive || opsBlocked"
          @click="emit('reloadModels')"
        >
          <RefreshIcon :spinning="busyManage" />
        </button>
      </div>

      <div v-if="!models.length" class="rounded-xl border border-edge bg-surface px-4 py-8 text-center space-y-2">
        <p class="text-xs text-ink-3">暂无可用角色模型</p>
        <button type="button" class="btn btn-outline btn-sm" @click="setTab('import')">前往导入模型</button>
      </div>
      <div v-else-if="!filteredModels.length" class="rounded-xl border border-edge bg-surface px-4 py-7 text-center space-y-1.5">
        <p class="text-xs text-ink-3">未找到匹配「{{ searchQuery }}」的角色</p>
        <button type="button" class="link-muted text-xs" @click="searchQuery = ''">清空搜索条件</button>
      </div>
      <div v-else class="model-card-grid">
        <article
          v-for="item in filteredModels"
          :key="item.id"
          :data-model-id="item.id"
          :class="['model-card', { 'is-active': isModelCurrent(item), 'is-missing': !item.exists }]"
        >
          <div class="flex items-center gap-3.5 min-w-0">
            <ModelAvatar
              :model-id="item.id"
              :display-name="modelDisplayName(item)"
              :avatar-version="item.meta?.avatar_version"
              size="md"
              :active="isModelCurrent(item)"
            />
            <div class="min-w-0 flex-1">
              <div class="flex items-center gap-1.5 min-w-0">
                <h3 class="text-base md:text-lg font-extrabold tracking-tight text-ink truncate" :title="modelDisplayName(item)">{{ modelDisplayName(item) }}</h3>
                <span v-if="isModelCurrent(item)" class="chip chip-ok shrink-0">当前</span>
                <span v-if="!item.exists" class="chip chip-err shrink-0">缺失</span>
              </div>
              <p class="text-micro font-mono text-ink-3 truncate mt-0.5" translate="no">{{ item.id }}</p>
              <p v-if="item.meta?.note" class="text-xs text-ink-2 model-card-note mt-1.5" :title="item.meta.note">{{ item.meta.note }}</p>
            </div>
          </div>

          <div class="flex items-center gap-1.5 mt-auto pt-3">
            <div class="flex items-center gap-1.5 w-full pt-2.5 border-t border-edge-soft">
              <button
                type="button"
                class="btn btn-sm flex-1"
                :class="isModelCurrent(item) ? 'btn-outline' : 'btn-accent'"
                :aria-label="`切换模型 ${item.id}`"
                :disabled="!canSwitchTo(item)"
                @click="onSelectModel(item)"
              >
                {{ isModelCurrent(item) ? '当前使用中' : !item.exists ? '文件缺失' : '切换' }}
              </button>
              <button
                type="button"
                class="btn btn-outline btn-sm"
                :aria-label="`编辑 ${item.id} 资料`"
                :disabled="!ready || !modelsFresh || !item.exists || opsBlocked"
                @click="openEditor(item)"
              >
                编辑
              </button>
              <button
                type="button"
                class="btn btn-outline btn-sm"
                :aria-label="`删除 ${item.id}`"
                :title="removeBlockedReason(item) ?? '删除此空闲模型'"
                :disabled="!ready || !modelsFresh || removeBlockedReason(item) !== null || modelImportActive || busyManage || opsBlocked"
                @click="openRemoveConfirm(item)"
              >
                删除
              </button>
            </div>
          </div>
        </article>
      </div>
    </div>

    <!-- 分页 2：AI 找音色 -->
    <div
      v-else-if="activeTab === 'finder'"
      id="panel-models-finder"
      role="tabpanel"
      aria-labelledby="tab-models-finder"
      class="flex-1 min-h-0 flex flex-col"
    >
      <WeightFinderTab
        :models="models"
        :active-model-id="activeModelId"
        :model-import="modelImport"
        :model-import-active="modelImportActive"
        :file-conversion-active="fileConversionActive"
        :ready="ready"
        :can-switch="canSwitchAny"
        @use-model="id => emit('useModel', id)"
        @cancel-import="jobId => emit('cancelImport', jobId)"
        @reload-models="emit('reloadModels')"
        @go-calibrate="modelId => emit('goCalibrate', modelId)"
        @notify="message => emit('notify', message)"
      />
    </div>

    <!-- 分页 3：导入与管理 -->
    <div
      v-else-if="activeTab === 'import'"
      id="panel-models-import"
      role="tabpanel"
      aria-labelledby="tab-models-import"
    >
      <ModelImportTab
        :models="models"
        :active-model-id="activeModelId"
        :model-import="modelImport"
        :file-conversion-active="fileConversionActive"
        :busy-file-model-ids="busyFileModelIds"
        :ready="ready"
        :models-fresh="modelsFresh"
        :can-switch="canSwitchAny"
        :busy-import="busyImport"
        :busy-manage="busyManage"
        :import-blocked="importBlocked"
        :manage-blocked="opsBlocked"
        :error="importError"
        @submit-import="(payload, done) => emit('submitImport', payload, done)"
        @cancel-import="jobId => emit('cancelImport', jobId)"
        @use-model="id => { emit('useModel', id); setTab('switch'); }"
        @edit-model="openEditor"
        @request-remove="openRemoveConfirm"
        @go-switch="setTab('switch')"
        @back-console="emit('back')"
        @dismiss-error="emit('dismissImportError')"
      />
    </div>

    <!-- 分页 3：定制训练（纯前端隔离演示） -->
    <div
      v-else
      id="panel-models-training"
      role="tabpanel"
      aria-labelledby="tab-models-training"
    >
      <TrainingDemoTab @go-import="setTab('import')" />
    </div>

    <!-- 资料与头像编辑器（Teleport 至 body 顶层） -->
    <ModelMetaEditor
      v-if="editingModel"
      :model="editingModel"
      :busy="busyMeta"
      :reloading="reloading"
      :refresh-blocked="refreshBlocked"
      :error="metaError"
      :unknowns="unknowns"
      @close="editingModelId = null"
      @save-meta="(id, patch, done) => emit('saveMeta', id, patch, done)"
      @upload-avatar="(id, file, done) => emit('uploadAvatar', id, file, done)"
      @clear-avatar="(id, done) => emit('clearAvatar', id, done)"
      @refresh-status="emit('refreshStatus')"
      @dismiss-error="emit('dismissMetaError')"
    />

    <!-- 删除空闲模型二次确认弹窗（Teleport 至 body 顶层） -->
    <Teleport to="body">
      <div
        v-if="removingModel"
        class="modal-backdrop"
        @click.self="!busyManage && (removingModel = null)"
      >
        <div ref="removeDialogRef" tabindex="-1" class="modal-panel card p-5 space-y-4 outline-none" role="dialog" aria-modal="true" aria-label="确认删除空闲模型">
          <div class="space-y-1.5">
            <h3 class="text-base font-extrabold text-ink">确认删除空闲模型</h3>
            <p class="text-xs text-ink-2 leading-relaxed">
              将从设备模型列表中移除「{{ modelDisplayName(removingModel) }}」（<span class="font-mono">{{ removingModel.id }}</span>）。
              位于受管模型目录的资产文件会一并删除；指向外部自定义目录的模型仅摘除注册记录。
            </p>
          </div>
          <PendingResult :messages="unknowns" :manual="false" :can-refresh="true" :reloading="reloading" :refresh-blocked="refreshBlocked" @refresh="emit('refreshStatus')" />
          <AlertBanner :message="manageError" dismissible @dismiss="emit('dismissManageError')" />
          <div class="flex items-center justify-end gap-2">
            <button type="button" class="btn btn-outline btn-md" :disabled="busyManage" @click="removingModel = null">取消</button>
            <button type="button" class="btn btn-danger btn-md" :disabled="busyManage || opsBlocked" @click="confirmRemove">
              {{ busyManage ? '删除中…' : '确认删除' }}
            </button>
          </div>
        </div>
      </div>
    </Teleport>
  </section>
</template>
