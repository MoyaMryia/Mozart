<script setup lang="ts">
import { computed, nextTick, onUnmounted, ref, watch } from 'vue';
import type { ModelImportSubmitPayload } from '../api';
import { isModelImportStateActive, type ModelEntry, type ModelImportStatus, type VoiceHint } from '../contracts';
import {
  MODEL_AVATAR_ACCEPT,
  MODEL_AVATAR_MAX_LABEL,
  MODEL_DISPLAY_NAME_MAX_CHARS,
  MODEL_ID_MAX_LEN,
  MODEL_IMPORT_STAGE_LABELS,
  MODEL_IMPORT_UNAVAILABLE_MESSAGE,
  MODEL_INDEX_ACCEPT,
  MODEL_NOTE_MAX_CHARS,
  MODEL_PACKAGE_ACCEPT,
  MODEL_SOURCE_MAX_CHARS,
  MODEL_TAGS_MAX_COUNT,
  VOICE_HINT_OPTIONS,
  createLocalPreviewUrl,
  formatBytes,
  generateModelId,
  modelDisplayName,
  modelRemoveBlockedReason,
  parseTagList,
  resolveCurrentModelId,
  revokeLocalPreviewUrl,
  sanitizeImportError,
  stripModelExtension,
  validateAvatarFile,
  validateModelIdInput,
  validateModelPackageFile,
  validateTagsList,
} from '../models';
import AlertBanner from './AlertBanner.vue';
import ModelAvatar from './ModelAvatar.vue';
import ProgressBar from './ProgressBar.vue';

const props = defineProps<{
  models: ModelEntry[];
  activeModelId: string;
  modelImport: ModelImportStatus | null;
  fileConversionActive?: boolean;
  busyFileModelIds?: readonly string[];
  ready: boolean;
  modelsFresh: boolean;
  canSwitch: boolean;
  busyImport: boolean;
  busyManage: boolean;
  importBlocked: boolean;
  manageBlocked: boolean;
  error: string;
}>();

const emit = defineEmits<{
  submitImport: [payload: ModelImportSubmitPayload, done: (ok: boolean) => void];
  cancelImport: [jobId?: string];
  useModel: [id: string];
  editModel: [model: ModelEntry];
  requestRemove: [model: ModelEntry];
  goSwitch: [];
  backConsole: [];
  dismissError: [];
}>();

const packageFile = ref<File | null>(null);
const indexFile = ref<File | null>(null);
const avatarFile = ref<File | null>(null);
const avatarPreview = ref<string | null>(null);
const displayName = ref('');
const displayNameTouched = ref(false);
const modelId = ref('');
const modelIdTouched = ref(false);
const advancedOpen = ref(false);
const tagsInput = ref('');
const voiceHint = ref<VoiceHint | ''>('');
const source = ref('');
const note = ref('');
const dragging = ref(false);
const formError = ref('');
const confirmOpen = ref(false);

const indexInput = ref<HTMLInputElement | null>(null);
const avatarInput = ref<HTMLInputElement | null>(null);
const confirmDialogRef = ref<HTMLElement | null>(null);

const existingIds = computed(() => new Set(props.models.map(item => item.id)));
const isAvailable = computed(() => props.modelImport?.available !== false);
const isRunning = computed(() => isModelImportStateActive(props.modelImport?.state));
const showProgressCard = computed(() => !!props.modelImport && props.modelImport.state !== 'idle');
const stageLabel = computed(() => {
  const state = props.modelImport?.state;
  if (state === 'completed') return '导入完成，角色已载入列表';
  if (state === 'cancelling') return '正在取消导入，等待音频与语音服务恢复';
  if (state === 'cancelled') return '导入已取消，音频与语音服务已恢复';
  if (state === 'failed') return '导入未完成，音频与语音服务已按原状恢复';
  const stage = props.modelImport?.stage;
  if (stage && stage in MODEL_IMPORT_STAGE_LABELS) return MODEL_IMPORT_STAGE_LABELS[stage];
  return '正在准备导入任务';
});
// status.model_import.error 直接来自状态快照入口，在此单点清洗；props.error 已在 useConsole 入口清洗，不再二次清洗。
const sanitizedStatusError = computed(() => sanitizeImportError(props.modelImport?.error));
const completedModelEntry = computed(() => {
  const id = props.modelImport?.model_id;
  if (!id || props.modelImport?.state !== 'completed') return null;
  return props.models.find(item => item.id === id && item.exists) ?? null;
});

