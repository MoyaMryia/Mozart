<script setup lang="ts">
import { computed, ref, watch } from 'vue';
import { modelAvatarUrl } from '../api';
import { modelInitial } from '../models';

const props = withDefaults(defineProps<{
  modelId: string;
  displayName: string;
  avatarVersion?: string | null;
  previewUrl?: string | null;
  size?: 'sm' | 'md' | 'lg';
  active?: boolean;
}>(), {
  avatarVersion: null,
  previewUrl: null,
  size: 'md',
  active: false,
});

const imageFailed = ref(false);
watch(() => [props.modelId, props.avatarVersion, props.previewUrl], () => {
  imageFailed.value = false;
});

const imageSrc = computed(() => {
  if (imageFailed.value) return null;
  if (props.previewUrl) return props.previewUrl;
  if (props.avatarVersion) return modelAvatarUrl(props.modelId, props.avatarVersion);
  return null;
});

const initial = computed(() => modelInitial(props.displayName || props.modelId));
const sizeClass = computed(() => {
  if (props.size === 'sm') return 'model-avatar-sm';
  if (props.size === 'lg') return 'model-avatar-lg';
  return 'model-avatar-md';
});
</script>

<template>
  <span :class="['model-avatar', sizeClass, { 'is-active': active }]" :title="displayName || modelId">
    <img
      v-if="imageSrc"
      :src="imageSrc"
      :alt="`${displayName || modelId} 头像`"
      class="w-full h-full object-cover"
      loading="lazy"
      decoding="async"
      @error="imageFailed = true"
    >
    <span v-else class="model-avatar-initial" aria-hidden="true">{{ initial }}</span>
  </span>
</template>
