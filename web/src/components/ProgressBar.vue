<script setup lang="ts">
import { computed } from 'vue';

const props = withDefaults(defineProps<{
  value?: number;
  indeterminate?: boolean;
  countdownMs?: number;
  paused?: boolean;
  size?: 'sm' | 'md';
  tone?: 'ok' | 'inverse';
  flush?: boolean;
  label?: string;
}>(), {
  value: 0,
  indeterminate: false,
  countdownMs: 0,
  paused: false,
  size: 'md',
  tone: 'ok',
  flush: false,
  label: '',
});

const clamped = computed(() => Math.max(0, Math.min(100, Number.isFinite(props.value) ? props.value : 0)));
const isCountdown = computed(() => props.countdownMs > 0);
const showStopDot = computed(() => !props.indeterminate && !isCountdown.value && !props.flush && clamped.value < 100);
</script>

<template>
  <div
    :class="[
      'm3-progress',
      `m3-progress-${size}`,
      `m3-progress-${tone}`,
      {
        'm3-progress-flush': flush,
        'm3-progress-indeterminate': indeterminate,
        'm3-progress-countdown': isCountdown,
        'is-paused': paused,
      },
    ]"
    :role="isCountdown ? undefined : 'progressbar'"
    :aria-hidden="isCountdown ? 'true' : undefined"
    :aria-label="isCountdown ? undefined : (label || undefined)"
    :aria-valuemin="isCountdown || indeterminate ? undefined : 0"
    :aria-valuemax="isCountdown || indeterminate ? undefined : 100"
    :aria-valuenow="isCountdown || indeterminate ? undefined : Math.round(clamped)"
  >
    <div class="m3-progress-track">
      <div
        v-if="isCountdown"
        class="m3-progress-bar m3-progress-bar-countdown"
        :style="{ animationDuration: `${countdownMs}ms` }"
      />
      <template v-else-if="indeterminate">
        <div class="m3-progress-bar m3-progress-bar-primary" />
        <div class="m3-progress-bar m3-progress-bar-secondary" />
      </template>
      <div
        v-else
        class="m3-progress-bar"
        :style="{ width: `${clamped}%` }"
      />
      <span v-if="showStopDot" class="m3-progress-stop" aria-hidden="true" />
    </div>
  </div>
</template>
