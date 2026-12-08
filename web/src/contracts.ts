import { z } from 'zod';

// 镜像 core/src/ctl/schema.rs 中 UI 消费的字段；只在 HTTP/SSE 入口解析。
// passthrough 保留上游扩展，未消费的字段不在组件里重复校验。
export const services = ['enhance', 'pre', 'rvc', 'asr', 'tts', 'bridge', 'llama'] as const;
export type Service = typeof services[number];
export const routeSchema = z.enum(['direct', 'rvc']);
export type Route = z.infer<typeof routeSchema>;
export const outputModeSchema = z.enum(['direct', 'rvc', 'broadcast']);
export type OutputMode = z.infer<typeof outputModeSchema>;
export const outputPhaseSchema = z.enum([
  'closing_speech',
  'configuring_playout',
  'routing',
  'opening_speech',
  'reattaching_playout',
  'applied',
]);
export type OutputPhase = z.infer<typeof outputPhaseSchema>;
export const outputModeStatusSchema = z.object({
  requested: outputModeSchema,
  applied: outputModeSchema.nullable(),
  phase: outputPhaseSchema,
  last_error: z.string().nullable(),
}).passthrough();
export type OutputModeStatus = z.infer<typeof outputModeStatusSchema>;
export type ConnectionState = 'connecting' | 'online' | 'offline';

export const voiceHintSchema = z.enum(['female', 'male', 'child', 'neutral']);
export type VoiceHint = z.infer<typeof voiceHintSchema>;

export const modelAvatarMetaSchema = z.object({
  file: z.string(),
  mime: z.string(),
  sha256: z.string(),
}).passthrough();
export type ModelAvatarMeta = z.infer<typeof modelAvatarMetaSchema>;

export const modelMetaSummarySchema = z.object({
  display_name: z.string(),
  tags: z.array(z.string()).default([]),
  note: z.string().nullable().optional().default(null),
  voice_hint: voiceHintSchema.nullable().optional().default(null),
  source: z.string().nullable().optional().default(null),
  avatar_version: z.string().nullable().optional().default(null),
}).passthrough();
export type ModelMetaSummary = z.infer<typeof modelMetaSummarySchema>;

export const modelMetaInfoSchema = z.object({
  version: z.number(),
  display_name: z.string().nullable().optional().default(null),
  tags: z.array(z.string()).default([]),
  note: z.string().nullable().optional().default(null),
  voice_hint: voiceHintSchema.nullable().optional().default(null),
  source: z.string().nullable().optional().default(null),
  avatar: modelAvatarMetaSchema.nullable().optional().default(null),
  updated_at: z.string().nullable().optional().default(null),
}).passthrough();
export type ModelMetaInfo = z.infer<typeof modelMetaInfoSchema>;

export const modelCapabilitiesSchema = z.object({
  sample_rate: z.number().nullable().optional().default(null),
  has_realtime: z.boolean().default(false),
  has_file: z.boolean().default(false),
  has_sculptor: z.boolean().default(false),
}).passthrough();
export type ModelCapabilities = z.infer<typeof modelCapabilitiesSchema>;

export const modelImportStateSchema = z.enum([
  'idle',
  'running',
  'cancelling',
  'completed',
  'failed',
  'cancelled',
]);
export type ModelImportState = z.infer<typeof modelImportStateSchema>;

export const modelImportStageSchema = z.enum([
  'preflight',
  'stopping_services',
  'exporting',
  'compiling_realtime',
  'compiling_file',
  'publishing',
  'restoring_services',
]);
export type ModelImportStage = z.infer<typeof modelImportStageSchema>;

export const modelImportFailureClassSchema = z.enum([
  'incompatible_weight',
  'resource_or_timeout',
  'toolchain_unavailable',
]);
export type ModelImportFailureClass = z.infer<typeof modelImportFailureClassSchema>;

export const modelImportBatchItemResultSchema = z.object({
  model_id: z.string(),
  display_name: z.string().nullable().optional().default(null),
  state: modelImportStateSchema,
  error: z.string().nullable().optional().default(null),
  failure_class: modelImportFailureClassSchema.nullable().optional().default(null),
}).passthrough();
export type ModelImportBatchItemResult = z.infer<typeof modelImportBatchItemResultSchema>;

