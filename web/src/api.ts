import { z } from 'zod';
import {
  configEffectSchema, configSchema, deviceListSchema, deviceUseDataSchema, envelopeSchema, fileListSchema,
  finderActionProposalSchema, finderCardSchema, finderCleanupOrphansDataSchema, finderConfigSchema,
  finderDownloadResponseSchema, finderInstallResponseSchema, finderProposalResultSchema, finderSessionDetailSchema,
  finderSessionListSchema, finderSourcesDataSchema, finderSseCardsSchema, finderSseDoneSchema, finderSseErrorSchema,
  finderSseSessionSchema, finderSseStatusHintSchema, finderSseTextDeltaSchema, finderStagingDataSchema,
  healthSchema, lifecycleSchema, modelImportCancelDataSchema, modelImportHistoryDataSchema, modelImportStatusSchema,
  modelImportSubmitDataSchema, modelListSchema, modelMetaDataSchema, modelReloadDataSchema,
  modelRemoveDataSchema, outputModeStatusSchema, rvcCalibrateDataSchema, statusSchema, submitSchema, paramsSchema,
  type DeviceKind, type FinderChatEvent, type OutputMode, type Route, type Service, type VoiceHint,
} from './contracts';

export const API_ROOT = '/api/v1';

export interface ModelMetaPatch {
  display_name?: string | null;
  tags?: string[] | null;
  note?: string | null;
  voice_hint?: VoiceHint | null;
  source?: string | null;
}

export interface ModelImportSubmitPayload {
  file: File;
  index?: File | null;
  avatar?: File | null;
  model_id?: string;
  display_name?: string;
  tags?: string[];
  note?: string;
  voice_hint?: VoiceHint | '';
  source?: string;
  confirm_stop_services: true;
}

export interface FinderConfigPatch {
  llm_base_url?: string;
  llm_model?: string;
  api_key?: string | null;
  max_tool_steps?: number;
  enabled_sources?: string[];
  tokens?: Record<string, string | null>;
}

export interface FinderChatPayload {
  session_id?: string | null;
  message: string;
  display_message?: string;
}

export interface FinderDownloadPayload {
  candidate_id: string;
  session_id?: string | null;
  auto_install?: boolean;
  confirm_stop_services?: boolean;
  handoff_to_agent?: boolean;
  confirm_compliance: true;
  tier?: string;
}

export interface FinderInstallPayload {
  session_id?: string | null;
  confirm_stop_services: true;
  confirm_compliance?: true;
  tier?: string;
  item_ids?: string[];
}

export interface FinderProposalConfirmPayload {
  session_id?: string | null;
  confirm_stop_services?: boolean;
  confirm_compliance?: boolean;
}

export interface FinderProposalRejectPayload {
  session_id?: string | null;
}

export function modelAvatarUrl(id: string, version: string) {
  return `${API_ROOT}/models/${encodeURIComponent(id)}/avatar?v=${encodeURIComponent(version)}`;
}

export function finderStagingAvatarUrl(itemId: string, version?: string | null) {
  const base = `${API_ROOT}/finder/staging/${encodeURIComponent(itemId)}/avatar`;
  return version ? `${base}?v=${encodeURIComponent(version)}` : base;
}
let deviceClock: number | null = null;
/** 最近一次响应时设备时钟的秒数，取自 Date 头；响应不带该头时为 null。 */
export const deviceNow = () => deviceClock;
const objectSchema = z.object({}).passthrough();

export class ApiError extends Error {
  constructor(message: string, public code: string, public httpStatus = 0, public resultUnknown = false) {
    super(message);
    this.name = 'ApiError';
  }
}

export function parsePayload<T>(schema: z.ZodType<T>, value: unknown): T {
  const parsed = schema.safeParse(value);
  if (!parsed.success) throw new ApiError(`响应结构不符合接口契约：${parsed.error.issues.map(issue => issue.path.join('.')).join('、')}`, 'InvalidResponse');
  return parsed.data;
}