const parsedTags = computed(() => parseTagList(tagsInput.value));
const tagsValidation = computed(() => validateTagsList(parsedTags.value));
const modelIdValidation = computed(() => (packageFile.value || modelId.value.trim()) ? validateModelIdInput(modelId.value, existingIds.value) : '');
const maxUploadBytes = computed(() => props.modelImport?.max_upload_bytes ?? 0);
const packageSizeProblem = computed(() => {
  if (!packageFile.value || maxUploadBytes.value <= 0) return '';
  const total = packageFile.value.size + (indexFile.value?.size ?? 0) + (avatarFile.value?.size ?? 0);
  if (total > maxUploadBytes.value) {
    return `导入文件合计 ${formatBytes(total)}，超过单次导入上限 ${formatBytes(maxUploadBytes.value)}`;
  }
  return '';
});

const uploadDisabled = computed(() => !props.ready || !isAvailable.value || isRunning.value || props.busyImport || props.importBlocked || Boolean(props.fileConversionActive));
const canSubmit = computed(() =>
  !uploadDisabled.value
  && !!packageFile.value
  && !packageSizeProblem.value
  && !modelIdValidation.value
  && !tagsValidation.value,
);
const canCancelRunning = computed(() =>
  props.modelImport?.state === 'running'
  && !props.busyImport
  && props.ready
  && (!props.importBlocked || Boolean(props.modelImport.job_id)),
);

function revokeAvatarPreview() {
  revokeLocalPreviewUrl(avatarPreview.value);
  avatarPreview.value = null;
}

function onConfirmWindowKeydown(event: KeyboardEvent) {
  if (event.key === 'Escape') confirmOpen.value = false;
}

watch(confirmOpen, async open => {
  if (open) {
    window.addEventListener('keydown', onConfirmWindowKeydown);
    await nextTick();
    confirmDialogRef.value?.focus();
  } else {
    window.removeEventListener('keydown', onConfirmWindowKeydown);
  }
});

watch(() => props.fileConversionActive, active => {
  if (active) confirmOpen.value = false;
});

onUnmounted(() => {
  window.removeEventListener('keydown', onConfirmWindowKeydown);
  revokeAvatarPreview();
});

// 模型清单变化且用户未手改标识时，若自动生成的标识恰好撞名则自动避让。
watch(existingIds, ids => {
  if (packageFile.value && !modelIdTouched.value && ids.has(modelId.value)) {
    modelId.value = generateModelId(packageFile.value.name, ids);
  }
});

function acceptPackageFile(chosen: File) {
  formError.value = '';
  const problem = validateModelPackageFile(chosen);
  if (problem) {
    formError.value = problem;
    return;
  }
  packageFile.value = chosen;
  if (!displayNameTouched.value) {
    displayName.value = stripModelExtension(chosen.name).slice(0, MODEL_DISPLAY_NAME_MAX_CHARS);
  }
  if (!modelIdTouched.value) {
    modelId.value = generateModelId(chosen.name, existingIds.value);
  }
}

function onPickPackage(event: Event) {
  dragging.value = false;
  const input = event.target as HTMLInputElement;
  const chosen = input.files?.[0];
  input.value = '';
  if (chosen) acceptPackageFile(chosen);
}

function onDragEnter() {
  if (!uploadDisabled.value) dragging.value = true;
}

function onDragLeave(event: DragEvent) {
  const current = event.currentTarget as HTMLElement | null;
  if (!current || !current.contains(event.relatedTarget as Node | null)) dragging.value = false;
}

function onDrop(event: DragEvent) {
  dragging.value = false;
  if (uploadDisabled.value) {
    event.preventDefault();
    return;
  }
  const chosen = event.dataTransfer?.files?.[0];
  if (chosen) {
    event.preventDefault();
    acceptPackageFile(chosen);
  }
}

function onPickIndex(event: Event) {
  formError.value = '';
  const input = event.target as HTMLInputElement;
  const chosen = input.files?.[0];
  input.value = '';
  if (!chosen) return;
  if (!/\.index$/i.test(chosen.name)) {
    formError.value = '索引文件扩展名必须为 .index';
    return;
  }
  indexFile.value = chosen;
}

function onPickAvatar(event: Event) {
  formError.value = '';
  const input = event.target as HTMLInputElement;
  const chosen = input.files?.[0];
  input.value = '';
  if (!chosen) return;
  const problem = validateAvatarFile(chosen);
  if (problem) {
    formError.value = problem;
    return;
  }
  revokeAvatarPreview();
  avatarFile.value = chosen;
  avatarPreview.value = createLocalPreviewUrl(chosen);
}