export const modelImportStatusSchema = z.object({
  available: z.boolean(),
  unavailable_reason: z.string().nullable().optional().default(null),
  state: modelImportStateSchema.default('idle'),
  job_id: z.string().nullable().optional().default(null),
  model_id: z.string().nullable().optional().default(null),
  display_name: z.string().nullable().optional().default(null),
  stage: modelImportStageSchema.nullable().optional().default(null),
  percent: z.number().default(0),
  error: z.string().nullable().optional().default(null),
  failure_class: modelImportFailureClassSchema.nullable().optional().default(null),
  max_upload_bytes: z.number().default(0),
  batch_id: z.string().nullable().optional().default(null),
  batch_index: z.number().int().nonnegative().nullable().optional().default(null),
  batch_total: z.number().int().nonnegative().nullable().optional().default(null),
  batch_results: z.array(modelImportBatchItemResultSchema).optional().default([]),
}).passthrough();
export type ModelImportStatus = z.infer<typeof modelImportStatusSchema>;

export const modelImportHistoryRecordSchema = z.object({
  job_id: z.string(),
  batch_id: z.string().nullable().optional().default(null),
  model_id: z.string(),
  display_name: z.string().nullable().optional().default(null),
  item_id: z.string().nullable().optional().default(null),
  state: modelImportStateSchema,
  stage: modelImportStageSchema.nullable().optional().default(null),
  failure_class: modelImportFailureClassSchema.nullable().optional().default(null),
  error: z.string().nullable().optional().default(null),
  log_tail: z.string().nullable().optional().default(null),
  started_unix_ms: z.number().default(0),
  finished_unix_ms: z.number().nullable().optional().default(null),
}).passthrough();
export type ModelImportHistoryRecord = z.infer<typeof modelImportHistoryRecordSchema>;

export const modelImportHistoryDataSchema = z.object({
  records: z.array(modelImportHistoryRecordSchema).default([]),
}).passthrough();
export type ModelImportHistoryData = z.infer<typeof modelImportHistoryDataSchema>;