function isTransportFailure(error: unknown): error is TypeError | DOMException {
  return error instanceof TypeError || (error instanceof DOMException && error.name === 'AbortError');
}

async function readEnvelope(response: Response, write: boolean) {
  if (response.headers.get('Content-Type')?.split(';')[0].trim() !== 'application/json') {
    throw new ApiError(`服务没有返回 JSON 响应（HTTP ${response.status}）`, 'InvalidResponse', response.status, write);
  }
  let value: unknown;
  try { value = await response.json(); }
  catch (error) {
    if (error instanceof SyntaxError) throw new ApiError(`服务没有返回有效 JSON（HTTP ${response.status}）`, 'InvalidResponse', response.status, write);
    if (isTransportFailure(error)) throw new ApiError('响应传输已中断', 'NetworkUnavailable', response.status, write);
    throw error;
  }
  let envelope;
  try { envelope = parsePayload(envelopeSchema, value); }
  catch (error) {
    if (!(error instanceof ApiError)) throw error;
    throw new ApiError(error.message, error.code, response.status, write);
  }
  if (!response.ok && envelope.status === 'ok') {
    throw new ApiError('HTTP 状态与响应信封不一致', 'InvalidResponse', response.status, write);
  }
  if (envelope.status === 'error') {
    throw new ApiError(envelope.reason, envelope.code, response.status,
      write && (response.status >= 502 || envelope.code === 'GatewayTimeout'));
  }
  return envelope.data;
}

async function send(path: string, init: RequestInit) {
  const write = init.method !== undefined && init.method !== 'GET';
  let response: Response;
  try { response = await fetch(`${API_ROOT}${path}`, { ...init, cache: 'no-store' }); }
  catch (error) {
    if (!isTransportFailure(error)) throw error;
    throw new ApiError(error.name === 'AbortError' ? '请求已中断' : '无法连接到设备服务，请检查设备是否在线', 'NetworkUnavailable', 0, write);
  }
  const date = Date.parse(response.headers.get('date') ?? '');
  if (!Number.isNaN(date)) deviceClock = date / 1000;
  return response;
}

export async function request<T>(path: string, schema: z.ZodType<T>, init: RequestInit = {}): Promise<T> {
  const write = init.method !== undefined && init.method !== 'GET';
  const response = await send(path, init);
  const payload = await readEnvelope(response, write);
  try { return parsePayload(schema, payload); }
  catch (error) {
    if (!(error instanceof ApiError)) throw error;
    throw new ApiError(error.message, error.code, response.status, write);
  }
}

const json = (method: string, value: unknown): RequestInit => ({
  method, headers: { 'Content-Type': 'application/json' }, body: JSON.stringify(value),
});