function clearAvatarSelection() {
  revokeAvatarPreview();
  avatarFile.value = null;
}

function regenerateModelId() {
  if (!packageFile.value) return;
  modelIdTouched.value = false;
  modelId.value = generateModelId(packageFile.value.name, existingIds.value);
}

function resetForm() {
  packageFile.value = null;
  indexFile.value = null;
  clearAvatarSelection();
  displayName.value = '';
  displayNameTouched.value = false;
  modelId.value = '';
  modelIdTouched.value = false;
  tagsInput.value = '';
  voiceHint.value = '';
  source.value = '';
  note.value = '';
  formError.value = '';
}

function openConfirm() {
  formError.value = '';
  if (!canSubmit.value) return;
  confirmOpen.value = true;
}

function confirmAndSubmit() {
  if (!packageFile.value) return;
  const payload: ModelImportSubmitPayload = {
    file: packageFile.value,
    index: indexFile.value,
    avatar: avatarFile.value,
    model_id: modelId.value.trim(),
    display_name: displayName.value.trim() || undefined,
    tags: parsedTags.value.length ? parsedTags.value : undefined,
    note: note.value.trim() || undefined,
    voice_hint: voiceHint.value || undefined,
    source: source.value.trim() || undefined,
    confirm_stop_services: true,
  };
  confirmOpen.value = false;
  emit('submitImport', payload, ok => {
    if (ok) resetForm();
  });
}

const currentModelId = computed(() => resolveCurrentModelId(props.models, props.activeModelId));
function isModelActive(item: ModelEntry) {
  return item.id === currentModelId.value;
}
function removeBlockedReason(item: ModelEntry) {
  return modelRemoveBlockedReason(item, currentModelId.value, props.busyFileModelIds ?? []);
}
</script>