const processSchema = z.object({
  state: z.enum(['stopped', 'starting', 'running', 'restarting']),
  pid: z.number().nullable(), restarts: z.number(), last_error: z.string().nullable(),
}).passthrough();
export const paramsSchema = z.object({
  pitch_shift: z.number(), index_rate: z.number(), rms_mix_rate: z.number(),
  protect: z.number(), f0_method: z.string(),
}).passthrough();
export type RvcParams = z.infer<typeof paramsSchema>;
export const rvcCalibrateDiagnosticsSchema = z.object({
  user_median_f0_hz: z.number(),
  target_f0_hz: z.number(),
  voiced_frames: z.number().int().nonnegative(),
  voiced_duration_s: z.number(),
  input_peak_dbfs: z.number(),
  noise_floor_dbfs: z.number(),
  snr_db: z.number(),
  has_index: z.boolean(),
}).passthrough();
export type RvcCalibrateDiagnostics = z.infer<typeof rvcCalibrateDiagnosticsSchema>;
export const rvcCalibrateDataSchema = z.object({
  pitch_shift: z.number().int(),
  index_rate: z.number(),
  protect: z.number(),
  rms_mix_rate: z.number(),
  diagnostics: rvcCalibrateDiagnosticsSchema,
}).passthrough();
export type RvcCalibrateData = z.infer<typeof rvcCalibrateDataSchema>;
export const statusSchema = z.object({
  daemon: z.object({ pid: z.number(), version: z.string(), uptime_s: z.number(), poll_interval_ms: z.number().optional() }).passthrough(),
  route: z.object({ desired: routeSchema, active: routeSchema }).passthrough(),
  output_mode: outputModeStatusSchema.nullable().optional().default(null),
  mute: z.boolean(),
  arbiter: z.object({
    file_return_pending: z.boolean().optional(),
    gpu: z.object({ owner: z.enum(['realtime', 'file']).nullable() }).passthrough(),
  }).passthrough(),
  processes: z.object({ enhance: processSchema.optional(), pre: processSchema, rvc: processSchema, asr: processSchema, tts: processSchema, bridge: processSchema, llama: processSchema }).passthrough(),
  enhance: z.object({ backend: z.string(), frames_in: z.number(), frames_out: z.number(), sessions: z.number(), algorithm_delay_samples: z.number(), last_error: z.string().nullable() }).passthrough().nullable().optional(),
  pre: z.object({
    capture_device: z.string(),
    playback_device: z.string(),
    speaker_state: z.string(),
    last_error: z.string().nullable(),
    denoise_backend: z.string().optional(),
    denoise_backends: z.array(z.object({
      id: z.string(),
      label: z.string(),
      stage: z.string(),
      available: z.boolean(),
      unavailable_reason: z.string().nullable().optional(),
    }).passthrough()).optional(),
    enhancement: z.object({
      enabled: z.boolean(),
      connected: z.boolean(),
      frames_in: z.number(),
      frames_out: z.number(),
      dropped_frames: z.number(),
      queue_depth: z.number(),
      last_error: z.string().nullable(),
    }).passthrough().nullable().optional(),
    aec: z.object({
      enabled: z.boolean(),
      backend: z.string(),
      active: z.boolean(),
      delay_ms: z.number().nullable(),
      erle_db: z.number().nullable(),
      erl_db: z.number().nullable().optional(),
      divergent_fraction: z.number().nullable().optional(),
      residual_echo_likelihood: z.number().nullable().optional(),
      delay_median_ms: z.number().nullable().optional(),
      delay_std_ms: z.number().nullable().optional(),
      stream_delay_ms: z.number().nullable().optional(),
      ref_dropped: z.number(),
      ref_underruns: z.number(),
      resets: z.number(),
      capture_clips: z.number(),
      last_error: z.string().nullable(),
    }).passthrough().nullable().optional(),
    dsp: z.object({
      denoise: z.boolean(),
      gate: z.boolean(),
      agc: z.boolean(),
      limiter: z.boolean(),
    }).passthrough().nullable().optional(),
    capture_gain_db: z.number().nullable().optional(),
    mic_mixer: z.object({
      supported: z.boolean(),
      card_name: z.string().nullable().optional(),
      volume_percent: z.number().nullable().optional(),
      gain_db: z.number().nullable().optional(),
      min_db: z.number().nullable().optional(),
      max_db: z.number().nullable().optional(),
      agc_supported: z.boolean().optional(),
      agc_enabled: z.boolean().nullable().optional(),
      error: z.string().nullable().optional(),
    }).passthrough().nullable().optional(),
  }).passthrough().nullable(),
  rvc: z.object({
    state: z.string(), model_id: z.string().nullable(), stream_kind: z.string().nullable().optional(),
    frames_in: z.number(), frames_out: z.number(),
    frames_dropped: z.number(), inference_ms_avg: z.number().nullable(), inference_ms_p95: z.number().nullable(),
    last_error: z.string().nullable(),
    capabilities: z.array(z.string()).optional(),
  }).passthrough().nullable(),
  rvc_params: paramsSchema.nullable().optional(),
  rvc_manual_params: z.boolean().default(false),
  bridge: z.object({
    translate_enabled: z.boolean(), speech_enabled: z.boolean(), llama_connected: z.boolean(),
    tts_connected: z.boolean(), translated: z.number(), translate_failed: z.number(),
    translate_queue_depth: z.number(), speech_queue_depth: z.number(), degraded: z.array(z.string()),
  }).passthrough().nullable().optional(),
  model_import: modelImportStatusSchema.nullable().optional().default(null),
  hw: z.object({
    cpu_percent: z.number().nullable(), memory: z.object({ total_bytes: z.number(), used_bytes: z.number() }).passthrough(),
    gpu: z.object({ available: z.boolean(), load_percent: z.number().nullable() }).passthrough(),
  }).passthrough().nullable(),
  degraded: z.array(z.string()), pending_restart: z.array(z.string()).optional().default([]),
  pending_restart_keys: z.array(z.string()).optional().default([]),
  file_limits: z.object({ max_upload_bytes: z.number() }).passthrough().optional(),
  api_capabilities: z.array(z.string()).optional().default([]),
}).passthrough();
export type Status = z.infer<typeof statusSchema>;

