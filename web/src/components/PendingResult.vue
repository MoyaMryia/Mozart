<script setup lang="ts">
import AlertBanner from './AlertBanner.vue';

withDefaults(defineProps<{
  messages: string[];
  enabled?: boolean;
  busy?: boolean;
  label?: string;
  manual?: boolean;
  reloading?: boolean;
  refreshBlocked?: boolean;
  canRefresh?: boolean;
}>(), {
  enabled: false,
  busy: false,
  manual: true,
  reloading: false,
  refreshBlocked: false,
  canRefresh: false,
});

const emit = defineEmits<{
  acknowledge: [];
  refresh: [];
}>();
</script>

<template>
  <AlertBanner :visible="messages.length > 0" tone="warn" role="alert" class="pending-box">
    <div class="space-y-1">
      <p v-for="(message, index) in messages" :key="index" class="alert-text">{{ message }}</p>
      <p v-if="!manual" class="text-micro opacity-80">刷新到最新状态后将自动解除锁定。</p>
    </div>
    <div v-if="manual || canRefresh" class="mt-2.5 flex flex-wrap items-center justify-end gap-2">
      <button
        v-if="canRefresh && (!manual || !enabled)"
        type="button"
        class="alert-action-btn"
        :disabled="reloading || refreshBlocked"
        @click="emit('refresh')"
      >
        {{ reloading ? '刷新中…' : '立即刷新' }}
      </button>
      <button
        v-if="manual"
        type="button"
        class="alert-action-btn alert-action-btn-strong"
        :disabled="busy || !enabled"
        @click="emit('acknowledge')"
      >
        {{ label ?? '已核对状态' }}
      </button>
    </div>
  </AlertBanner>
</template>