export const client = {
  health: (signal?: AbortSignal) => request('/health', healthSchema, { signal }),
  status: (signal?: AbortSignal) => request('/status', statusSchema, { signal }),
  models: (signal?: AbortSignal) => request('/models', modelListSchema, { signal }),
  modelMeta: (id: string, signal?: AbortSignal) => request(`/models/${encodeURIComponent(id)}/meta`, modelMetaDataSchema, { signal }),
  setModelMeta: (id: string, patch: ModelMetaPatch) => request(`/models/${encodeURIComponent(id)}/meta`, modelMetaDataSchema, json('PUT', patch)),
  uploadModelAvatar: (id: string, file: File) => {
    const body = new FormData();
    body.append('avatar', file);
    return request(`/models/${encodeURIComponent(id)}/avatar`, modelMetaDataSchema, { method: 'PUT', body });
  },
  clearModelAvatar: (id: string) => request(`/models/${encodeURIComponent(id)}/avatar`, modelMetaDataSchema, { method: 'DELETE' }),
  modelAvatarUrl,
  modelImportStatus: (signal?: AbortSignal) => request('/models/import', modelImportStatusSchema, { signal }),
  modelImportHistory: (limit = 20, signal?: AbortSignal) =>
    request(`/models/import/history?limit=${encodeURIComponent(String(limit))}`, modelImportHistoryDataSchema, { signal }),
  submitModelImport: (payload: ModelImportSubmitPayload) => {
    const body = new FormData();
    body.append('file', payload.file);
    if (payload.index) body.append('index', payload.index);
    if (payload.avatar) body.append('avatar', payload.avatar);
    if (payload.model_id !== undefined && payload.model_id !== '') body.append('model_id', payload.model_id);
    if (payload.display_name !== undefined && payload.display_name !== '') body.append('display_name', payload.display_name);
    if (payload.tags !== undefined) body.append('tags', JSON.stringify(payload.tags));
    if (payload.note !== undefined && payload.note !== '') body.append('note', payload.note);
    if (payload.voice_hint !== undefined && payload.voice_hint !== '') body.append('voice_hint', payload.voice_hint);
    if (payload.source !== undefined && payload.source !== '') body.append('source', payload.source);
    body.append('confirm_stop_services', String(payload.confirm_stop_services));
    return request('/models/import', modelImportSubmitDataSchema, { method: 'POST', body });
  },
  cancelModelImport: (jobId?: string) => request('/models/import/cancel', modelImportCancelDataSchema, json('POST', jobId ? { job_id: jobId } : {})),
  removeModel: (id: string) => request(`/models/${encodeURIComponent(id)}`, modelRemoveDataSchema, { method: 'DELETE' }),
  reloadModels: () => request('/models/reload', modelReloadDataSchema, json('POST', {})),
  preset: (signal?: AbortSignal) => request('/preset', z.object({ model_id: z.string(), preset: z.literal('default'), preset_values: paramsSchema, live_values: paramsSchema, dirty: z.boolean() }), { signal }),
  useModel: (model_id: string) => request('/model', z.object({ model_id: z.string(), previous_model_id: z.string().nullable() }), json('PUT', { model_id })),
  savePreset: () => request('/preset/save', z.object({ model_id: z.string(), preset: z.literal('default'), values: paramsSchema }), json('POST', {})),
  usePreset: () => request('/preset/use', z.object({ model_id: z.string(), preset: z.literal('default'), values: paramsSchema }), json('POST', {})),
  rvcCalibrate: () => request('/rvc/calibrate', rvcCalibrateDataSchema, json('POST', {})),
  devices: (signal?: AbortSignal) => request('/devices', deviceListSchema, { signal }),
  files: (signal?: AbortSignal) => request('/files', fileListSchema, { signal }),
  config: (key?: string) => request(`/config${key ? `?key=${encodeURIComponent(key)}` : ''}`, configSchema),
  deviceConfig: (key: 'pre.capture_device' | 'pre.playback_device') => request(`/config?key=${key}`, z.object({ value: z.string() })),
  logTail: (name: string) => request(`/logs?name=${encodeURIComponent(name)}`, z.object({ name: z.string(), tail: z.string() })),
  up: () => request('/system/up', lifecycleSchema, json('POST', {})),
  down: () => request('/system/down', lifecycleSchema, json('POST', {})),
  route: (route: Route) => request('/route', objectSchema, json('PUT', { route })),
  mode: (mode: OutputMode) => request('/mode', outputModeStatusSchema, json('PUT', { mode })),
  mute: (mute: boolean) => request('/mute', objectSchema, json('PUT', { mute })),
  translate: (enabled: boolean) => request('/translate', objectSchema, json('PUT', { enabled })),
  speech: (enabled: boolean) => request('/speech', objectSchema, json('PUT', { enabled })),
  speechStop: () => request('/speech/stop', objectSchema, json('POST', {})),
  speechClear: () => request('/speech/clear', objectSchema, json('POST', {})),
  restart: (service: Service) => request(`/services/${service}/restart`, objectSchema, json('POST', {})),
  setConfig: (key: string, value: string) => request('/config', configEffectSchema, json('PUT', { key, value })),
  useDevice: (kind: DeviceKind, device: string) => request('/devices/use', deviceUseDataSchema, json('PUT', { kind, device })),
  setMicMixer: (payload: { volume_percent?: number; agc_enabled?: boolean }) =>
    request('/devices/capture-mixer', objectSchema, json('PUT', payload)),
  submit: (file: File, modelId?: string) => {
    const body = new FormData();
    body.append('file', file);
    if (modelId !== undefined) body.append('model_id', modelId);
    return request('/files', submitSchema, { method: 'POST', body });
  },
  cancel: (jobId: string) => request(`/files/${encodeURIComponent(jobId)}/cancel`, objectSchema, json('POST', {})),
  pause: (paused: boolean) => request(`/files/${paused ? 'pause' : 'resume'}`, objectSchema, json('POST', {})),
  finderConfig: (signal?: AbortSignal) => request('/finder/config', finderConfigSchema, { signal }),
  setFinderConfig: (patch: FinderConfigPatch) => request('/finder/config', finderConfigSchema, json('PUT', patch)),
  finderSources: (signal?: AbortSignal) => request('/finder/sources', finderSourcesDataSchema, { signal }),
  reloadFinderSources: () => request('/finder/sources/reload', finderSourcesDataSchema, json('POST', {})),
  finderSessions: (signal?: AbortSignal) => request('/finder/sessions', finderSessionListSchema, { signal }),
  finderSession: (id: string, signal?: AbortSignal) => request(`/finder/sessions/${encodeURIComponent(id)}`, finderSessionDetailSchema, { signal }),
  finderCancelSession: (id: string) => request(`/finder/sessions/${encodeURIComponent(id)}/cancel`, objectSchema, json('POST', {})),
  deleteFinderSession: (id: string) => request(`/finder/sessions/${encodeURIComponent(id)}`, objectSchema, { method: 'DELETE' }),
  finderStaging: (signal?: AbortSignal) => request('/finder/staging', finderStagingDataSchema, { signal }),
  finderDownload: (payload: FinderDownloadPayload) => request('/finder/staging/download', finderDownloadResponseSchema, json('POST', payload)),
  finderCancelDownload: () => request('/finder/staging/cancel', objectSchema, json('POST', {})),
  finderCleanupOrphans: () => request('/finder/staging/cleanup-orphans', finderCleanupOrphansDataSchema, json('POST', {})),
  finderInstallStaging: (itemId: string, payload: FinderInstallPayload) =>
    request(`/finder/staging/${encodeURIComponent(itemId)}/install`, finderInstallResponseSchema, json('POST', payload)),
  finderDeleteStaging: (itemId: string) => request(`/finder/staging/${encodeURIComponent(itemId)}`, objectSchema, { method: 'DELETE' }),
  finderConfirmProposal: (proposalId: string, payload: FinderProposalConfirmPayload = {}) =>
    request(`/finder/proposals/${encodeURIComponent(proposalId)}/confirm`, finderProposalResultSchema, json('POST', payload)),
  finderRejectProposal: (proposalId: string, payload: FinderProposalRejectPayload = {}) =>
    request(`/finder/proposals/${encodeURIComponent(proposalId)}/reject`, finderProposalResultSchema, json('POST', payload)),
  finderStagingAvatarUrl,
};