export const modelSchema = z.object({
  id: z.string(),
  exists: z.boolean(),
  loaded: z.boolean(),
  meta: modelMetaSummarySchema.nullable().optional(),
  capabilities: modelCapabilitiesSchema.nullable().optional(),
}).passthrough();
export type ModelEntry = z.infer<typeof modelSchema>;
export const modelMetaDataSchema = z.object({
  model_id: z.string(),
  meta: modelMetaInfoSchema,
}).passthrough();
export type ModelMetaData = z.infer<typeof modelMetaDataSchema>;
export const modelImportSubmitDataSchema = z.object({
  job_id: z.string(),
  model_id: z.string(),
  state: modelImportStateSchema,
}).passthrough();
export type ModelImportSubmitData = z.infer<typeof modelImportSubmitDataSchema>;
export const modelImportCancelDataSchema = z.object({
  job_id: z.string(),
  state: modelImportStateSchema,
}).passthrough();
export type ModelImportCancelData = z.infer<typeof modelImportCancelDataSchema>;
export const modelRemoveDataSchema = z.object({
  model_id: z.string(),
  deleted_files: z.boolean(),
}).passthrough();
export type ModelRemoveData = z.infer<typeof modelRemoveDataSchema>;
export const modelReloadDataSchema = z.object({
  count: z.number(),
}).passthrough();
export type ModelReloadData = z.infer<typeof modelReloadDataSchema>;
export const deviceKindSchema = z.enum(['capture', 'playback']);
export type DeviceKind = z.infer<typeof deviceKindSchema>;
export const deviceSchema = z.object({ id: z.string(), label: z.string(), kind: deviceKindSchema }).passthrough();
export type DeviceEntry = z.infer<typeof deviceSchema>;
export const deviceUseDataSchema = z.object({
  kind: deviceKindSchema,
  device: z.string(),
  previous_device: z.string(),
}).passthrough();
export type DeviceUseData = z.infer<typeof deviceUseDataSchema>;
export const fileJobSchema = z.object({
  job_id: z.string(), name: z.string(), model_id: z.string(),
  state: z.enum(['queued', 'processing', 'cancelling', 'completed', 'failed', 'cancelled']),
  progress: z.object({ stage: z.string(), percent: z.number(), blocks_done: z.number().nullable(), blocks_total: z.number().nullable() }).passthrough(),
  error: z.string().nullable(), result_ready: z.boolean(), created_unix_ms: z.number(),
}).passthrough();
export type FileJob = z.infer<typeof fileJobSchema>;

export function isFileJobActive(job: Pick<FileJob, 'state'>): boolean {
  return job.state === 'processing' || job.state === 'cancelling';
}

export function isFileJobCancellable(job: Pick<FileJob, 'state'>): boolean {
  return job.state === 'queued' || job.state === 'processing';
}

export function isFileJobUnfinished(job: Pick<FileJob, 'state'>): boolean {
  return job.state === 'queued' || isFileJobActive(job);
}

export function isStatusFileConversionActive(status: Status | null | undefined): boolean {
  return Boolean(
    status
    && (status.arbiter.gpu.owner === 'file'
      || status.arbiter.file_return_pending
      || status.rvc?.stream_kind === 'file'),
  );
}

export function isModelImportStateActive(state: ModelImportState | null | undefined): boolean {
  return state === 'running' || state === 'cancelling';
}
export const subtitleSchema = z.object({
  utterance_id: z.string().regex(/^.+:\d+$/), seq: z.number().int().nonnegative(), revision: z.number().int().nonnegative(),
  zh: z.string(), en: z.string(), final: z.boolean(),
  translation_status: z.enum(['recognizing', 'pending', 'completed', 'failed', 'skipped']),
  received_at: z.number(), ts: z.string(), asr_engine: z.string(), online_text: z.string(), final_decode_ms: z.number(),
  translation_error: z.string().optional(), refinement_status: z.string().optional(),
}).passthrough();
export type SubtitleRecord = z.infer<typeof subtitleSchema>;

