<script setup lang="ts">
import { computed, nextTick, onMounted, onUnmounted, ref, watch } from 'vue';
import { ApiError, client, type ModelMetaPatch } from '../api';
import type { ModelEntry, ModelMetaInfo, VoiceHint } from '../contracts';
import { formatApiError } from '../messages';
import {
  MODEL_AVATAR_ACCEPT,
  MODEL_AVATAR_MAX_LABEL,
  MODEL_DISPLAY_NAME_MAX_CHARS,
  MODEL_NOTE_MAX_CHARS,
  MODEL_SOURCE_MAX_CHARS,
  MODEL_TAGS_MAX_COUNT,
  VOICE_HINT_OPTIONS,
  createLocalPreviewUrl,
  parseTagList,
  revokeLocalPreviewUrl,
  validateAvatarFile,
  validateTagsList,
} from '../models';
import AlertBanner from './AlertBanner.vue';
import ModelAvatar from './ModelAvatar.vue';
import PendingResult from './PendingResult.vue';

const props = defineProps<{
  model: ModelEntry;
  busy: boolean;
  reloading?: boolean;
  refreshBlocked?: boolean;
  error?: string;
  unknowns: string[];
}>();

const emit = defineEmits<{
  close: [];
  saveMeta: [id: string, patch: ModelMetaPatch, done: (ok: boolean) => void];
  uploadAvatar: [id: string, file: File, done: (ok: boolean) => void];
  clearAvatar: [id: string, done: (ok: boolean) => void];
  refreshStatus: [];
  dismissError: [];
}>();

const loading = ref(false);
const loadError = ref('');
const localError = ref('');
const userEdited = ref(false);
const avatarFile = ref<File | null>(null);
const previewUrl = ref<string | null>(null);
const serverAvatarVersion = ref<string | null>(props.model.meta?.avatar_version ?? null);
const avatarInput = ref<HTMLInputElement | null>(null);
const dialogRef = ref<HTMLElement | null>(null);

interface Snapshot {
  displayName: string;
  tags: string[];
  note: string;
  voiceHint: VoiceHint | '';
  source: string;
}

function snapshotFromEntry(entry: ModelEntry): Snapshot {
  return {
    displayName: entry.meta?.display_name === entry.id ? '' : (entry.meta?.display_name ?? ''),
    tags: [...(entry.meta?.tags ?? [])],
    note: entry.meta?.note ?? '',
    voiceHint: entry.meta?.voice_hint ?? '',
    source: entry.meta?.source ?? '',
  };
}

function snapshotFromInfo(info: ModelMetaInfo): Snapshot {
  return {
    displayName: info.display_name ?? '',
    tags: [...info.tags],
    note: info.note ?? '',
    voiceHint: info.voice_hint ?? '',
    source: info.source ?? '',
  };
}

const initial = ref<Snapshot>(snapshotFromEntry(props.model));
const displayName = ref(initial.value.displayName);
const tagsInput = ref(initial.value.tags.join('，'));
const note = ref(initial.value.note);
const voiceHint = ref<VoiceHint | ''>(initial.value.voiceHint);
const source = ref(initial.value.source);

const parsedTags = computed(() => parseTagList(tagsInput.value));
const tagsValidation = computed(() => validateTagsList(parsedTags.value));
const previewDisplayName = computed(() => displayName.value.trim() || props.model.id);
const writeBlocked = computed(() => props.busy || props.unknowns.length > 0);

function revokePreview() {
  revokeLocalPreviewUrl(previewUrl.value);
  previewUrl.value = null;
}

function applySnapshot(next: Snapshot) {
  initial.value = next;
  if (!userEdited.value) {
    displayName.value = next.displayName;
    tagsInput.value = next.tags.join('，');
    note.value = next.note;
    voiceHint.value = next.voiceHint;
    source.value = next.source;
  }
}

const fetchController = new AbortController();
let initialFetchCancelled = false;
function cancelInitialFetch() {
  initialFetchCancelled = true;
  fetchController.abort();
}

function onWindowKeydown(event: KeyboardEvent) {
  if (event.key === 'Escape' && !props.busy) emit('close');
}

onMounted(async () => {
  window.addEventListener('keydown', onWindowKeydown);
  await nextTick();
  dialogRef.value?.focus();
  loading.value = true;
  loadError.value = '';
  try {
    const data = await client.modelMeta(props.model.id, fetchController.signal);
    if (initialFetchCancelled || fetchController.signal.aborted) return;
    serverAvatarVersion.value = data.meta.avatar?.sha256 ?? null;
    applySnapshot(snapshotFromInfo(data.meta));
  } catch (error) {
    if (initialFetchCancelled || fetchController.signal.aborted) return;
    if (error instanceof ApiError) loadError.value = formatApiError(error);
    else throw error;
  } finally {
    loading.value = false;
  }
});