<template>
  <div class="model-import-layout">
    <div class="space-y-4 min-w-0">
    <AlertBanner v-if="modelImport && !modelImport.available" tone="warn" :message="MODEL_IMPORT_UNAVAILABLE_MESSAGE" />
    <AlertBanner v-if="fileConversionActive" tone="warn" message="当前有文件转换任务正在运行，完成后才可暂停服务并导入模型。" />
    <AlertBanner :message="error" dismissible @dismiss="emit('dismissError')" />
    <AlertBanner :message="formError" dismissible @dismiss="formError = ''" />

    <!-- 导入任务进度与结果卡 -->
    <div v-if="showProgressCard && modelImport" class="model-import-status p-3.5 rounded-xl bg-subtle space-y-2.5">
      <div class="flex items-center justify-between gap-2 min-w-0">
        <div class="min-w-0">
          <div class="flex items-center gap-2 min-w-0">
            <span class="text-sm font-extrabold text-ink truncate">{{ modelImport.display_name || modelImport.model_id || '新角色' }}</span>
          </div>
          <p class="text-xs text-ink-2 mt-0.5">{{ stageLabel }}</p>
        </div>
        <span class="text-xs font-mono font-bold text-ink-2 tabular-nums shrink-0">{{ modelImport.percent }}%</span>
      </div>

      <ProgressBar
        size="md"
        :value="modelImport.percent"
        :indeterminate="modelImport.state === 'cancelling'"
        label="模型导入进度"
      />

      <AlertBanner v-if="modelImport.state === 'failed' && sanitizedStatusError" :message="sanitizedStatusError" />

      <div class="flex flex-wrap items-center gap-2 pt-0.5">
        <button
          v-if="modelImport.state === 'running'"
          type="button"
          class="btn btn-outline btn-sm"
          :disabled="!canCancelRunning"
          @click="emit('cancelImport', modelImport.job_id ?? undefined)"
        >
          取消导入
        </button>
        <template v-if="modelImport.state === 'completed'">
          <button
            v-if="completedModelEntry && !isModelActive(completedModelEntry)"
            type="button"
            class="btn btn-accent btn-sm"
            :disabled="!canSwitch"
            @click="emit('useModel', completedModelEntry.id)"
          >
            立即使用该角色
          </button>
          <button type="button" class="btn btn-outline btn-sm" @click="emit('goSwitch')">查看角色列表</button>
          <button type="button" class="btn btn-outline btn-sm" @click="emit('backConsole')">返回控制台</button>
        </template>
      </div>
    </div>

    <!-- 本地模型导入表单 -->
    <form class="space-y-3.5" @submit.prevent="openConfirm">
      <label
        class="dropzone relative py-6 px-4 flex flex-col items-center justify-center cursor-pointer"
        :class="{ 'opacity-50 cursor-not-allowed': uploadDisabled, 'is-dragging': dragging }"
        @dragenter.prevent="onDragEnter"
        @dragover.prevent="onDragEnter"
        @dragleave="onDragLeave"
        @drop="onDrop"
      >
        <input
          type="file"
          :accept="MODEL_PACKAGE_ACCEPT"
          aria-label="主模型文件"
          class="absolute inset-0 w-full h-full opacity-0"
          :class="uploadDisabled ? 'cursor-not-allowed' : 'cursor-pointer'"
          :disabled="uploadDisabled"
          @change="onPickPackage"
        >
        <svg class="dropzone-icon w-7 h-7 text-ink-3 mb-1.5" aria-hidden="true" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" viewBox="0 0 24 24">
          <path d="M21 15v4a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2v-4"/>
          <polyline points="17 8 12 3 7 8"/>
          <line x1="12" x2="12" y1="3" y2="15"/>
        </svg>
        <span class="block text-xs font-bold text-ink text-center">点击或拖拽 .pth 权重或 .zip 模型包</span>
        <span class="block text-tiny text-ink-3 mt-1 max-w-full truncate">
          <template v-if="packageFile">{{ packageFile.name }}（{{ formatBytes(packageFile.size) }}）</template>
          <template v-else>导入后自动完成本机实时与离线文件适配{{ maxUploadBytes > 0 ? ` · 上限 ${formatBytes(maxUploadBytes)}` : '' }}</template>
        </span>
      </label>
      <p v-if="packageSizeProblem" class="text-micro state-err">{{ packageSizeProblem }}</p>

      <!-- 可选附件：索引文件 + 角色头像 -->
      <div class="grid grid-cols-1 sm:grid-cols-2 gap-3">
        <div class="p-3 rounded-xl bg-subtle space-y-1.5">
          <div class="flex items-center justify-between gap-2">
            <span class="text-xs font-bold text-ink">可选索引文件（.index）</span>
            <button v-if="indexFile" type="button" class="link-muted text-micro" :disabled="uploadDisabled" @click="indexFile = null">清除</button>
          </div>
          <p class="text-micro text-ink-3 truncate">{{ indexFile ? `${indexFile.name}（${formatBytes(indexFile.size)}）` : '压缩包内含 .index 时无需另选' }}</p>
          <input ref="indexInput" type="file" :accept="MODEL_INDEX_ACCEPT" aria-label="可选索引文件" class="sr-only" :disabled="uploadDisabled" @change="onPickIndex">
          <button type="button" class="btn btn-outline btn-sm" :disabled="uploadDisabled" @click="indexInput?.click()">
            {{ indexFile ? '更换 .index' : '选择 .index' }}
          </button>
        </div>

        <div class="p-3 rounded-xl bg-subtle flex items-center gap-3">
          <ModelAvatar
            :model-id="modelId || 'new'"
            :display-name="displayName || modelId || '新角色'"
            :preview-url="avatarPreview"
            size="md"
          />
          <div class="min-w-0 flex-1 space-y-1">
            <div class="flex items-center justify-between gap-2">
              <span class="text-xs font-bold text-ink">可选角色头像</span>
              <button v-if="avatarFile" type="button" class="link-muted text-micro" :disabled="uploadDisabled" @click="clearAvatarSelection">清除</button>
            </div>
            <p class="text-micro text-ink-3 truncate">{{ avatarFile ? avatarFile.name : `PNG / JPEG / WebP，≤ ${MODEL_AVATAR_MAX_LABEL}` }}</p>
            <input ref="avatarInput" type="file" :accept="MODEL_AVATAR_ACCEPT" aria-label="导入角色头像" class="sr-only" :disabled="uploadDisabled" @change="onPickAvatar">
            <button type="button" class="btn btn-outline btn-sm" :disabled="uploadDisabled" @click="avatarInput?.click()">
              {{ avatarFile ? '更换图片' : '选择图片' }}
            </button>
          </div>
        </div>
      </div>

      <!-- 基础资料 -->
      <div class="grid grid-cols-1 sm:grid-cols-2 gap-3">
        <div>
          <label for="import-display-name" class="form-label mb-1">展示名</label>
          <input
            id="import-display-name"
            v-model="displayName"
            type="text"
            :maxlength="MODEL_DISPLAY_NAME_MAX_CHARS"
            class="field w-full px-3 py-2 text-xs"
            placeholder="选文件后自动预填，可填写中文名"
            :disabled="uploadDisabled"
            @input="displayNameTouched = true"
          >
        </div>
        <div>
          <label for="import-voice-hint" class="form-label mb-1">音域提示</label>
          <select id="import-voice-hint" v-model="voiceHint" aria-describedby="import-voice-hint-help" class="field w-full px-3 py-2 text-xs" :disabled="uploadDisabled">
            <option value="">未标注</option>
            <option v-for="opt in VOICE_HINT_OPTIONS" :key="opt.value" :value="opt.value">{{ opt.label }}</option>
          </select>
          <p id="import-voice-hint-help" class="text-micro text-ink-3 mt-1">选择声线后将自动配置 Sculptor 自动塑形与试音校准参数</p>
        </div>
      </div>

      <div class="grid grid-cols-1 sm:grid-cols-2 gap-3">
        <div>
          <div class="flex items-center justify-between gap-2 mb-1">
            <label for="import-tags" class="form-label">标签（逗号分隔）</label>
            <span class="text-micro font-mono text-ink-3 tabular-nums">{{ parsedTags.length }}/{{ MODEL_TAGS_MAX_COUNT }}</span>
          </div>
          <input
            id="import-tags"
            v-model="tagsInput"
            type="text"
            class="field w-full px-3 py-2 text-xs"
            placeholder="例如：动漫，清亮，自用"
            :disabled="uploadDisabled"
          >
          <div v-if="parsedTags.length" class="flex flex-wrap gap-1 mt-1.5">
            <span v-for="tag in parsedTags" :key="tag" class="chip chip-muted">{{ tag }}</span>
          </div>
          <p v-if="tagsValidation" class="text-micro state-err mt-1">{{ tagsValidation }}</p>
        </div>
        <div>
          <label for="import-source" class="form-label mb-1">来源标注</label>
          <input
            id="import-source"
            v-model="source"
            type="text"
            :maxlength="MODEL_SOURCE_MAX_CHARS"
            class="field w-full px-3 py-2 text-xs"
            placeholder="例如：自备素材导入"
            :disabled="uploadDisabled"
          >
        </div>
      </div>

      <div>
        <label for="import-note" class="form-label mb-1">备注</label>
        <textarea
          id="import-note"
          v-model="note"
          rows="2"
          :maxlength="MODEL_NOTE_MAX_CHARS"
          class="field w-full px-3 py-2 text-xs resize-y"
          placeholder="记录角色音色特点或适用场景"
          :disabled="uploadDisabled"
        />
      </div>

      <!-- 折叠高级选项：模型标识（自动生成） -->
      <div class="rounded-xl bg-subtle">
        <button
          type="button"
          class="w-full flex items-center justify-between gap-2 px-3 py-2.5 text-left text-xs font-bold text-ink-2"
          :aria-expanded="advancedOpen"
          @click="advancedOpen = !advancedOpen"
        >
          <span class="truncate">模型标识（自动生成）<template v-if="modelId">：<span class="font-mono text-ink">{{ modelId }}</span></template></span>
          <span class="text-micro text-ink-3 shrink-0">{{ advancedOpen ? '收起' : '修改标识' }}</span>
        </button>
        <div v-if="advancedOpen" class="px-3 pb-3 pt-1 border-t border-edge-soft space-y-2">
          <label for="import-model-id" class="form-label">自定义模型标识（仅小写英文字母、数字和连字符）</label>
          <div class="flex items-center gap-2">
            <input
              id="import-model-id"
              v-model="modelId"
              type="text"
              :maxlength="MODEL_ID_MAX_LEN"
              class="field flex-1 min-w-0 px-3 py-2 text-xs font-mono"
              placeholder="例如：frieren-40k"
              :disabled="uploadDisabled"
              @input="modelIdTouched = true"
            >
            <button type="button" class="btn btn-outline btn-sm shrink-0" :disabled="uploadDisabled || !packageFile" @click="regenerateModelId">重新生成</button>
          </div>
          <p v-if="modelIdValidation" class="text-micro state-err">{{ modelIdValidation }}</p>
        </div>
      </div>

      <div class="flex flex-wrap items-center justify-between gap-2 pt-1">
        <p class="text-micro text-ink-3">提交前会再次确认暂停实时语音与变声服务，完成后自动恢复。</p>
        <button type="submit" class="btn btn-accent btn-md" :disabled="!canSubmit">
          {{ busyImport ? '提交中…' : '开始导入' }}
        </button>
      </div>
    </form>
    </div>

    <!-- 已登记模型管理列表（宽屏右侧独立栏，窄屏自动堆叠） -->
    <div class="model-import-manage space-y-2.5 min-w-0">
      <div class="flex items-center justify-between gap-2">
        <h3 class="text-xs font-extrabold tracking-wider text-ink uppercase section-title">已登记角色管理</h3>
        <span class="text-micro font-mono text-ink-3 tabular-nums">{{ models.length }} 项</span>
      </div>
      <ul class="bg-surface border border-edge rounded-xl overflow-hidden divide-y divide-[color:var(--edge-soft)] max-h-[34rem] overflow-y-auto list-none">
        <li v-if="!models.length" class="px-3 py-5 text-center text-xs text-ink-3">暂无已登记角色</li>
        <li v-for="item in models" :key="item.id" class="px-3 py-2.5 flex items-center gap-2.5">
          <ModelAvatar :model-id="item.id" :display-name="modelDisplayName(item)" :avatar-version="item.meta?.avatar_version" size="sm" :active="isModelActive(item)" />
          <div class="min-w-0 flex-1">
            <div class="flex items-center gap-1.5 min-w-0">
              <span class="text-xs font-bold text-ink truncate">{{ modelDisplayName(item) }}</span>
              <span v-if="isModelActive(item)" class="chip chip-ok shrink-0">使用中</span>
              <span v-if="!item.exists" class="chip chip-err shrink-0">缺失</span>
            </div>
            <div class="text-micro font-mono text-ink-3 truncate">{{ item.id }}</div>
          </div>
          <div class="flex items-center gap-1.5 shrink-0">
            <button
              type="button"
              class="btn btn-outline btn-sm"
              :disabled="!ready || !modelsFresh || !item.exists || manageBlocked"
              @click="emit('editModel', item)"
            >
              编辑
            </button>
            <button
              type="button"
              class="btn btn-outline btn-sm"
              :title="removeBlockedReason(item) ?? '删除此空闲模型'"
              :disabled="!ready || !modelsFresh || removeBlockedReason(item) !== null || isRunning || busyManage || manageBlocked"
              @click="emit('requestRemove', item)"
            >
              删除
            </button>
          </div>
        </li>
      </ul>
    </div>

    <!-- 显式停服确认弹窗（挂载至 body 顶层，避免受工作区 mask-image 层叠上下文裁切） -->
    <Teleport to="body">
      <div v-if="confirmOpen" class="modal-backdrop" @click.self="confirmOpen = false">
        <div ref="confirmDialogRef" tabindex="-1" class="modal-panel card p-5 space-y-4 outline-none" role="dialog" aria-modal="true" aria-label="确认暂停服务并开始导入">
          <div class="space-y-1.5">
            <h3 class="text-base font-extrabold text-ink">确认暂停服务并开始导入</h3>
            <p class="text-xs text-ink-2 leading-relaxed">
              导入并适配本机需要暂停实时音频、变声与语音服务数分钟，完成后自动恢复。
            </p>
          </div>
          <dl class="rounded-xl bg-subtle p-3 text-xs space-y-1.5">
            <div class="flex justify-between gap-2">
              <dt class="text-ink-3 shrink-0">模型文件</dt>
              <dd class="font-mono text-ink truncate">{{ packageFile?.name }}</dd>
            </div>
            <div class="flex justify-between gap-2">
              <dt class="text-ink-3 shrink-0">展示名称</dt>
              <dd class="font-bold text-ink truncate">{{ displayName.trim() || modelId }}</dd>
            </div>
            <div class="flex justify-between gap-2">
              <dt class="text-ink-3 shrink-0">模型标识</dt>
              <dd class="font-mono text-ink truncate">{{ modelId }}</dd>
            </div>
          </dl>
          <div class="flex items-center justify-end gap-2">
            <button type="button" class="btn btn-outline btn-md" @click="confirmOpen = false">取消</button>
            <button type="button" class="btn btn-accent btn-md" :disabled="uploadDisabled" @click="confirmAndSubmit">确认停服并开始导入</button>
          </div>
        </div>
      </div>
    </Teleport>
  </div>
</template>