function decodeFinderEvent(eventName: string, rawData: string, seq?: number): FinderChatEvent | null {
  const dataText = rawData.trim();
  if (!dataText) return null;
  let parsedJson: unknown;
  try {
    parsedJson = JSON.parse(dataText);
  } catch (error) {
    if (!(error instanceof SyntaxError)) throw error;
    throw new ApiError('对话推送事件不是有效 JSON', 'InvalidResponse');
  }
  const withSeq = <T extends FinderChatEvent>(event: T): T =>
    seq !== undefined ? { ...event, seq } : event;
  switch (eventName) {
    case 'session':
      return withSeq({ type: 'session', data: parsePayload(finderSseSessionSchema, parsedJson) });
    case 'status_hint':
      return withSeq({ type: 'status_hint', data: parsePayload(finderSseStatusHintSchema, parsedJson) });
    case 'text_delta': {
      const payload = parsePayload(finderSseTextDeltaSchema, parsedJson);
      return withSeq({ type: 'text_delta', data: { delta: payload.delta ?? payload.text ?? '' } });
    }
    case 'cards': {
      const cards = Array.isArray(parsedJson)
        ? parsePayload(z.array(finderCardSchema), parsedJson)
        : parsePayload(finderSseCardsSchema, parsedJson).cards;
      return withSeq({ type: 'cards', data: { cards } });
    }
    case 'action_proposal':
      return withSeq({ type: 'action_proposal', data: parsePayload(finderActionProposalSchema, parsedJson) });
    case 'done':
      return withSeq({ type: 'done', data: parsePayload(finderSseDoneSchema, parsedJson) });
    case 'error': {
      const err = parsePayload(finderSseErrorSchema, parsedJson);
      return withSeq({ type: 'error', data: { code: err.code || 'Error', reason: err.reason || err.message || '请求未能完成' } });
    }
    default:
      return null;
  }
}