watch(() => props.model.meta?.avatar_version, next => {
  serverAvatarVersion.value = next ?? null;
});

onUnmounted(() => {
  window.removeEventListener('keydown', onWindowKeydown);
  cancelInitialFetch();
  revokePreview();
});

function markEdited() {
  userEdited.value = true;
  localError.value = '';
}

function onPickAvatar(event: Event) {
  localError.value = '';
  const input = event.target as HTMLInputElement;
  const chosen = input.files?.[0];
  input.value = '';
  if (!chosen) return;
  const problem = validateAvatarFile(chosen);
  if (problem) {
    localError.value = problem;
    return;
  }
  revokePreview();
  avatarFile.value = chosen;
  previewUrl.value = createLocalPreviewUrl(chosen);
}

function removePickedAvatar() {
  revokePreview();
  avatarFile.value = null;
  localError.value = '';
}

function buildMetaPatch(): ModelMetaPatch | null {
  const patch: ModelMetaPatch = {};
  const nextName = displayName.value.trim();
  if (nextName !== initial.value.displayName.trim()) {
    patch.display_name = nextName || null;
  }
  if (JSON.stringify(parsedTags.value) !== JSON.stringify(initial.value.tags)) {
    patch.tags = parsedTags.value;
  }
  const nextNote = note.value.trim();
  if (nextNote !== initial.value.note.trim()) {
    patch.note = nextNote || null;
  }
  if (voiceHint.value !== initial.value.voiceHint) {
    patch.voice_hint = voiceHint.value || null;
  }
  const nextSource = source.value.trim();
  if (nextSource !== initial.value.source.trim()) {
    patch.source = nextSource || null;
  }
  return Object.keys(patch).length ? patch : null;
}

function onClearServerAvatar() {
  if (avatarFile.value) {
    removePickedAvatar();
    return;
  }
  if (!serverAvatarVersion.value || writeBlocked.value) return;
  cancelInitialFetch();
  localError.value = '';
  emit('clearAvatar', props.model.id, ok => {
    if (ok) serverAvatarVersion.value = null;
  });
}

function onSubmit() {
  if (writeBlocked.value) return;
  localError.value = '';
  if (tagsValidation.value) {
    localError.value = tagsValidation.value;
    return;
  }
  const patch = buildMetaPatch();
  const pendingAvatar = avatarFile.value;
  if (!patch && !pendingAvatar) {
    emit('close');
    return;
  }
  cancelInitialFetch();
  const finishAvatar = () => {
    if (!pendingAvatar) {
      emit('close');
      return;
    }
    emit('uploadAvatar', props.model.id, pendingAvatar, ok => {
      if (ok) {
        removePickedAvatar();
        emit('close');
      }
    });
  };
  if (patch) {
    emit('saveMeta', props.model.id, patch, ok => {
      if (ok) {
        initial.value = {
          displayName: displayName.value.trim(),
          tags: [...parsedTags.value],
          note: note.value.trim(),
          voiceHint: voiceHint.value,
          source: source.value.trim(),
        };
        finishAvatar();
      }
    });
  } else {
    finishAvatar();
  }
}
</script>