export const healthSchema = z.object({
  adapter: z.literal('running'),
  uploads: z.object({ active: z.number(), retained: z.number(), reasons: z.array(z.string()) }).passthrough(),
}).passthrough();
export type Health = z.infer<typeof healthSchema>;
export const configEffectSchema = z.object({ key: z.string(), value: z.string(), restart_required: z.boolean(), affected: z.array(z.string()) }).passthrough();
export type ConfigEffect = z.infer<typeof configEffectSchema>;
export const configSchema = z.object({ value: z.unknown() }).passthrough();
export const fileListSchema = z.object({ jobs: z.array(fileJobSchema), paused: z.boolean() }).passthrough();
export const modelListSchema = z.object({ models: z.array(modelSchema) }).passthrough();
export const deviceListSchema = z.object({ devices: z.array(deviceSchema) }).passthrough();
export const submitSchema = z.object({ job_id: z.string(), state: fileJobSchema.shape.state, queue_position: z.number() }).passthrough();
export const lifecycleSchema = z.object({ state: z.enum(['running', 'already-running', 'stopped', 'not-running']) }).passthrough();
export const envelopeSchema = z.discriminatedUnion('status', [
  z.object({ status: z.literal('ok'), code: z.literal('Ok'), reason: z.literal(''), data: z.unknown() }),
  z.object({ status: z.literal('error'), code: z.string().min(1), reason: z.string().min(1), data: z.null() }),
]);

/* ---------- AI 找音色与原料工作区（SPEC-14） ---------- */

export const finderTokenStateSchema = z.object({
  configured: z.boolean().default(false),
  hint: z.string().nullable().optional().default(null),
}).passthrough();
export type FinderTokenState = z.infer<typeof finderTokenStateSchema>;

export const finderConfigSchema = z.object({
  enabled: z.boolean().default(true),
  llm_base_url: z.string().default(''),
  llm_model: z.string().default(''),
  api_key_configured: z.boolean().default(false),
  api_key_hint: z.string().nullable().optional().default(null),
  llm_ready: z.boolean().optional(),
  max_staging_bytes: z.number().default(0),
  max_tool_steps: z.number().default(0),
  enabled_sources: z.array(z.string()).default([]),
  token_slots: z.record(z.string(), finderTokenStateSchema).optional().default({}),
}).passthrough();
export type FinderConfig = z.infer<typeof finderConfigSchema>;

export const finderSourceSchema = z.object({
  name: z.string(),
  display_name: z.string(),
  asset_kinds: z.array(z.string()).default([]),
  enabled: z.boolean().default(true),
  token_slot: z.string().nullable().optional().default(null),
  token_configured: z.boolean().optional().default(false),
  builtin: z.boolean().optional().default(true),
  priority: z.number().optional(),
  default_enabled: z.boolean().optional(),
  region: z.string().nullable().optional().default(null),
}).passthrough();
export type FinderSource = z.infer<typeof finderSourceSchema>;

export const finderSourcesDataSchema = z.object({
  sources: z.array(finderSourceSchema).default([]),
}).passthrough();
export type FinderSourcesData = z.infer<typeof finderSourcesDataSchema>;

export const finderCardSchema = z.object({
  candidate_id: z.string().nullable().optional().default(null),
  item_id: z.string().nullable().optional().default(null),
  title: z.string(),
  summary: z.string().default(''),
  source_id: z.string().nullable().optional().default(null),
  source_name: z.string().nullable().optional().default(null),
  page_url: z.string().nullable().optional().default(null),
  license: z.string().nullable().optional().default(null),
  size_bytes: z.number().nullable().optional().default(null),
  avatar_url: z.string().nullable().optional().default(null),
  avatar_item_id: z.string().nullable().optional().default(null),
  tags: z.array(z.string()).optional().default([]),
  voice_hint: voiceHintSchema.nullable().optional().default(null),
  preflight_ok: z.boolean().nullable().optional().default(null),
  installed: z.boolean().optional().default(false),
  model_id: z.string().nullable().optional().default(null),
  repo_id: z.string().nullable().optional().default(null),
  state: z.string().nullable().optional().default(null),
}).passthrough();
export type FinderCard = z.infer<typeof finderCardSchema>;

export const finderProposalItemSchema = z.object({
  id: z.string(),
  label: z.string(),
  detail: z.string().nullable().optional().default(null),
}).passthrough();
export type FinderProposalItem = z.infer<typeof finderProposalItemSchema>;