function flushSseBlock(block: string, onEvent: (event: FinderChatEvent) => void) {
  let eventName = 'message';
  let seq: number | undefined;
  const dataLines: string[] = [];
  for (const rawLine of block.split('\n')) {
    const line = rawLine.endsWith('\r') ? rawLine.slice(0, -1) : rawLine;
    if (!line || line.startsWith(':')) continue;
    const colon = line.indexOf(':');
    const field = colon === -1 ? line : line.slice(0, colon);
    let value = colon === -1 ? '' : line.slice(colon + 1);
    if (value.startsWith(' ')) value = value.slice(1);
    if (field === 'event') eventName = value.trim();
    else if (field === 'id') {
      const parsed = Number(value.trim());
      if (Number.isInteger(parsed) && parsed >= 0) seq = parsed;
    } else if (field === 'data') dataLines.push(value);
  }
  if (!dataLines.length) return;
  const event = decodeFinderEvent(eventName, dataLines.join('\n'), seq);
  if (event) onEvent(event);
}

async function readFinderSseResponse(
  response: Response,
  onEvent: (event: FinderChatEvent) => void,
  write: boolean,
): Promise<void> {
  const date = Date.parse(response.headers.get('date') ?? '');
  if (!Number.isNaN(date)) deviceClock = date / 1000;

  const contentType = response.headers.get('Content-Type')?.split(';')[0].trim().toLowerCase() ?? '';
  if (!response.ok || contentType === 'application/json') {
    await readEnvelope(response, write);
    throw new ApiError(`检索接口未返回事件流（HTTP ${response.status}）`, 'InvalidResponse', response.status, write);
  }
  if (contentType !== 'text/event-stream') {
    throw new ApiError(`检索接口响应类型无效（HTTP ${response.status}）`, 'InvalidResponse', response.status, write);
  }
  if (!response.body) {
    throw new ApiError('检索事件流为空', 'InvalidResponse', response.status, write);
  }

  const reader = response.body.getReader();
  const decoder = new TextDecoder('utf-8');
  let buffer = '';
  try {
    for (;;) {
      const { done, value } = await reader.read();
      if (done) break;
      if (value) {
        buffer += decoder.decode(value, { stream: true }).replace(/\r\n/g, '\n');
      }
      let sep = buffer.indexOf('\n\n');
      while (sep !== -1) {
        const block = buffer.slice(0, sep);
        buffer = buffer.slice(sep + 2);
        flushSseBlock(block, onEvent);
        sep = buffer.indexOf('\n\n');
      }
    }
    buffer += decoder.decode().replace(/\r\n/g, '\n');
    if (buffer.trim()) {
      flushSseBlock(buffer, onEvent);
    }
  } catch (error) {
    if (error instanceof ApiError) throw error;
    if (error instanceof DOMException && error.name === 'AbortError') {
      throw new ApiError('已停止本次检索', 'Aborted', response.status, false);
    }
    if (isTransportFailure(error)) {
      throw new ApiError('对话流传输已中断', 'NetworkUnavailable', response.status, write);
    }
    throw error;
  } finally {
    reader.releaseLock();
  }
}

