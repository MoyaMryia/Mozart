<script setup lang="ts">
import { ref, watch } from 'vue';
import ProgressBar from './ProgressBar.vue';

export interface ToastItem {
  id: string;
  tone: 'error' | 'warn' | 'info' | 'progress';
  message: string;
  dismissible?: boolean;
  /** 仅用于瞬态自动消隐提示（ms），展示 M3 倒计时进度条并在悬停/聚焦时暂停。 */
  durationMs?: number;
  /** 仅用于过程性提示：传入 0-100 显示确定进度条，省略则显示不确定流动条。 */
  progress?: number;
  actionLabel?: string;
}

const props = defineProps<{ items: ToastItem[] }>();
const emit = defineEmits<{
  dismiss: [id: string];
  action: [id: string];
  pause: [id: string];
  resume: [id: string];
}>();

const hoveredIds = ref<Record<string, boolean>>({});
const focusedIds = ref<Record<string, boolean>>({});

function isPaused(id: string) {
  return Boolean(hoveredIds.value[id] || focusedIds.value[id]);
}

function updatePauseState(item: ToastItem, source: 'hover' | 'focus', active: boolean) {
  if (!item.durationMs) return;
  const wasPaused = isPaused(item.id);
  const bucket = source === 'hover' ? hoveredIds : focusedIds;
  const next = { ...bucket.value };
  if (active) next[item.id] = true;
  else delete next[item.id];
  bucket.value = next;
  const nowPaused = isPaused(item.id);
  if (!wasPaused && nowPaused) emit('pause', item.id);
  else if (wasPaused && !nowPaused) emit('resume', item.id);
}

function onFocusOut(item: ToastItem, event: FocusEvent) {
  const container = event.currentTarget as HTMLElement | null;
  if (container && event.relatedTarget instanceof Node && container.contains(event.relatedTarget)) return;
  updatePauseState(item, 'focus', false);
}

watch(() => props.items, items => {
  const activeIds = new Set(items.map(item => item.id));
  const prune = (record: Record<string, boolean>) => {
    const keys = Object.keys(record);
    if (keys.every(key => activeIds.has(key))) return record;
    const next: Record<string, boolean> = {};
    for (const key of keys) {
      if (activeIds.has(key)) next[key] = true;
    }
    return next;
  };
  hoveredIds.value = prune(hoveredIds.value);
  focusedIds.value = prune(focusedIds.value);
});
</script>

<template>
  <TransitionGroup name="toast-slide" tag="div" class="toast-stack" aria-live="polite">
    <div
      v-for="item in items"
      :key="item.id"
      :class="['toast', `toast-${item.tone}`, { 'toast-passive': !item.dismissible && !item.actionLabel && !item.durationMs }]"
      :role="item.tone === 'error' ? 'alert' : 'status'"
      @mouseenter="updatePauseState(item, 'hover', true)"
      @mouseleave="updatePauseState(item, 'hover', false)"
      @focusin="updatePauseState(item, 'focus', true)"
      @focusout="onFocusOut(item, $event)"
    >
      <div class="toast-row">
        <svg v-if="item.tone === 'error'" class="toast-icon" aria-hidden="true" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" viewBox="0 0 24 24">
          <circle cx="12" cy="12" r="10"/><path d="M12 8v4"/><path d="M12 16h.01"/>
        </svg>
        <svg v-else-if="item.tone === 'warn'" class="toast-icon" aria-hidden="true" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" viewBox="0 0 24 24">
          <path d="m21.73 18-8-14a2 2 0 0 0-3.48 0l-8 14A2 2 0 0 0 4 21h16a2 2 0 0 0 1.73-3Z"/>
          <path d="M12 9v4"/><path d="M12 17h.01"/>
        </svg>
        <svg v-else-if="item.tone === 'progress'" class="toast-icon icon-spin" aria-hidden="true" fill="none" stroke="currentColor" stroke-width="2.2" stroke-linecap="round" viewBox="0 0 24 24">
          <path d="M21 12a9 9 0 1 1-6.219-8.56"/>
        </svg>
        <svg v-else class="toast-icon" aria-hidden="true" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" viewBox="0 0 24 24">
          <path d="M22 11.08V12a10 10 0 1 1-5.93-9.14"/><path d="m9 11 3 3L22 4"/>
        </svg>

        <span class="toast-text">{{ item.message }}</span>

        <button
          v-if="item.actionLabel"
          type="button"
          class="toast-action"
          @click="emit('action', item.id)"
        >
          {{ item.actionLabel }}
        </button>

        <button
          v-if="item.dismissible"
          type="button"
          class="toast-close"
          aria-label="关闭通知"
          title="关闭"
          @click="emit('dismiss', item.id)"
        >
          <svg class="w-3.5 h-3.5" aria-hidden="true" fill="none" stroke="currentColor" stroke-width="2.2" stroke-linecap="round" stroke-linejoin="round" viewBox="0 0 24 24">
            <path d="M18 6 6 18"/><path d="m6 6 12 12"/>
          </svg>
        </button>
      </div>

      <ProgressBar
        v-if="item.tone === 'progress'"
        size="sm"
        tone="inverse"
        flush
        :value="item.progress"
        :indeterminate="item.progress === undefined"
        :label="item.message"
      />
      <ProgressBar
        v-else-if="item.durationMs && item.durationMs > 0"
        size="sm"
        tone="inverse"
        flush
        :countdown-ms="item.durationMs"
        :paused="isPaused(item.id)"
      />
    </div>
  </TransitionGroup>
</template>
