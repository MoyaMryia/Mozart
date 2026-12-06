<script setup lang="ts">
import { computed, ref } from 'vue';
import LogTail from './LogTail.vue';
import type { ConnectionState, Status } from '../contracts';

// 推送连接状态与推理计数随状态推送变化，独立渲染，根组件不因此重渲染。
const props = defineProps<{ status: Status | null; ready: boolean; statusStreamState: ConnectionState; statusStreamError: string; subtitleState: ConnectionState; subtitleError: string }>();
const open = ref(false);

const aecTelemetry = computed(() => {
  const aec = props.status?.pre?.aec;
  if (!aec?.enabled) return '';
  const parts = [`AEC ${aec.backend}`];
  if (aec.delay_ms != null) parts.push(`延迟 ${aec.delay_ms} ms`);
  if (aec.active && aec.erle_db != null) parts.push(`ERLE ${aec.erle_db.toFixed(1)} dB`);
  if (aec.active && aec.erl_db != null) parts.push(`ERL ${aec.erl_db.toFixed(1)} dB`);
  if (aec.ref_dropped > 0) parts.push(`参考丢帧 ${aec.ref_dropped}`);
  return parts.join(' · ');
});
</script>

<template>
  <details class="console-log shrink-0 rounded-3xl md:rounded-xl overflow-hidden border border-edge" @toggle="open = ($event.target as HTMLDetailsElement).open">
    <summary class="console-header cursor-pointer px-4 py-3.5 md:px-3 md:py-2 text-xs font-bold flex items-center gap-2 select-none">
      <svg class="console-chevron w-3.5 h-3.5 shrink-0" aria-hidden="true" fill="none" stroke="currentColor" stroke-width="2.4" stroke-linecap="round" stroke-linejoin="round" viewBox="0 0 24 24"><path d="m9 18 6-6-6-6"/></svg>
      <span>INFO</span>
    </summary>
    <div class="console-entries p-3 space-y-1.5 text-[12px] leading-5 font-mono">
      <p class="text-gray-300 break-words"><span class="text-emerald-400 font-bold">&gt;</span> 状态推送：{{ statusStreamState }}<template v-if="statusStreamError"> · {{ statusStreamError }}</template></p>
      <p class="text-gray-300 break-words"><span class="text-emerald-400 font-bold">&gt;</span> 字幕推送：{{ subtitleState }}<template v-if="subtitleError"> · {{ subtitleError }}</template></p>
      <p v-if="!ready" class="text-gray-300"><span class="text-emerald-400 font-bold">&gt;</span> 当前业务状态未知，操作暂停。</p>
      <template v-else-if="status">
        <p v-if="status.rvc" class="text-gray-300 break-all"><span class="text-emerald-400 font-bold">&gt;</span> RVC {{ status.rvc.model_id ?? '未加载' }} · {{ status.rvc.state }} · {{ status.rvc.frames_in }}/{{ status.rvc.frames_out }} 帧 · 丢弃 {{ status.rvc.frames_dropped }}</p>
        <p v-if="status.rvc?.inference_ms_p95 != null" class="text-gray-300"><span class="text-emerald-400 font-bold">&gt;</span> 推理 P95：{{ status.rvc.inference_ms_p95.toFixed(1) }} ms</p>
        <p v-if="status.enhance" class="text-gray-300 break-all"><span class="text-emerald-400 font-bold">&gt;</span> 增强后端：{{ status.enhance.backend }} · {{ status.enhance.frames_in }}/{{ status.enhance.frames_out }} 帧 · 会话 {{ status.enhance.sessions }} · 延迟 {{ status.enhance.algorithm_delay_samples }} 采样</p>
        <p v-if="aecTelemetry" class="text-gray-300 break-words"><span class="text-emerald-400 font-bold">&gt;</span> {{ aecTelemetry }}</p>
        <p v-if="status.arbiter.gpu.owner" class="text-gray-300"><span class="text-emerald-400 font-bold">&gt;</span> GPU 占用：{{ status.arbiter.gpu.owner }}</p>
      </template>
    </div>
    <LogTail :active="open" />
  </details>
</template>
