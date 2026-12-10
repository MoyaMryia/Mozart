<script setup lang="ts">
import AlertBanner from './AlertBanner.vue';

export interface SystemBannerItem {
  id: string;
  tone: 'error' | 'warn';
  message: string;
  retryable?: boolean;
}

defineProps<{
  items: SystemBannerItem[];
  reloading?: boolean;
  refreshBlocked?: boolean;
}>();

const emit = defineEmits<{ retry: [] }>();
</script>

<template>
  <TransitionGroup name="alert-fade" tag="section" class="system-banner-stack px-4 md:px-8 pb-2 space-y-2 shrink-0" aria-label="系统连接状态">
    <AlertBanner
      v-for="item in items"
      :key="item.id"
      :tone="item.tone"
      :message="item.message"
    >
      <template v-if="item.retryable" #action>
        <button
          type="button"
          class="alert-action-btn"
          :disabled="reloading || refreshBlocked"
          @click="emit('retry')"
        >
          {{ reloading ? '重试中…' : '重试' }}
        </button>
      </template>
    </AlertBanner>
  </TransitionGroup>
</template>