<template>
  <Teleport to="body">
    <div class="modal-backdrop" @click.self="!busy && emit('close')">
      <div ref="dialogRef" tabindex="-1" class="modal-panel card p-5 space-y-4 outline-none" role="dialog" aria-modal="true" aria-label="编辑角色资料">
      <div class="flex items-start justify-between gap-3">
        <div class="min-w-0">
          <h3 class="text-base font-extrabold text-ink truncate">编辑角色资料</h3>
          <p class="text-micro font-mono text-ink-3 truncate mt-0.5">{{ model.id }} · 修改资料与头像不中断实时变声</p>
        </div>
        <button type="button" class="icon-button" aria-label="关闭编辑框" :disabled="busy" @click="emit('close')">
          <svg class="w-4 h-4" aria-hidden="true" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" viewBox="0 0 24 24"><path d="M18 6 6 18"/><path d="m6 6 12 12"/></svg>
        </button>
      </div>

      <PendingResult :messages="unknowns" :manual="false" :can-refresh="true" :reloading="reloading" :refresh-blocked="refreshBlocked" @refresh="emit('refreshStatus')" />
      <AlertBanner :message="error" dismissible @dismiss="emit('dismissError')" />
      <AlertBanner :message="loadError" tone="warn" dismissible @dismiss="loadError = ''" />
      <AlertBanner :message="localError" dismissible @dismiss="localError = ''" />

      <form class="space-y-3.5" @submit.prevent="onSubmit">
        <div class="flex items-center gap-3.5 p-3 rounded-xl bg-subtle/60 border border-edge">
          <ModelAvatar
            :model-id="model.id"
            :display-name="previewDisplayName"
            :avatar-version="serverAvatarVersion"
            :preview-url="previewUrl"
            size="lg"
          />
          <div class="min-w-0 flex-1 space-y-1.5">
            <div class="text-xs font-bold text-ink">角色头像</div>
            <p class="text-micro text-ink-3">支持 PNG、JPEG、WebP，单张不超过 {{ MODEL_AVATAR_MAX_LABEL }}</p>
            <div class="flex flex-wrap items-center gap-2 pt-0.5">
              <input
                ref="avatarInput"
                type="file"
                :accept="MODEL_AVATAR_ACCEPT"
                aria-label="上传角色头像"
                class="sr-only"
                :disabled="writeBlocked"
                @change="onPickAvatar"
              >
              <button type="button" class="btn btn-outline btn-sm" :disabled="writeBlocked" @click="avatarInput?.click()">
                {{ avatarFile ? '重选图片' : serverAvatarVersion ? '更换头像' : '上传头像' }}
              </button>
              <button
                v-if="avatarFile || serverAvatarVersion"
                type="button"
                class="btn btn-outline btn-sm"
                :disabled="writeBlocked"
                @click="onClearServerAvatar"
              >
                {{ avatarFile ? '撤回所选' : '清除头像' }}
              </button>
            </div>
          </div>
        </div>

        <div class="grid grid-cols-1 sm:grid-cols-2 gap-3">
          <div>
            <label for="meta-display-name" class="form-label mb-1">展示名</label>
            <input
              id="meta-display-name"
              v-model="displayName"
              type="text"
              :maxlength="MODEL_DISPLAY_NAME_MAX_CHARS"
              class="field w-full px-3 py-2 text-xs"
              placeholder="留空则显示模型 ID"
              :disabled="writeBlocked"
              @input="markEdited"
            >
          </div>
          <div>
            <label for="meta-voice-hint" class="form-label mb-1">音域提示</label>
            <select
              id="meta-voice-hint"
              v-model="voiceHint"
              class="field w-full px-3 py-2 text-xs"
              :disabled="writeBlocked"
              @change="markEdited"
            >
              <option value="">未标注</option>
              <option v-for="opt in VOICE_HINT_OPTIONS" :key="opt.value" :value="opt.value">{{ opt.label }}</option>
            </select>
          </div>
        </div>

        <div>
          <div class="flex items-center justify-between gap-2 mb-1">
            <label for="meta-tags" class="form-label">标签（逗号分隔）</label>
            <span class="text-micro font-mono text-ink-3 tabular-nums">{{ parsedTags.length }}/{{ MODEL_TAGS_MAX_COUNT }}</span>
          </div>
          <input
            id="meta-tags"
            v-model="tagsInput"
            type="text"
            class="field w-full px-3 py-2 text-xs"
            placeholder="例如：动漫，48k，清亮"
            :disabled="writeBlocked"
            @input="markEdited"
          >
          <div v-if="parsedTags.length" class="flex flex-wrap gap-1.5 mt-1.5">
            <span v-for="tag in parsedTags" :key="tag" class="chip chip-muted">{{ tag }}</span>
          </div>
          <p v-if="tagsValidation" class="text-micro state-err mt-1">{{ tagsValidation }}</p>
        </div>

        <div>
          <label for="meta-source" class="form-label mb-1">来源标注</label>
          <input
            id="meta-source"
            v-model="source"
            type="text"
            :maxlength="MODEL_SOURCE_MAX_CHARS"
            class="field w-full px-3 py-2 text-xs"
            placeholder="例如：自备素材导入"
            :disabled="writeBlocked"
            @input="markEdited"
          >
        </div>

        <div>
          <label for="meta-note" class="form-label mb-1">备注</label>
          <textarea
            id="meta-note"
            v-model="note"
            rows="2"
            :maxlength="MODEL_NOTE_MAX_CHARS"
            class="field w-full px-3 py-2 text-xs resize-y"
            placeholder="简短说明适用声线或音高建议"
            :disabled="writeBlocked"
            @input="markEdited"
          />
        </div>

        <div class="flex items-center justify-end gap-2 pt-1">
          <span v-if="loading" class="text-micro text-ink-3 mr-auto">正在读取最新资料…</span>
          <button type="button" class="btn btn-outline btn-md" :disabled="busy" @click="emit('close')">取消</button>
          <button type="submit" class="btn btn-accent btn-md" :disabled="writeBlocked || !!tagsValidation">
            {{ busy ? '保存中…' : '保存资料' }}
          </button>
        </div>
      </form>
      </div>
    </div>
  </Teleport>
</template>