export const finderActionProposalSchema = z.object({
  proposal_id: z.string(),
  action_type: z.string(),
  summary: z.string(),
  impact: z.string().nullable().optional().default(null),
  tier: z.string().nullable().optional().default(null),
  items: z.array(finderProposalItemSchema).optional().default([]),
  item_ids: z.array(z.string()).optional().default([]),
  requires_stop_services: z.boolean().optional().default(false),
  status: z.enum(['pending', 'confirmed', 'rejected', 'executed', 'failed']).optional().default('pending'),
}).passthrough();
export type FinderActionProposal = z.infer<typeof finderActionProposalSchema>;

export const finderPreflightStateSchema = z.enum(['ok', 'incompatible', 'pending', 'unknown']);
export type FinderPreflightState = z.infer<typeof finderPreflightStateSchema>;

export const finderStagingItemSchema = z.object({
  item_id: z.string(),
  model_id: z.string().nullable().optional().default(null),
  display_name: z.string(),
  source_id: z.string().nullable().optional().default(null),
  source_name: z.string().nullable().optional().default(null),
  repo_id: z.string().nullable().optional().default(null),
  page_url: z.string().nullable().optional().default(null),
  license: z.string().nullable().optional().default(null),
  total_bytes: z.number().default(0),
  has_avatar: z.boolean().optional().default(false),
  avatar_version: z.string().nullable().optional().default(null),
  preflight: finderPreflightStateSchema.optional().default('unknown'),
  preflight_ok: z.boolean().nullable().optional().default(null),
  preflight_note: z.string().nullable().optional().default(null),
  installed: z.boolean().optional().default(false),
  installed_model_id: z.string().nullable().optional().default(null),
  downloaded_at: z.string().nullable().optional().default(null),
}).passthrough();
export type FinderStagingItem = z.infer<typeof finderStagingItemSchema>;

export const finderDownloadProgressSchema = z.object({
  active: z.boolean().default(false),
  download_id: z.string().nullable().optional().default(null),
  candidate_id: z.string().nullable().optional().default(null),
  item_id: z.string().nullable().optional().default(null),
  title: z.string().nullable().optional().default(null),
  downloaded_bytes: z.number().default(0),
  total_bytes: z.number().nullable().optional().default(null),
  percent: z.number().nullable().optional().default(null),
  stage: z.string().nullable().optional().default(null),
  error: z.string().nullable().optional().default(null),
  downloaded_files: z.array(z.string()).optional().default([]),
  session_id: z.string().nullable().optional().default(null),
  handoff_started: z.boolean().optional().default(false),
  handoff_run_id: z.string().nullable().optional().default(null),
  handoff_status: z.string().nullable().optional().default(null),
  handoff_error: z.string().nullable().optional().default(null),
}).passthrough();
export type FinderDownloadProgress = z.infer<typeof finderDownloadProgressSchema>;

export const finderStagingDataSchema = z.object({
  items: z.array(finderStagingItemSchema).default([]),
  used_bytes: z.number().default(0),
  max_bytes: z.number().default(0),
  orphan_download_bytes: z.number().optional().default(0),
  import_active: z.boolean().optional().default(false),
  active_session_id: z.string().nullable().optional().default(null),
  download: finderDownloadProgressSchema.nullable().optional().default(null),
}).passthrough();
export type FinderStagingData = z.infer<typeof finderStagingDataSchema>;

export const finderCleanupOrphansDataSchema = z.object({
  freed_bytes: z.number().default(0),
  removed_dirs: z.number().int().nonnegative().default(0),
}).passthrough();
export type FinderCleanupOrphansData = z.infer<typeof finderCleanupOrphansDataSchema>;

export const finderSessionSummarySchema = z.object({
  session_id: z.string(),
  title: z.string(),
  updated_at: z.string().nullable().optional().default(null),
  message_count: z.number().int().nonnegative().optional().default(0),
  running: z.boolean().optional().default(false),
  last_run_status: z.string().nullable().optional().default(null),
}).passthrough();
export type FinderSessionSummary = z.infer<typeof finderSessionSummarySchema>;

export const finderSessionListSchema = z.object({
  sessions: z.array(finderSessionSummarySchema).default([]),
  active_session_id: z.string().nullable().optional().default(null),
}).passthrough();
export type FinderSessionList = z.infer<typeof finderSessionListSchema>;