export async function streamFinderChat(
  payload: FinderChatPayload,
  onEvent: (event: FinderChatEvent) => void,
  signal?: AbortSignal,
): Promise<void> {
  let response: Response;
  try {
    response = await fetch(`${API_ROOT}/finder/chat`, {
      method: 'POST',
      headers: {
        'Content-Type': 'application/json',
        Accept: 'text/event-stream',
      },
      body: JSON.stringify(payload),
      cache: 'no-store',
      signal,
    });
  } catch (error) {
    if (error instanceof DOMException && error.name === 'AbortError') {
      throw new ApiError('已停止本次检索', 'Aborted', 0, false);
    }
    if (!isTransportFailure(error)) throw error;
    throw new ApiError('无法连接检索服务', 'NetworkUnavailable', 0, true);
  }
  await readFinderSseResponse(response, onEvent, true);
}

export async function streamFinderSession(
  sessionId: string,
  onEvent: (event: FinderChatEvent) => void,
  options: { after?: number; signal?: AbortSignal } = {},
): Promise<void> {
  const after = typeof options.after === 'number' && Number.isFinite(options.after) && options.after >= 0
    ? Math.floor(options.after)
    : undefined;
  const query = after !== undefined ? `?after=${after}` : '';
  const headers: Record<string, string> = { Accept: 'text/event-stream' };
  if (after !== undefined && after > 0) {
    headers['Last-Event-ID'] = String(after);
  }
  let response: Response;
  try {
    response = await fetch(`${API_ROOT}/finder/sessions/${encodeURIComponent(sessionId)}/stream${query}`, {
      method: 'GET',
      headers,
      cache: 'no-store',
      signal: options.signal,
    });
  } catch (error) {
    if (error instanceof DOMException && error.name === 'AbortError') {
      throw new ApiError('已断开对话流连接', 'Aborted', 0, false);
    }
    if (!isTransportFailure(error)) throw error;
    throw new ApiError('无法连接检索服务', 'NetworkUnavailable', 0, false);
  }
  await readFinderSseResponse(response, onEvent, false);
}

export async function downloadResult(jobId: string) {
  const response = await send(`/files/${encodeURIComponent(jobId)}/result`, {});
  if (!response.ok) { await readEnvelope(response, false); }
  if (response.headers.get('Content-Type')?.split(';')[0].trim() !== 'audio/wav') {
    throw new ApiError('下载响应不是 WAV 文件', 'InvalidResponse', response.status);
  }
  const disposition = response.headers.get('Content-Disposition') ?? '';
  const encoded = /filename\*=UTF-8''([^;]+)/i.exec(disposition)?.[1];
  let name = /filename="([^"\r\n]+)"/i.exec(disposition)?.[1] ?? `${jobId}.wav`;
  if (encoded) {
    try { name = decodeURIComponent(encoded); }
    catch (error) {
      if (!(error instanceof URIError)) throw error;
      throw new ApiError('下载文件名编码无效', 'InvalidResponse', response.status);
    }
  }
  try { return { blob: await response.blob(), name }; }
  catch (error) {
    if (!isTransportFailure(error)) throw error;
    throw new ApiError('WAV 下载传输中断', 'NetworkUnavailable', response.status);
  }
}