export const finderMessageSchema = z.object({
  id: z.string().optional(),
  role: z.enum(['user', 'assistant']),
  text: z.string().default(''),
  status: z.string().nullable().optional().default(null),
  error: z.string().nullable().optional().default(null),
  status_summary: z.string().nullable().optional().default(null),
  status_hints: z.array(z.string()).optional().default([]),
  cards: z.array(finderCardSchema).optional().default([]),
  proposals: z.array(finderActionProposalSchema).optional().default([]),
  created_at: z.string().nullable().optional().default(null),
}).passthrough();
export type FinderMessage = z.infer<typeof finderMessageSchema>;

export const finderSessionDetailSchema = z.object({
  session_id: z.string(),
  title: z.string().default(''),
  updated_at: z.string().nullable().optional().default(null),
  running: z.boolean().optional().default(false),
  active_run_id: z.string().nullable().optional().default(null),
  last_event_seq: z.number().int().nonnegative().optional().default(0),
  messages: z.array(finderMessageSchema).default([]),
}).passthrough();
export type FinderSessionDetail = z.infer<typeof finderSessionDetailSchema>;

export const finderDownloadResponseSchema = z.object({
  item_id: z.string().nullable().optional().default(null),
  download_id: z.string().nullable().optional().default(null),
  state: z.string().default('downloading'),
  session_id: z.string().nullable().optional().default(null),
}).passthrough();
export type FinderDownloadResponse = z.infer<typeof finderDownloadResponseSchema>;

export const finderInstallResponseSchema = z.object({
  job_id: z.string().nullable().optional().default(null),
  batch_id: z.string().nullable().optional().default(null),
  model_id: z.string().nullable().optional().default(null),
  state: z.string().default('running'),
  session_id: z.string().nullable().optional().default(null),
}).passthrough();
export type FinderInstallResponse = z.infer<typeof finderInstallResponseSchema>;

export const finderProposalResultSchema = z.object({
  proposal_id: z.string(),
  status: z.string(),
  message: z.string().nullable().optional().default(null),
  job_id: z.string().nullable().optional().default(null),
  batch_id: z.string().nullable().optional().default(null),
  deleted_ids: z.array(z.string()).optional().default([]),
  session_id: z.string().nullable().optional().default(null),
  continuation_started: z.boolean().optional().default(false),
  run_id: z.string().nullable().optional().default(null),
}).passthrough();
export type FinderProposalResult = z.infer<typeof finderProposalResultSchema>;

export const finderSseSessionSchema = z.object({
  session_id: z.string(),
  title: z.string().nullable().optional().default(null),
  run_id: z.string().nullable().optional().default(null),
}).passthrough();
export type FinderSseSession = z.infer<typeof finderSseSessionSchema>;

export const finderSseStatusHintSchema = z.object({
  text: z.string(),
  phase: z.string().nullable().optional().default(null),
}).passthrough();
export type FinderSseStatusHint = z.infer<typeof finderSseStatusHintSchema>;

export const finderSseTextDeltaSchema = z.object({
  delta: z.string().optional(),
  text: z.string().optional(),
}).passthrough();

export const finderSseCardsSchema = z.object({
  cards: z.array(finderCardSchema).default([]),
}).passthrough();

export const finderSseDoneSchema = z.object({
  session_id: z.string().nullable().optional().default(null),
  summary: z.string().nullable().optional().default(null),
  status_summary: z.string().nullable().optional().default(null),
  message: z.string().nullable().optional().default(null),
}).passthrough();
export type FinderSseDone = z.infer<typeof finderSseDoneSchema>;

export const finderSseErrorSchema = z.object({
  code: z.string().optional().default('Error'),
  reason: z.string().optional().default(''),
  message: z.string().optional().default(''),
}).passthrough();

export type FinderChatEvent =
  | { type: 'session'; data: FinderSseSession; seq?: number }
  | { type: 'status_hint'; data: FinderSseStatusHint; seq?: number }
  | { type: 'text_delta'; data: { delta: string }; seq?: number }
  | { type: 'cards'; data: { cards: FinderCard[] }; seq?: number }
  | { type: 'action_proposal'; data: FinderActionProposal; seq?: number }
  | { type: 'done'; data: FinderSseDone; seq?: number }
  | { type: 'error'; data: { code: string; reason: string }; seq?: number };
