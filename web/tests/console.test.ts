import { createApp, defineComponent, h, nextTick, reactive, type App as VueApp } from 'vue';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import App from '../src/App.vue';
import { useConsole } from '../src/useConsole';
import { ApiError } from '../src/api';
import DevicesPanel from '../src/components/DevicesPanel.vue';
import ModelAvatar from '../src/components/ModelAvatar.vue';
import ParamsPanel from '../src/components/ParamsPanel.vue';
import SystemPanel from '../src/components/SystemPanel.vue';
import { statusSchema } from '../src/contracts';
import { generateModelId, MODEL_IMPORT_STAGE_LABELS, sanitizeFinderError, sanitizeFinderHint, sanitizeImportError } from '../src/models';
import { clamp, formatCalibrateError, RVC_PARAM_FIELDS, RVC_PARAM_MAP } from '../src/rvcParams';
import { statusFixture, healthFixture, jobFixture, subtitleFixture, modelFixture, modelImportFixture, jsonResponse, errorResponse, envelope } from './fixtures';
import type { FileJob, ModelEntry, SubtitleRecord } from '../src/contracts';

const mounts: Array<{ app: VueApp; root: HTMLElement }> = [];
const sources: Source[] = [];
class Source extends EventTarget {
  onopen: ((event: Event) => void) | null = null;
  onerror: ((event: Event) => void) | null = null;
  constructor(public url: string) { super(); sources.push(this); }
  close() {}
}
function mount(component = App, props = {}) {
  const root = document.createElement('div'); document.body.append(root);
  const app = createApp(component, props); app.mount(root); mounts.push({ app, root }); return root;
}
async function flush() { for (let i = 0; i < 60; i++) await Promise.resolve(); await nextTick(); }
function button(root: ParentNode, text: string) {
  const found = [...root.querySelectorAll('button')].find(item => item.textContent?.trim() === text);
  if (!found) throw new Error(`没有按钮：${text}`); return found;
}
function iconButton(root: ParentNode, label: string) {
  const found = root.querySelector<HTMLButtonElement>(`[aria-label="${label}"]`);
  if (!found) throw new Error(`没有图标按钮：${label}`); return found;
}
function routeButton(root: ParentNode, mode: 'direct' | 'rvc' | 'broadcast') {
  const found = root.querySelector<HTMLButtonElement>(`#system-route [data-mode="${mode}"]`);
  if (!found) throw new Error(`没有路由模式按钮：${mode}`); return found;
}
function routeButtons(root: ParentNode) {
  return [...root.querySelectorAll<HTMLButtonElement>('#system-route [data-mode]')];
}
function manualOption(root: ParentNode, mode: 'auto' | 'manual') {
  const found = root.querySelector<HTMLButtonElement>(`[data-manual-mode="${mode}"]`);
  if (!found) throw new Error(`没有调参方式按钮：${mode}`); return found;
}
function avatarTrigger(root: ParentNode) {
  const found = root.querySelector<HTMLButtonElement>('.voice-avatar-trigger');
  if (!found) throw new Error('没有角色头像切换触发按钮'); return found;
}
function section(root: HTMLElement, title: string) {
  const found = [...root.querySelectorAll('section')].find(item => item.querySelector('h2')?.textContent === title);
  if (!found) throw new Error(`没有卡片：${title}`); return found;
}
function toastStack() {
  return document.body.querySelector<HTMLElement>('.toast-stack');
}

function mockBackend(manual = false, initialModels?: ModelEntry[]) {
  const snapshot = statusFixture();
  snapshot.rvc_manual_params = manual;
  let running = true;
  let jobs: FileJob[] = [];
  let submitFailure = false;
  let presetDirty = false;
  const modelList: ModelEntry[] = initialModels
    ? initialModels.map(item => ({ ...item, meta: item.meta ? { ...item.meta, tags: [...item.meta.tags] } : item.meta, capabilities: item.capabilities ? { ...item.capabilities } : item.capabilities }))
    : [
      modelFixture({ id: 'model-a', loaded: true }),
      modelFixture({
        id: 'model-b',
        loaded: false,
        meta: { display_name: '晴空男声', tags: ['旁白', '40k'], note: '沉稳自然', voice_hint: 'male', source: '本地测试', avatar_version: null },
        capabilities: { sample_rate: 40000, has_realtime: true, has_file: true, has_sculptor: false },
      }),
    ];
  const baseline = { capture: 'mic-a', playback: 'speaker-a' };
  const fetcher = vi.fn(async (path: string, init: RequestInit = {}) => {
    const method = init.method ?? 'GET'; const body = typeof init.body === 'string' ? JSON.parse(init.body) : undefined;
    if (path === '/api/v1/health') return jsonResponse(healthFixture);
    if (path === '/api/v1/status') return running ? jsonResponse(snapshot) : errorResponse('UpstreamUnavailable', 'daemon 未运行', 503);
    if (path === '/api/v1/system/up') { running = true; return jsonResponse({ state: 'running' }); }
    if (path === '/api/v1/system/down') { running = false; return jsonResponse({ state: 'stopped' }); }
    if (path === '/api/v1/route') { snapshot.route.desired = body.route; return jsonResponse({ route: body.route }); }
    if (path === '/api/v1/mode') {
      const phase = body.mode === 'broadcast' ? 'opening_speech' : 'routing';
      snapshot.output_mode = { requested: body.mode, applied: null, phase, last_error: null };
      snapshot.bridge!.speech_enabled = body.mode === 'broadcast';
      return jsonResponse(snapshot.output_mode);
    }
    if (path === '/api/v1/translate') {
      snapshot.bridge!.translate_enabled = body.enabled;
      return jsonResponse({ translate_enabled: body.enabled });
    }
    if (path === '/api/v1/speech/clear') {
      snapshot.bridge!.speech_queue_depth = 0;
      return jsonResponse({});
    }
    if (path === '/api/v1/mute') { snapshot.mute = body.mute; return jsonResponse({ mute: body.mute }); }
    if (path === '/api/v1/models') return jsonResponse({ models: modelList });
    if (path === '/api/v1/models/reload' && method === 'POST') return jsonResponse({ count: modelList.length });
    if (path === '/api/v1/models/import' && method === 'GET') return jsonResponse(snapshot.model_import ?? modelImportFixture());
    if (path.startsWith('/api/v1/models/import/history') && method === 'GET') return jsonResponse({ records: [] });
    if (path === '/api/v1/models/import' && method === 'POST') {
      const form = init.body as FormData;
      const mid = String(form.get('model_id') || 'imported-voice');
      const dname = String(form.get('display_name') || mid);
      snapshot.model_import = modelImportFixture({ state: 'running', job_id: 'imp-1', model_id: mid, display_name: dname, stage: 'preflight', percent: 5 });
      return jsonResponse({ job_id: 'imp-1', model_id: mid, state: 'running' }, 202);
    }
    if (path === '/api/v1/models/import/cancel' && method === 'POST') {
      const jobId = body?.job_id ?? snapshot.model_import?.job_id ?? 'imp-1';
      if (snapshot.model_import) snapshot.model_import = { ...snapshot.model_import, state: 'cancelling' };
      return jsonResponse({ job_id: jobId, state: 'cancelling' });
    }
    const metaMatch = /^\/api\/v1\/models\/([^/]+)\/meta$/.exec(path);
    if (metaMatch) {
      const id = decodeURIComponent(metaMatch[1]);
      const target = modelList.find(item => item.id === id);
      if (!target) return errorResponse('NotFound', '模型不存在', 404);
      if (method === 'GET') {
        const meta = target.meta;
        return jsonResponse({
          model_id: id,
          meta: {
            version: 1,
            display_name: meta && meta.display_name !== id ? meta.display_name : null,
            tags: meta?.tags ?? [],
            note: meta?.note ?? null,
            voice_hint: meta?.voice_hint ?? null,
            source: meta?.source ?? null,
            avatar: meta?.avatar_version ? { file: 'avatar.png', mime: 'image/png', sha256: meta.avatar_version } : null,
            updated_at: '2026-12-04T12:00:00Z',
          },
        });
      }
      if (method === 'PUT') {
        const prev = target.meta ?? { display_name: id, tags: [], note: null, voice_hint: null, source: null, avatar_version: null };
        const nextDisplayName = 'display_name' in body ? (body.display_name || id) : prev.display_name;
        const nextTags = 'tags' in body ? (body.tags ?? []) : prev.tags;
        const nextNote = 'note' in body ? body.note : prev.note;
        const nextVoiceHint = 'voice_hint' in body ? body.voice_hint : prev.voice_hint;
        const nextSource = 'source' in body ? body.source : prev.source;
        target.meta = { ...prev, display_name: nextDisplayName, tags: nextTags, note: nextNote, voice_hint: nextVoiceHint, source: nextSource };
        return jsonResponse({
          model_id: id,
          meta: {
            version: 1,
            display_name: nextDisplayName === id ? null : nextDisplayName,
            tags: nextTags,
            note: nextNote,
            voice_hint: nextVoiceHint,
            source: nextSource,
            avatar: prev.avatar_version ? { file: 'avatar.png', mime: 'image/png', sha256: prev.avatar_version } : null,
            updated_at: '2026-12-04T12:01:00Z',
          },
        });
      }
    }
    const avatarMatch = /^\/api\/v1\/models\/([^/]+)\/avatar$/.exec(path);
    if (avatarMatch) {
      const id = decodeURIComponent(avatarMatch[1]);
      const target = modelList.find(item => item.id === id);
      if (!target) return errorResponse('NotFound', '模型不存在', 404);
      const prev = target.meta ?? { display_name: id, tags: [], note: null, voice_hint: null, source: null, avatar_version: null };
      if (method === 'PUT') {
        const sha = 'b'.repeat(64);
        target.meta = { ...prev, avatar_version: sha };
        return jsonResponse({ model_id: id, meta: { version: 1, display_name: prev.display_name === id ? null : prev.display_name, tags: prev.tags, note: prev.note, voice_hint: prev.voice_hint, source: prev.source, avatar: { file: 'avatar.png', mime: 'image/png', sha256: sha }, updated_at: '2026-12-04T12:02:00Z' } });
      }
      if (method === 'DELETE') {
        target.meta = { ...prev, avatar_version: null };
        return jsonResponse({ model_id: id, meta: { version: 1, display_name: prev.display_name === id ? null : prev.display_name, tags: prev.tags, note: prev.note, voice_hint: prev.voice_hint, source: prev.source, avatar: null, updated_at: '2026-12-04T12:03:00Z' } });
      }
    }
    const removeMatch = /^\/api\/v1\/models\/([^/]+)$/.exec(path);
    if (removeMatch && method === 'DELETE') {
      const id = decodeURIComponent(removeMatch[1]);
      const idx = modelList.findIndex(item => item.id === id);
      if (idx >= 0) modelList.splice(idx, 1);
      return jsonResponse({ model_id: id, deleted_files: true });
    }
    if (path === '/api/v1/preset') return jsonResponse({ model_id: 'model-a', preset: 'default', preset_values: snapshot.rvc_params, live_values: snapshot.rvc_params, dirty: presetDirty });
    if (path === '/api/v1/model') {
      const prev = snapshot.rvc?.model_id ?? null;
      if (snapshot.rvc) snapshot.rvc.model_id = body.model_id;
      for (const item of modelList) item.loaded = item.id === body.model_id;
      return jsonResponse({ model_id: body.model_id, previous_model_id: prev });
    }
    if (path === '/api/v1/preset/save' || path === '/api/v1/preset/use') { presetDirty = false; return jsonResponse({ model_id: 'model-a', preset: 'default', values: snapshot.rvc_params }); }
    if (path === '/api/v1/rvc/calibrate' && method === 'POST') {
      return jsonResponse({
        pitch_shift: 4,
        index_rate: 0.5,
        protect: 0.33,
        rms_mix_rate: 0.25,
        diagnostics: {
          user_median_f0_hz: 185.07,
          target_f0_hz: 228.0,
          voiced_frames: 158,
          voiced_duration_s: 1.58,
          input_peak_dbfs: -2.39,
          noise_floor_dbfs: -49.59,
          snr_db: 26.33,
          has_index: true,
        },
      });
    }
    if (path === '/api/v1/devices') return jsonResponse({ devices: [{ id: 'mic-a', label: '麦克风 A', kind: 'capture' }, { id: 'mic-b', label: '麦克风 B', kind: 'capture' }, { id: 'speaker-a', label: '扬声器 A', kind: 'playback' }, { id: 'speaker-b', label: '扬声器 B', kind: 'playback' }] });
    if (path === '/api/v1/devices/use' && method === 'PUT') {
      const prev = body.kind === 'capture' ? snapshot.pre!.capture_device : snapshot.pre!.playback_device;
      if (body.kind === 'capture') snapshot.pre!.capture_device = body.device;
      else snapshot.pre!.playback_device = body.device;
      return jsonResponse({ kind: body.kind, device: body.device, previous_device: prev });
    }
    if (path === '/api/v1/config?key=pre.capture_device') return jsonResponse({ value: baseline.capture });
    if (path === '/api/v1/config?key=pre.playback_device') return jsonResponse({ value: baseline.playback });
    if (path === '/api/v1/config' && method === 'PUT') {
      if (body.key === 'pre.capture_device') { baseline.capture = body.value; snapshot.pending_restart = ['pre']; }
      if (body.key === 'pre.playback_device') { baseline.playback = body.value; snapshot.pending_restart = ['pre']; }
      if (body.key === 'rvc.manual_params') snapshot.rvc_manual_params = body.value === 'true';
      else if (body.key.startsWith('rvc.')) { const params = snapshot.rvc_params! as unknown as Record<string, unknown>; params[body.key.slice(4)] = Number(body.value); }
      const restartRequired = body.key === 'pre.capture_device' || body.key === 'pre.playback_device';
      return jsonResponse({ ...body, restart_required: restartRequired, affected: restartRequired ? ['pre'] : [] });
    }
    if (path === '/api/v1/files' && method === 'POST') {
      if (submitFailure) throw new TypeError('connection lost');
      jobs = [jobFixture({ job_id: 'job-new' })];
      return jsonResponse({ job_id: 'job-new', state: 'queued', queue_position: 1 }, 202);
    }
    if (path === '/api/v1/files') return jsonResponse({ jobs, paused: false });
    if (path.startsWith('/api/v1/logs')) { const name = new URLSearchParams(path.split('?')[1] ?? '').get('name') ?? 'rvc'; return jsonResponse({ name, tail: `${name} 日志第一行\n${name} 日志第二行` }); }
    return jsonResponse({});
  });
  vi.stubGlobal('fetch', fetcher);
  return { snapshot, fetcher, modelList, failSubmit: () => { submitFailure = true; }, markPresetDirty: () => { presetDirty = true; } };
}

beforeEach(() => { vi.useFakeTimers(); sources.length = 0; vi.stubGlobal('EventSource', Source); localStorage.clear(); sessionStorage.clear(); });
afterEach(() => {
  for (const { app, root } of mounts.splice(0)) { app.unmount(); root.remove(); }
  expect(document.body.querySelectorAll('.modal-backdrop')).toHaveLength(0);
  window.history.replaceState(null, '', window.location.pathname + window.location.search);
  delete document.documentElement.dataset.theme;
  vi.unstubAllGlobals();
  vi.useRealTimers();
});

function openModelsPage(root: HTMLElement, entry: '切换 / 管理' | 'AI 找音色' | '导入' | '定制训练' = '切换 / 管理') {
  const card = section(root, '变声音色');
  const btn = [...card.querySelectorAll('button')].find(item => item.textContent?.trim() === entry || (entry === '导入' && item.textContent?.includes('导入中')));
  if (!btn) throw new Error(`主页变声音色卡没有入口按钮：${entry}`);
  btn.click();
}

// 适配器的真实响应带 Date 头，页面用它得到设备时钟。
function withDeviceClock(backend: ReturnType<typeof mockBackend>) {
  const original = backend.fetcher.getMockImplementation()!;
  backend.fetcher.mockImplementation((path, init) => path === '/api/v1/health'
    ? Promise.resolve(new Response(JSON.stringify(envelope(healthFixture)), { headers: { 'Content-Type': 'application/json', Date: new Date().toISOString() } }))
    : original(path, init));
}
const subtitleStream = () => sources.filter(item => item.url.includes('/events/subtitles')).at(-1)!;
const sendSubtitle = (id: string, record: Partial<SubtitleRecord>) => subtitleStream().dispatchEvent(new MessageEvent('subtitle', { data: JSON.stringify(subtitleFixture(record)), lastEventId: id }));
const subtitlesOf = (root: HTMLElement) => root.querySelector('section[aria-label="实时字幕"]')?.textContent ?? '';
function pickFile(root: ParentNode, name: string) {
  const input = root.querySelector<HTMLInputElement>('input[type=file]')!;
  Object.defineProperty(input, 'files', { value: [new File(['sound'], name)], configurable: true });
  input.dispatchEvent(new Event('change', { bubbles: true }));
}

describe('控制台', () => {
  it('新打开的页面只显示打开之后收到的字幕，存档回放不显示', async () => {
    const backend = mockBackend(); withDeviceClock(backend); const root = mount(); await flush();
    const now = Date.now() / 1000;
    expect(subtitleStream().url).toBe('/api/v1/events/subtitles?tail=true');
    subtitleStream().dispatchEvent(new MessageEvent('reset', { data: JSON.stringify({ generation: 'g1' }) }));
    sendSubtitle('g1:100', { utterance_id: 'old:1', received_at: now - 3600, zh: '上次的句子', en: 'old', translation_status: 'completed' });
    sendSubtitle('g1:200', { utterance_id: 'old:2', seq: 2, received_at: now - 3600, zh: '上次的第二句', en: 'old 2', translation_status: 'completed' });
    await nextTick();
    expect(root.querySelector('section[aria-label="实时字幕"]')).toBeNull(); expect(subtitlesOf(root)).not.toContain('上次');
    sendSubtitle('g1:300', { received_at: now - 3, zh: '在途句子', en: 'in flight', translation_status: 'completed' });
    await nextTick();
    expect(subtitlesOf(root)).toContain('在途句子');
    sendSubtitle('g1:400', { utterance_id: 'boot-b:1', received_at: now, zh: '新句子', en: 'new', translation_status: 'completed' });
    await nextTick();
    // 最新一句高亮；上一句保留在可滚动的历史里。
    expect(subtitlesOf(root)).toContain('新句子'); expect(subtitlesOf(root)).toContain('在途句子'); expect(subtitlesOf(root)).not.toContain('上次');
    const saved = JSON.parse(sessionStorage.getItem('mozart-subtitles')!);
    expect(saved.cursor).toBe('g1:400'); expect(saved.records).toHaveLength(2);
    // 打开前 20 秒说的那句被过滤；它的翻译修订带着新时间戳到达，同样不显示。
    sendSubtitle('g1:250', { utterance_id: 'old:3', seq: 3, received_at: now - 20, zh: '打开前 20 秒的句子', translation_status: 'pending' });
    await nextTick(); expect(subtitlesOf(root)).not.toContain('打开前 20 秒');
    sendSubtitle('g1:500', { utterance_id: 'old:3', seq: 3, revision: 1, received_at: now + 2, zh: '打开前 20 秒的句子', en: 'late', translation_status: 'completed' });
    sendSubtitle('g1:600', { utterance_id: 'boot-b:2', seq: 2, received_at: now + 2, zh: '之后的句子', en: 'later', translation_status: 'completed' });
    await nextTick();
    expect(subtitlesOf(root)).not.toContain('打开前 20 秒'); expect(subtitlesOf(root)).toContain('之后的句子');
  });
  it('设备时钟就绪前积压的多条回放字幕在冲刷时只落盘一次 sessionStorage', async () => {
    const backend = mockBackend();
    const original = backend.fetcher.getMockImplementation()!;
    let resolveHealth!: (response: Response) => void;
    backend.fetcher.mockImplementation((path, init) => {
      if (path === '/api/v1/health') {
        return new Promise<Response>(resolve => { resolveHealth = resolve; });
      }
      return original(path, init);
    });
    const setItemSpy = vi.spyOn(Storage.prototype, 'setItem');
    mount();
    await nextTick();
    const now = Date.now() / 1000;
    sendSubtitle('g1:100', { utterance_id: 'old:1', seq: 1, received_at: now - 3600, zh: '旧一', en: 'o1', translation_status: 'completed' });
    sendSubtitle('g1:200', { utterance_id: 'old:2', seq: 2, received_at: now - 3500, zh: '旧二', en: 'o2', translation_status: 'completed' });
    sendSubtitle('g1:300', { utterance_id: 'live:1', seq: 3, received_at: now, zh: '新句', en: 'live', translation_status: 'completed' });
    expect(setItemSpy).not.toHaveBeenCalled();
    resolveHealth(new Response(JSON.stringify(envelope(healthFixture)), { headers: { 'Content-Type': 'application/json', Date: new Date().toISOString() } }));
    await flush();
    expect(setItemSpy).toHaveBeenCalledTimes(1);
    const saved = JSON.parse(sessionStorage.getItem('mozart-subtitles')!);
    expect(saved.cursor).toBe('g1:300');
    expect(saved.records).toHaveLength(1);
  });
  it('INFO 展开后尾随服务日志，收起后停止轮询', async () => {
    const backend = mockBackend(); const root = mount(); await flush();
    const details = root.querySelector('details')!;
    const calls = () => backend.fetcher.mock.calls.filter(([path]) => String(path).startsWith('/api/v1/logs'));
    expect(calls()).toHaveLength(0);
    details.open = true; details.dispatchEvent(new Event('toggle')); await flush();
    expect(calls()).toHaveLength(1);
    expect(details.querySelector('pre')!.textContent).toContain('rvc 日志第一行');
    await vi.advanceTimersByTimeAsync(2000); await flush();
    expect(calls()).toHaveLength(2);
    const select = details.querySelector<HTMLSelectElement>('#log-service')!;
    select.value = 'pre'; select.dispatchEvent(new Event('change')); await flush();
    expect(String(calls().at(-1)![0])).toContain('name=pre');
    details.open = false; details.dispatchEvent(new Event('toggle')); await flush();
    const settled = calls().length;
    await vi.advanceTimersByTimeAsync(4000); await flush();
    expect(calls()).toHaveLength(settled);
  });
  it('浏览器拒绝保存字幕进度时给出提示', async () => {
    const backend = mockBackend(); withDeviceClock(backend);
    vi.spyOn(Storage.prototype, 'setItem').mockImplementation(() => { throw new DOMException('denied', 'SecurityError'); });
    const root = mount(); await flush();
    sendSubtitle('g1:100', { received_at: Date.now() / 1000, translation_status: 'completed' }); await nextTick();
    expect(root.querySelector('details')!.textContent).toContain('浏览器拒绝保存字幕进度');
    expect(subtitlesOf(root)).toContain('你好');
  });
  it('页面重建后恢复字幕并从游标接续，reset 清空', async () => {
    const backend = mockBackend(); withDeviceClock(backend); mount(); await flush();
    const now = Date.now() / 1000;
    sendSubtitle('g1:100', { received_at: now, zh: '刷新前的句子', en: 'before', translation_status: 'completed' });
    await nextTick();
    const first = mounts.pop()!; first.app.unmount(); first.root.remove();
    const reloaded = mount(); await flush();
    expect(subtitleStream().url).toContain('?cursor=g1%3A100');
    expect(subtitlesOf(reloaded)).toContain('刷新前的句子');
    sendSubtitle('g1:200', { utterance_id: 'boot-a:2', seq: 2, received_at: now, zh: '刷新后的句子', en: 'after', translation_status: 'completed' });
    await nextTick();
    expect(subtitlesOf(reloaded)).toContain('刷新后的句子'); expect(subtitlesOf(reloaded)).toContain('刷新前的句子');
    subtitleStream().dispatchEvent(new MessageEvent('reset', { data: JSON.stringify({ generation: 'g2' }) })); await nextTick();
    expect(reloaded.querySelector('section[aria-label="实时字幕"]')).toBeNull(); expect(sessionStorage.getItem('mozart-subtitles')).toBeNull();
  });
  it('模型和预设读取失败后禁止使用旧数据，关闭告警也不解除，恢复读取后才解除', async () => {
    const backend = mockBackend(); const original = backend.fetcher.getMockImplementation()!;
    const root = mount(); await flush();
    openModelsPage(root, '切换 / 管理'); await nextTick();
    expect(iconButton(root, '切换模型 model-b').disabled).toBe(false);
    backend.fetcher.mockImplementation((path, init) => path === '/api/v1/models' || path === '/api/v1/preset' ? Promise.resolve(errorResponse('Unavailable', '读取失败', 503)) : original(path, init));
    iconButton(root, '刷新').click(); await flush();
    expect(root.textContent).toContain('读取失败');
    expect(iconButton(root, '切换模型 model-b').disabled).toBe(true);
    iconButton(section(root, '变声音色与模型管理'), '关闭提示').click();
    await vi.advanceTimersByTimeAsync(300); await flush();
    expect(iconButton(root, '切换模型 model-b').disabled).toBe(true);
    button(root, '返回控制台').click(); await nextTick();
    expect(root.querySelector('.preset-actions.is-visible')).toBeNull();
    openModelsPage(root, '切换 / 管理'); await nextTick();
    backend.fetcher.mockImplementation(original); iconButton(root, '刷新').click(); await flush();
    expect(iconButton(root, '切换模型 model-b').disabled).toBe(false);
  });
  it('幂等写入未知结果刷新前拒绝重复写入，主动 HTTP 拉回状态后自动解锁且不自动重试', async () => {
    mockBackend(); let ui!: ReturnType<typeof useConsole>;
    mount(defineComponent({ setup() { ui = useConsole(); return () => h('div'); } })); await flush();
    const operation = vi.fn().mockRejectedValue(new ApiError('断开', 'Network', 0, true));
    await ui.perform('system', operation);
    expect(ui.unknowns.value.system).toHaveLength(1);
    await ui.perform('system', operation);
    expect(operation).toHaveBeenCalledTimes(1);
    await ui.reload();
    expect(ui.ready.value).toBe(true);
    expect(ui.unknowns.value.system).toHaveLength(0);
    await ui.perform('system', operation);
    expect(operation).toHaveBeenCalledTimes(2);
  });
  it('未知结果使在途状态查询失效', async () => {
    const backend = mockBackend(); let ui!: ReturnType<typeof useConsole>;
    mount(defineComponent({ setup() { ui = useConsole(); return () => h('div'); } })); await flush();
    const original = backend.fetcher.getMockImplementation()!; let complete!: (value: Response) => void;
    backend.fetcher.mockImplementation((path, init) => path === '/api/v1/status'
      ? new Promise<Response>(resolve => { complete = resolve; }) : original(path, init));
    const reload = ui.reload(); await flush();
    await ui.perform('system', () => Promise.reject(new ApiError('断开', 'Network', 0, true)));
    complete(jsonResponse(statusFixture())); await reload;
    expect(ui.canAcknowledge('system')).toBe(false);
    ui.acknowledge('system'); expect(ui.unknowns.value.system).toHaveLength(1);
  });
  it('未知结果后 SSE 不能替代 HTTP 查询，但 HTTP 在途遇较新 SSE 不丢弃确认且不倒灌旧快照', async () => {
    const backend = mockBackend(); let ui!: ReturnType<typeof useConsole>;
    mount(defineComponent({ setup() { ui = useConsole(); return () => h('div'); } })); await flush();
    const stream = sources.find(item => item.url.endsWith('/events/status'))!;
    const sendStatus = (cpu = 12) => {
      const next = statusFixture();
      next.hw!.cpu_percent = cpu;
      stream.dispatchEvent(new MessageEvent('status', { data: JSON.stringify(next) }));
    };
    sendStatus(20);
    // 1. 幂等写（system）与非幂等写（modelImport）分别进入未知结果态。
    await ui.perform('system', () => Promise.reject(new ApiError('断开', 'Network', 0, true)));
    await ui.perform('modelImport', () => Promise.reject(new ApiError('断开', 'Network', 0, true)), { manualConfirm: true });
    // 仅收到 SSE 推送（未发起主动 HTTP 状态查询）：绝不能解锁，也不可人工确认。
    sendStatus(30);
    expect(ui.ready.value).toBe(true);
    expect(ui.unknowns.value.system).toHaveLength(1);
    expect(ui.canAcknowledge('system')).toBe(false);
    expect(ui.canAcknowledge('modelImport')).toBe(false);
    ui.acknowledge('system'); expect(ui.unknowns.value.system).toHaveLength(1);
    ui.acknowledge('modelImport'); expect(ui.unknowns.value.modelImport).toHaveLength(1);

    // 2. 发起主动 HTTP GET /status，在途期间 SSE 推送较新状态（cpu=88），随后较老 HTTP（cpu=44）返回：
    //    - 状态保留较新 SSE 的 cpu=88，不被旧 HTTP 倒灌；
    //    - HTTP 确认标记仍置位：幂等 system 自动解锁，非幂等 modelImport 变为可人工确认但不自动清零。
    const original = backend.fetcher.getMockImplementation()!; let complete!: (value: Response) => void;
    backend.fetcher.mockImplementation((path, init) => path === '/api/v1/status'
      ? new Promise<Response>(resolve => { complete = resolve; }) : original(path, init));
    const reload = ui.reload(); await flush();
    sendStatus(88);
    const staleHttp = statusFixture();
    staleHttp.hw!.cpu_percent = 44;
    complete(jsonResponse(staleHttp)); await reload;
    expect(ui.status.value?.hw?.cpu_percent).toBe(88);
    expect(ui.unknowns.value.system).toHaveLength(0);
    expect(ui.unknowns.value.modelImport).toHaveLength(1);
    expect(ui.canAcknowledge('modelImport')).toBe(true);
    ui.acknowledge('modelImport'); expect(ui.unknowns.value.modelImport).toHaveLength(0);
  });
  it('设备未知结果后 SSE 和旧基线不能代替重新读取，重新拉取后自动解锁', async () => {
    const backend = mockBackend(); let ui!: ReturnType<typeof useConsole>;
    mount(defineComponent({ setup() { ui = useConsole(); return () => h('div'); } })); await flush();
    const original = backend.fetcher.getMockImplementation()!; let complete!: (value: Response) => void;
    backend.fetcher.mockImplementation((path, init) => path === '/api/v1/config?key=pre.capture_device'
      ? new Promise<Response>(resolve => { complete = resolve; }) : original(path, init));
    const reload = ui.reload(); await flush();
    await ui.perform('devices', () => Promise.reject(new ApiError('断开', 'Network', 0, true)));
    sources.find(item => item.url.endsWith('/events/status'))!.dispatchEvent(new MessageEvent('status', { data: JSON.stringify(statusFixture()) }));
    complete(jsonResponse({ value: 'old' })); await reload;
    expect(ui.canAcknowledge('devices')).toBe(false);
    ui.acknowledge('devices'); expect(ui.unknowns.value.devices).toHaveLength(1);
    backend.fetcher.mockImplementation(original); await ui.reload();
    expect(ui.unknowns.value.devices).toHaveLength(0);
  });
  it('根据生效开关显示手动参数，不把开关计入预设差异', async () => {
    const backend = mockBackend(); const root = mount(); await flush();
    const panel = section(root, '变声参数');
    const autoBtn = manualOption(panel, 'auto');
    const manualBtn = manualOption(panel, 'manual');
    expect(autoBtn.textContent?.trim()).toBe('自动塑形');
    expect(autoBtn.getAttribute('aria-checked')).toBe('true');
    expect(manualBtn.getAttribute('aria-checked')).toBe('false');
    expect(panel.textContent).not.toContain('L2 已就绪');
    expect(panel.querySelector('input')).toBeNull();
    expect(panel.querySelector('.preset-actions')).toBeNull();
    // 点击已选中的「自动塑形」不发起写请求。
    autoBtn.click(); await flush();
    expect(backend.fetcher.mock.calls.filter(([path, init]) => path === '/api/v1/config' && init?.method === 'PUT')).toHaveLength(0);
    manualBtn.click(); await flush();
    expect(manualBtn.getAttribute('aria-checked')).toBe('true');
    expect(autoBtn.getAttribute('aria-checked')).toBe('false');
    expect(panel.querySelectorAll('input[type=range]')).toHaveLength(4);
    expect(panel.querySelector('.preset-actions.is-visible')).toBeNull();
    backend.snapshot.rvc!.capabilities = ['file'];
    autoBtn.click(); await flush();
    expect(autoBtn.textContent?.trim()).toBe('自动默认');
    expect(autoBtn.getAttribute('aria-checked')).toBe('true');
    expect(manualBtn.getAttribute('aria-checked')).toBe('false');
    expect(panel.querySelector('input')).toBeNull();
    const writes = backend.fetcher.mock.calls.filter(([path, init]) => path === '/api/v1/config' && init?.method === 'PUT');
    expect(writes.map(([, init]) => JSON.parse(String(init?.body)))).toEqual([
      { key: 'rvc.manual_params', value: 'true' }, { key: 'rvc.manual_params', value: 'false' },
    ]);
  });
  it('手动开关被拒绝时保留自动模式', async () => {
    const backend = mockBackend(); const original = backend.fetcher.getMockImplementation()!;
    backend.fetcher.mockImplementation((path, init) => path === '/api/v1/config' && init?.method === 'PUT'
      ? Promise.resolve(errorResponse('InferenceFailed', '切换失败', 500)) : original(path, init));
    const root = mount(); await flush();
    const panel = section(root, '变声参数');
    const manual = manualOption(panel, 'manual');
    manual.click(); await flush();
    expect(manual.getAttribute('aria-checked')).toBe('false');
    expect(panel.textContent).toContain('切换失败');
    expect(panel.textContent).not.toContain('InferenceFailed');
    expect(panel.querySelector('input')).toBeNull();
  });
  it('关闭请求在途时锁定手动输入并取消防抖，明确拒绝则恢复已确认值', async () => {
    const backend = mockBackend(true); const original = backend.fetcher.getMockImplementation()!;
    let reply!: (value: Response) => void;
    backend.fetcher.mockImplementation((path, init) => {
      if (path === '/api/v1/config' && JSON.parse(String(init?.body ?? '{}')).key === 'rvc.manual_params') {
        return new Promise(resolve => { reply = resolve; });
      }
      return original(path, init);
    });
    const root = mount(); await flush();
    const panel = section(root, '变声参数');
    const autoBtn = manualOption(panel, 'auto');
    const manualBtn = manualOption(panel, 'manual');
    const pitch = panel.querySelector<HTMLInputElement>('#param-pitch_shift')!;
    const confirmed = pitch.value;
    pitch.value = '6'; pitch.dispatchEvent(new Event('input', { bubbles: true }));
    pitch.dispatchEvent(new Event('blur')); await nextTick();
    autoBtn.click(); await flush();
    expect(autoBtn.disabled).toBe(true);
    expect(manualBtn.disabled).toBe(true);
    expect(pitch.disabled).toBe(true);
    expect(panel.textContent).toContain('切换中');
    await vi.advanceTimersByTimeAsync(250); await flush();
    const writes = () => backend.fetcher.mock.calls.filter(([path, init]) => path === '/api/v1/config' && init?.method === 'PUT');
    expect(writes().map(([, init]) => JSON.parse(String(init?.body)))).toEqual([{ key: 'rvc.manual_params', value: 'false' }]);
    reply(errorResponse('InferenceFailed', '拒绝关闭', 500)); await flush();
    await vi.advanceTimersByTimeAsync(250); await flush();
    expect(manualBtn.getAttribute('aria-checked')).toBe('true');
    expect(pitch.disabled).toBe(false);
    expect(pitch.value).toBe(confirmed);
    expect(panel.textContent).toContain('拒绝关闭');
    expect(writes()).toHaveLength(1);
  });
  it('关闭应答丢失后刷新拉回生效模式自动解锁，不重发开关或已取消的旋钮写入', async () => {
    const backend = mockBackend(true); const original = backend.fetcher.getMockImplementation()!;
    backend.fetcher.mockImplementation(async (path, init) => {
      if (path === '/api/v1/config' && JSON.parse(String(init?.body ?? '{}')).key === 'rvc.manual_params') {
        await original(path, init);
        throw new TypeError('connection lost after commit');
      }
      return original(path, init);
    });
    const root = mount(); await flush();
    const panel = section(root, '变声参数');
    const pitch = panel.querySelector<HTMLInputElement>('#param-pitch_shift')!;
    pitch.value = '8'; pitch.dispatchEvent(new Event('input', { bubbles: true }));
    const autoBtn = manualOption(panel, 'auto');
    const manualBtn = manualOption(panel, 'manual');
    autoBtn.click(); await flush();
    expect(autoBtn.disabled).toBe(true);
    expect(manualBtn.disabled).toBe(true);
    expect(pitch.disabled).toBe(true);
    expect(root.textContent).toContain('执行结果未知');
    expect([...root.querySelectorAll('button')].some(item => item.textContent?.trim() === '已核对状态')).toBe(false);
    iconButton(root, '刷新').click(); await flush();
    expect(manualBtn.getAttribute('aria-checked')).toBe('false');
    expect(autoBtn.getAttribute('aria-checked')).toBe('true');
    expect(panel.querySelector('input')).toBeNull();
    expect(manualBtn.disabled).toBe(false);
    await vi.advanceTimersByTimeAsync(250); await flush();
    expect(backend.fetcher.mock.calls.filter(([path, init]) => path === '/api/v1/config' && init?.method === 'PUT')).toHaveLength(1);
  });
  it('手动模式与默认预设不同时才显示保存与恢复按钮，操作后隐藏', async () => {
    const backend = mockBackend(true); const root = mount(); await flush();
    const actions = () => root.querySelector('.preset-actions')!;
    expect(actions().classList.contains('is-visible')).toBe(false);
    expect(iconButton(root, '保存为 default 预设').disabled).toBe(true);
    openModelsPage(root, '切换 / 管理'); await nextTick();
    iconButton(root, '切换模型 model-b').click(); await flush();
    expect(backend.fetcher.mock.calls.some(([path, init]) => path === '/api/v1/model' && init?.method === 'PUT')).toBe(true);
    button(root, '返回控制台').click(); await nextTick();
    backend.markPresetDirty(); iconButton(root, '刷新').click(); await flush();
    expect(actions().classList.contains('is-visible')).toBe(true);
    expect(iconButton(root, '保存为 default 预设').disabled).toBe(false);
    expect(iconButton(root, '恢复 default 预设').disabled).toBe(false);
    iconButton(root, '保存为 default 预设').click(); await flush();
    expect(backend.fetcher.mock.calls.some(([path]) => path === '/api/v1/preset/save')).toBe(true);
    expect(actions().classList.contains('is-visible')).toBe(false);
    backend.markPresetDirty(); iconButton(root, '刷新').click(); await flush();
    iconButton(root, '恢复 default 预设').click(); await flush();
    expect(backend.fetcher.mock.calls.some(([path]) => path === '/api/v1/preset/use')).toBe(true);
    expect(actions().classList.contains('is-visible')).toBe(false);
  });
  it('显示增强故障并请求重启增强进程，工程遥测收拢至 INFO 面板', async () => {
    const restart = vi.fn();
    const base = statusFixture();
    const status = statusSchema.parse({ ...base, processes: { ...base.processes, enhance: { ...base.processes.pre, state: 'running' } }, enhance: { backend: 'test', frames_in: 3, frames_out: 2, sessions: 1, algorithm_delay_samples: 64, last_error: '故障' } });
    const root = mount(defineComponent({ render: () => h(SystemPanel, { status, connected: true, busy: false, onRestart: restart }) }));
    expect(root.textContent).toContain('故障');
    expect(root.textContent).not.toContain('增强后端：');
    expect(root.textContent).not.toContain('GPU 占用：');
    root.querySelector<HTMLButtonElement>('[aria-label="重启 enhance"]')!.click();
    expect(restart).toHaveBeenCalledWith('enhance');
  });
  it('实际路由与请求意图分开显示，不在浏览器编排播放设备', async () => {
    const backend = mockBackend(); const root = mount(); await flush();
    const routeGroup = root.querySelector('#system-route')!;
    expect(routeGroup.getAttribute('role')).toBe('radiogroup');
    expect(routeButton(root, 'direct').getAttribute('aria-checked')).toBe('true');
    // 点击已选中的模式不触发写请求。
    routeButton(root, 'direct').click(); await flush();
    expect(backend.fetcher.mock.calls.filter(([, init]) => init?.method && init.method !== 'GET')).toHaveLength(0);
    routeButton(root, 'rvc').click(); await flush();
    expect(backend.snapshot.output_mode?.requested).toBe('rvc'); expect(backend.snapshot.output_mode?.applied).toBeNull();
    expect(routeButton(root, 'rvc').getAttribute('aria-checked')).toBe('true');
    expect(routeButton(root, 'direct').getAttribute('aria-checked')).toBe('false');
    const routeCardText = section(root, '路由').textContent ?? '';
    expect(routeCardText).not.toContain('实际：变声');
    const stack = toastStack()!;
    expect(stack.parentElement).toBe(document.body);
    expect(stack.textContent).toContain('正在切换至变声 · 切换路由中');
    expect(stack.querySelector('.toast-progress .m3-progress-indeterminate')).not.toBeNull();
    const writes = backend.fetcher.mock.calls.filter(([, init]) => init?.method && init.method !== 'GET');
    expect(writes).toHaveLength(1); expect(writes[0][0]).toBe('/api/v1/mode');
  });
  it('路由被拒绝后选择器恢复后端已确认值', async () => {
    const backend = mockBackend(); const original = backend.fetcher.getMockImplementation()!;
    backend.fetcher.mockImplementation((path, init) => path === '/api/v1/mode'
      ? Promise.resolve(errorResponse('NotReady', '模型未就绪', 409)) : original(path, init));
    const root = mount(); await flush();
    routeButton(root, 'rvc').click(); await flush();
    expect(root.textContent).toContain('模型未就绪'); expect(root.textContent).not.toContain('NotReady：');
    expect(routeButton(root, 'direct').getAttribute('aria-checked')).toBe('true');
    expect(routeButton(root, 'rvc').getAttribute('aria-checked')).toBe('false');
  });
  it('迟到的状态查询错误不能覆盖较新的 SSE 成功状态', async () => {
    const backend = mockBackend(); const original = backend.fetcher.getMockImplementation()!;
    let complete!: (value: Response) => void;
    backend.fetcher.mockImplementation((path, init) => path === '/api/v1/status'
      ? new Promise<Response>(resolve => { complete = resolve; }) : original(path, init));
    const root = mount(); await flush();
    const source = sources.find(item => item.url.endsWith('/events/status'))!;
    source.dispatchEvent(new MessageEvent('status', { data: JSON.stringify(statusFixture()) })); await nextTick();
    complete(errorResponse('UpstreamUnavailable', '过期的查询错误', 503)); await flush();
    expect(root.textContent).not.toContain('过期的查询错误'); expect(root.querySelector('[data-service="pre"][data-state="running"]')).not.toBeNull();
    expect(routeButtons(root).every(btn => !btn.disabled)).toBe(true);
  });
  it('静音被拒绝后复选框仍显示后端实际值', async () => {
    const backend = mockBackend(); const original = backend.fetcher.getMockImplementation()!;
    backend.fetcher.mockImplementation((path, init) => path === '/api/v1/mute'
      ? Promise.resolve(errorResponse('NotReady', '处理器不可达', 409)) : original(path, init));
    const root = mount(); await flush();
    const mute = section(root, '设备').querySelector<HTMLInputElement>('input[type=checkbox]')!;
    mute.click(); await flush();
    expect(root.textContent).toContain('处理器不可达');
    expect(root.textContent).not.toContain('NotReady：');
    expect(mute.checked).toBe(false); expect(backend.snapshot.mute).toBe(false);
  });
  it('静音后只经 HTTP 确认状态，不重拉资源列表，也不闪成未知', async () => {
    const backend = mockBackend(); const root = mount(); await flush();
    const services = section(root, '服务');
    const flashes: unknown[] = [];
    const observer = new MutationObserver(() => { flashes.push(services.textContent); });
    observer.observe(services, { subtree: true, childList: true, characterData: true });
    backend.fetcher.mockClear();
    const mute = section(root, '设备').querySelector<HTMLInputElement>('input[type=checkbox]')!;
    mute.click(); await flush(); observer.disconnect();
    expect(backend.fetcher.mock.calls.map(([path]) => path)).toEqual(['/api/v1/mute', '/api/v1/health', '/api/v1/status']);
    expect(mute.checked).toBe(true);
    expect(flashes).toEqual([]);
  });
  it('参数写入后重读状态与预设，不重拉模型与设备列表', async () => {
    const backend = mockBackend(true); const root = mount(); await flush();
    const input = root.querySelector<HTMLInputElement>('#param-pitch_shift')!;
    input.value = '3'; input.dispatchEvent(new Event('input', { bubbles: true }));
    backend.fetcher.mockClear();
    await vi.advanceTimersByTimeAsync(250); await flush();
    expect(backend.fetcher.mock.calls.map(([path]) => path)).toEqual(['/api/v1/config', '/api/v1/health', '/api/v1/status', '/api/v1/preset']);
    expect(input.value).toBe('3');
  });
  it('写入只锁本控件：设备设置进行中，其他控件的写入照常可用', async () => {
    const backend = mockBackend(true); const original = backend.fetcher.getMockImplementation()!;
    let finish!: () => void;
    backend.fetcher.mockImplementation((path, init) => path === '/api/v1/devices/use' && init?.method === 'PUT'
      ? new Promise<Response>(resolve => { finish = () => resolve(original(path, init)); }) : original(path, init));
    const root = mount(); await flush();
    const select = root.querySelector<HTMLSelectElement>('#device-capture')!;
    select.value = 'mic-b'; select.dispatchEvent(new Event('change', { bubbles: true })); await nextTick();
    const devButtons = [
      iconButton(section(root, '设备'), '设置输入设备'),
      iconButton(section(root, '设备'), '设置输出设备'),
      iconButton(section(root, '设备'), '降低软件增益'),
      iconButton(section(root, '设备'), '提高软件增益'),
    ];
    iconButton(section(root, '设备'), '设置输入设备').click(); await flush();
    expect(devButtons.map(item => item.disabled)).toEqual([true, true, true, true]);
    expect(root.querySelector<HTMLSelectElement>('#device-playback')!.disabled).toBe(true);
    const others = [button(root, '启动系统'), iconButton(root, '暂停队列'), routeButton(root, 'rvc'),
      root.querySelector<HTMLInputElement>('#param-pitch_shift')!, section(root, '设备').querySelector<HTMLInputElement>('input[type=checkbox]')!];
    expect(others.map(item => (item as HTMLButtonElement).disabled)).toEqual([false, false, false, false, false]);
    finish(); await flush();
    expect(devButtons.map(item => item.disabled)).toEqual([false, false, false, false]);
  });
  it('其他控件的写入结果未知时，重新发起本控件的确认读取并在新状态拉回后自动解锁幂等锁', async () => {
    const backend = mockBackend(); const original = backend.fetcher.getMockImplementation()!;
    let holdStatus = false; let finish!: (value: Response) => void;
    backend.fetcher.mockImplementation((path, init) => {
      if (path === '/api/v1/status' && holdStatus) { holdStatus = false; return new Promise<Response>(resolve => { finish = resolve; }); }
      if (path === '/api/v1/mute') return Promise.resolve(errorResponse('GatewayTimeout', '网关超时', 504));
      return original(path, init);
    });
    const root = mount(); await flush(); backend.fetcher.mockClear(); holdStatus = true;
    const select = root.querySelector<HTMLSelectElement>('#device-capture')!;
    select.value = 'mic-b'; select.dispatchEvent(new Event('change', { bubbles: true })); await nextTick();
    iconButton(section(root, '设备'), '设置输入设备').click(); await flush();
    section(root, '设备').querySelector<HTMLInputElement>('input[type=checkbox]')!.click(); await flush();
    expect(root.textContent).toContain('执行结果未知');
    finish(jsonResponse(statusFixture())); await flush();
    await vi.advanceTimersByTimeAsync(300); await flush();
    expect(backend.fetcher.mock.calls.filter(([path]) => path === '/api/v1/status')).toHaveLength(2);
    expect(root.textContent).not.toContain('执行结果未知');
  });
  it('内容相同的状态推送不改动 DOM，数值变化只改对应文本', async () => {
    mockBackend(); const root = mount(); await flush();
    const source = sources.find(item => item.url.endsWith('/events/status'))!;
    // 首个事件把推送状态从 connecting 切到 online，属于连接状态变化，不计入。
    source.dispatchEvent(new MessageEvent('status', { data: JSON.stringify(statusFixture()) })); await nextTick();
    // 在变动发生时记录元素与内容，便于断言“只有对应文本变化”。
    // 整体替换状态对象的回归只会表现为表单控件被改写 value 属性，不产生文本变化，所以 valueWrites 是主要的捕获点。
    const touched: string[] = []; const valueWrites: string[] = [];
    const observer = new MutationObserver(items => {
      for (const item of items) {
        const target = item.target as Element;
        const text = (item.target.textContent ?? '').trim().slice(0, 40);
        if (item.type === 'attributes' && item.attributeName === 'value') valueWrites.push(target.parentElement?.id ?? target.tagName);
        else if (item.type === 'attributes') touched.push(`${target.tagName}.${item.attributeName}`);
        else if (item.type === 'characterData') touched.push(`${target.parentElement?.tagName}:${text}`);
        else {
          const text = (node: Node) => node.nodeType === 8 ? '' : (node.textContent ?? '').trim().slice(0, 40);
          for (const node of item.addedNodes) if (text(node)) touched.push(`+${text(node)}`);
          for (const node of item.removedNodes) if (text(node)) touched.push(`-${text(node)}`);
        }
      }
    });
    observer.observe(root, { subtree: true, attributes: true, childList: true, characterData: true });
    const push = (value: ReturnType<typeof statusFixture>) => source.dispatchEvent(new MessageEvent('status', { data: JSON.stringify(value) }));
    const base = statusFixture();
    push(statusFixture()); await nextTick();
    expect([touched, valueWrites]).toEqual([[], []]);
    push({ ...base, hw: { ...base.hw!, cpu_percent: 99 } }); await nextTick();
    expect(touched.splice(0)).toEqual(['+99%', '-12%']);
    push({ ...base, hw: { ...base.hw!, cpu_percent: 99 }, rvc: { ...base.rvc!, frames_in: 7, inference_ms_p95: 12.34 } }); await nextTick();
    observer.disconnect();
    expect(touched).toEqual(['P:RVC model-a · idle · 7/0 帧 · 丢弃 0', '+> 推理 P95：12.3 ms']);
    expect(valueWrites).toEqual([]);
  });
  it('daemon 停止后页面和启动操作仍在，停止不伪装成健康', async () => {
    mockBackend(); const root = mount(); await flush();
    button(root, '停止系统').click(); await flush();
    const banner = root.querySelector('[aria-label="系统连接状态"]')!;
    expect(banner.textContent).toContain('后台控制服务未启动');
    expect(toastStack()?.textContent ?? '').not.toContain('后台控制服务未启动');
    expect(root.textContent).toContain('API 在线');
    expect(button(root, '停止系统').disabled).toBe(true);
    button(root, '启动系统').click(); await flush(); expect(root.querySelector('[data-service="pre"][data-state="running"]')).not.toBeNull();
  });
  it('选择文件后直接开始转换，不要求切换模式，受理不显示完成', async () => {
    const backend = mockBackend(); const root = mount(); await flush();
    pickFile(section(root, '文件转换'), 'sample.wav'); await flush();
    const files = section(root, '文件转换');
    expect(toastStack()?.textContent).toContain('已加入转换队列：sample.wav');
    expect(root.textContent).not.toContain('job-new');
    expect(files.textContent).toContain('排队中'); expect(files.textContent).not.toContain('已完成');
    expect(backend.fetcher.mock.calls.some(([path]) => path === '/api/v1/route' || path === '/api/v1/mode')).toBe(false);
    expect(files.querySelector<HTMLInputElement>('input[type=file]')!.files!.length).toBe(0);
  });
  it('提交结果未知时不重复提交，核对后才可继续', async () => {
    const backend = mockBackend(); backend.failSubmit(); const root = mount(); await flush();
    const files = section(root, '文件转换');
    pickFile(files, 'sample.wav'); await flush();
    expect(files.textContent).toContain('执行结果未知');
    await vi.advanceTimersByTimeAsync(3000); await flush();
    expect(files.textContent).toContain('执行结果未知');
    expect(iconButton(files, '暂停队列').disabled).toBe(true);
    // 结果未知期间再次选择文件不再提交
    pickFile(files, 'second.wav'); await flush();
    expect(backend.fetcher.mock.calls.filter(([path, init]) => path === '/api/v1/files' && init?.method === 'POST')).toHaveLength(1);
    button(files, '已核对队列').click(); await nextTick();
    expect(iconButton(files, '暂停队列').disabled).toBe(false);
    pickFile(files, 'third.wav'); await flush();
    expect(backend.fetcher.mock.calls.filter(([path, init]) => path === '/api/v1/files' && init?.method === 'POST')).toHaveLength(2);
  });
  it('提交未知前发出的队列查询不能解锁核对按钮', async () => {
    const backend = mockBackend(); const root = mount(); await flush();
    const original = backend.fetcher.getMockImplementation()!; let delayRead = true;
    let finishOldRead!: (value: Response) => void;
    backend.fetcher.mockImplementation((path, init) => {
      if (path === '/api/v1/files' && (init?.method ?? 'GET') === 'GET' && delayRead) {
        delayRead = false;
        return new Promise<Response>(resolve => { finishOldRead = resolve; });
      }
      return original(path, init);
    });
    const files = section(root, '文件转换');
    iconButton(files, '刷新').click(); await flush(); expect(finishOldRead).toBeTypeOf('function');
    backend.failSubmit(); pickFile(files, 'sample.wav'); await flush();
    expect(button(files, '已核对队列').disabled).toBe(true);
    finishOldRead(jsonResponse({ jobs: [], paused: false })); await flush();
    expect(button(files, '已核对队列').disabled).toBe(true);
    await vi.advanceTimersByTimeAsync(3000); await flush();
    expect(button(files, '已核对队列').disabled).toBe(false);
    expect(iconButton(files, '暂停队列').disabled).toBe(true);
  });
  it('调节参数后自动应用，合并连点，写入在途时输入不被状态推送覆盖', async () => {
    const backend = mockBackend(true); const original = backend.fetcher.getMockImplementation()!;
    let finish!: () => void;
    backend.fetcher.mockImplementation((path, init) => path === '/api/v1/config' && init?.method === 'PUT'
      ? new Promise<Response>(resolve => { finish = () => resolve(original(path, init)); }) : original(path, init));
    const root = mount(); await flush();
    const input = root.querySelector<HTMLInputElement>('#param-pitch_shift')!;
    const configured = () => backend.fetcher.mock.calls.filter(([path, init]) => path === '/api/v1/config' && init?.method === 'PUT');
    input.value = '2'; input.dispatchEvent(new Event('input', { bubbles: true }));
    await vi.advanceTimersByTimeAsync(80);
    input.value = '3'; input.dispatchEvent(new Event('input', { bubbles: true }));
    await vi.advanceTimersByTimeAsync(250); await flush();
    expect(configured()).toHaveLength(1);
    expect(JSON.parse(configured()[0][1]!.body as string)).toEqual({ key: 'rvc.pitch_shift', value: '3' });
    sources.find(item => item.url.endsWith('/events/status'))!.dispatchEvent(new MessageEvent('status', { data: JSON.stringify(backend.snapshot) })); await nextTick();
    expect(input.value).toBe('3');
    finish(); await flush();
    expect(input.value).toBe('3'); expect(backend.snapshot.rvc_params!.pitch_shift).toBe(3);
  });
  it('参数确认前禁用预设操作，确认后恢复可用', async () => {
    const backend = mockBackend(true); const root = mount(); await flush();
    backend.markPresetDirty(); iconButton(root, '刷新').click(); await flush();
    const input = root.querySelector<HTMLInputElement>('#param-pitch_shift')!;
    input.value = '3'; input.dispatchEvent(new Event('input', { bubbles: true })); await nextTick();
    expect(iconButton(root, '保存为 default 预设').disabled).toBe(true);
    expect(iconButton(root, '恢复 default 预设').disabled).toBe(true);
    await vi.advanceTimersByTimeAsync(250); await flush();
    expect(iconButton(root, '保存为 default 预设').disabled).toBe(false);
    expect(iconButton(root, '恢复 default 预设').disabled).toBe(false);
    expect(backend.snapshot.rvc_params!.pitch_shift).toBe(3);
  });
  it('参数写入被拒绝只回滚该项，不影响其他尚未提交的输入', async () => {
    const backend = mockBackend(true); const original = backend.fetcher.getMockImplementation()!;
    backend.fetcher.mockImplementation((path, init) => path === '/api/v1/config' && init?.method === 'PUT' && String(init.body).includes('pitch_shift')
      ? Promise.resolve(errorResponse('InvalidArgument', '音高超出范围', 400)) : original(path, init));
    const root = mount(); await flush();
    const pitch = root.querySelector<HTMLInputElement>('#param-pitch_shift')!;
    const index = root.querySelector<HTMLInputElement>('#param-index_rate')!;
    pitch.value = '6'; pitch.dispatchEvent(new Event('input', { bubbles: true }));
    await vi.advanceTimersByTimeAsync(80);
    index.value = '90'; index.dispatchEvent(new Event('input', { bubbles: true }));
    // 只让音高那次写入发生并被拒绝；索引比例仍在挂起，错误横幅可见。
    await vi.advanceTimersByTimeAsync(130); await flush();
    expect(section(root, '变声参数').textContent).toContain('音高超出范围');
    expect(section(root, '变声参数').textContent).not.toContain('InvalidArgument：');
    expect(pitch.value).toBe('0');
    expect(index.value).toBe('90');
    await vi.advanceTimersByTimeAsync(150); await flush();
    expect(backend.snapshot.rvc_params!.index_rate).toBe(0.9);
  });
  it('设备切换默认走热切换 PUT /devices/use，与基线不同时显示「设为默认」并可写回基线', async () => {
    const backend = mockBackend(); const root = mount(); await flush();
    const panel = section(root, '设备');
    expect([...panel.querySelectorAll('button')].some(item => item.textContent?.trim() === '设为默认')).toBe(false);
    backend.fetcher.mockClear();
    const select = root.querySelector<HTMLSelectElement>('#device-capture')!;
    select.value = 'mic-b'; select.dispatchEvent(new Event('change', { bubbles: true })); await nextTick();
    iconButton(panel, '设置输入设备').click(); await flush();
    // 1. 热切换调用 PUT /api/v1/devices/use，不重启 pre、不重拉设备/模型/基线列表，立即生效并提示。
    expect(backend.fetcher.mock.calls.map(([path]) => path)).toEqual(['/api/v1/devices/use', '/api/v1/health', '/api/v1/status']);
    expect(backend.fetcher.mock.calls.some(([path]) => path === '/api/v1/services/pre/restart')).toBe(false);
    expect(toastStack()?.textContent).toContain('已切换输入设备：麦克风 B');
    expect(panel.textContent).toContain('当前仅临时生效');
    expect(panel.textContent).not.toContain('REALTIME');
    expect(panel.textContent).not.toContain('实际：');
    // 2. 与已保存基线不同，显示「设为默认」按钮；点击后写 PUT /api/v1/config 保存基线并按 restart_required 重启 pre。
    const saveDefault = button(panel, '设为默认');
    backend.fetcher.mockClear();
    saveDefault.click(); await flush();
    expect(backend.fetcher.mock.calls.some(([path, init]) =>
      path === '/api/v1/config' && init?.method === 'PUT'
      && init.body === JSON.stringify({ key: 'pre.capture_device', value: 'mic-b' }),
    )).toBe(true);
    expect(backend.fetcher.mock.calls.some(([path]) => path === '/api/v1/services/pre/restart')).toBe(true);
    expect(backend.fetcher.mock.calls.some(([path]) => path === '/api/v1/devices' || path === '/api/v1/models')).toBe(false);
    expect(panel.textContent).not.toContain('当前仅临时生效');
    expect(panel.textContent).toContain('待重启');
    expect([...panel.querySelectorAll('button')].some(item => item.textContent?.trim() === '设为默认')).toBe(false);
  });
  it('状态推送中断立即禁止业务写入，保留查询错误', async () => {
    mockBackend(); const root = mount(); await flush();
    const source = sources.find(item => item.url.endsWith('/events/status'))!;
    source.onerror?.(new Event('error')); await nextTick();
    expect(routeButtons(root).every(btn => btn.disabled)).toBe(true);
    expect(section(root, '服务').textContent).toContain('未连接');
  });
  it('没有适配器时显示未连接，不填入模拟状态', async () => {
    vi.stubGlobal('fetch', vi.fn().mockResolvedValue(new Response('<html>Vite</html>')));
    const root = mount(); await flush();
    const banner = root.querySelector('[aria-label="系统连接状态"]')!;
    expect(banner.textContent).toContain('服务没有返回 JSON 响应');
    expect(banner.querySelectorAll('.alert-box')).toHaveLength(1);
    expect(toastStack()?.querySelectorAll('.toast')).toHaveLength(0);
    expect(root.textContent).toContain('CPU —'); expect(root.querySelector('[data-service="pre"]')?.getAttribute('data-state')).toBe('unknown');
  });
  it('错误按控件归属展示在对应卡片内，且可手动关闭', async () => {
    const backend = mockBackend(); const original = backend.fetcher.getMockImplementation()!;
    backend.fetcher.mockImplementation((path, init) => {
      if (path === '/api/v1/mute') return Promise.resolve(errorResponse('NotReady', '静音拒绝', 409));
      if (path === '/api/v1/model') return Promise.resolve(errorResponse('NotLoaded', '模型损坏', 409));
      return original(path, init);
    });
    const root = mount(); await flush();
    section(root, '设备').querySelector<HTMLInputElement>('input[type=checkbox]')!.click(); await flush();
    expect(section(root, '设备').textContent).toContain('静音拒绝');
    expect(section(root, '设备').textContent).not.toContain('NotReady：');
    expect(section(root, '路由').textContent).not.toContain('静音拒绝');
    openModelsPage(root, '切换 / 管理'); await nextTick();
    iconButton(root, '切换模型 model-b').click(); await flush();
    expect(section(root, '变声音色与模型管理').textContent).toContain('模型损坏');
    expect(section(root, '变声音色与模型管理').textContent).not.toContain('NotLoaded：');
    button(root, '返回控制台').click(); await nextTick();
    expect(section(root, '变声音色').textContent).toContain('模型损坏');
    expect(section(root, '路由').textContent).not.toContain('模型损坏');
    iconButton(section(root, '变声音色'), '关闭提示').click();
    await vi.advanceTimersByTimeAsync(300); await flush();
    expect(section(root, '变声音色').textContent).not.toContain('模型损坏');
  });
  it('参数失焦仍等待防抖；改回原值清除脏状态并恢复预设按钮', async () => {
    const backend = mockBackend(true); const root = mount(); await flush();
    backend.markPresetDirty(); iconButton(root, '刷新').click(); await flush();
    const input = root.querySelector<HTMLInputElement>('#param-pitch_shift')!;
    input.value = '4'; input.dispatchEvent(new Event('input', { bubbles: true }));
    const beforeBlur = backend.snapshot.rvc_params!.pitch_shift;
    input.dispatchEvent(new Event('blur')); await flush();
    expect(backend.snapshot.rvc_params!.pitch_shift).toBe(beforeBlur);
    await vi.advanceTimersByTimeAsync(250); await flush();
    expect(backend.snapshot.rvc_params!.pitch_shift).toBe(4);
    input.value = '6'; input.dispatchEvent(new Event('input', { bubbles: true })); await nextTick();
    expect(iconButton(root, '保存为 default 预设').disabled).toBe(true);
    input.value = '4'; input.dispatchEvent(new Event('input', { bubbles: true }));
    await vi.advanceTimersByTimeAsync(250); await flush();
    expect(iconButton(root, '保存为 default 预设').disabled).toBe(false);
    button(section(root, '变声参数'), '+12').click();
    await vi.advanceTimersByTimeAsync(250); await flush();
    expect(backend.snapshot.rvc_params!.pitch_shift).toBe(12);
  });
  it('参数滑块使用正百分比与半音边界，快捷按钮合并防抖写回', async () => {
    const backend = mockBackend(true); const root = mount(); await flush();
    const panel = section(root, '变声参数');
    const protect = panel.querySelector<HTMLInputElement>('#param-protect')!;
    const index = panel.querySelector<HTMLInputElement>('#param-index_rate')!;
    const rms = panel.querySelector<HTMLInputElement>('#param-rms_mix_rate')!;
    const pitch = panel.querySelector<HTMLInputElement>('#param-pitch_shift')!;
    expect([protect.type, index.type, rms.type, pitch.type]).toEqual(['range', 'range', 'range', 'range']);
    expect(protect.step).toBe('1'); expect(protect.min).toBe('0'); expect(protect.max).toBe('100');
    expect(index.step).toBe('1'); expect(index.min).toBe('0'); expect(index.max).toBe('100');
    expect(rms.step).toBe('1'); expect(rms.min).toBe('0'); expect(rms.max).toBe('100');
    expect(pitch.step).toBe('1'); expect(pitch.min).toBe('-12'); expect(pitch.max).toBe('12');
    expect(pitch.getAttribute('aria-valuetext')).toBe('0 半音');
    expect(index.getAttribute('aria-valuetext')).toBe('0%');
    expect(protect.getAttribute('aria-valuetext')).toBe('34%');
    expect(rms.getAttribute('aria-valuetext')).toBe('0%');
    expect(panel.querySelector('[data-param-readout="protect"]')!.classList.contains('tabular-nums')).toBe(true);
    expect(panel.querySelector('label[for="param-protect"]')?.textContent).toBe('清辅音保护');
    expect(panel.querySelector('label[for="param-rms_mix_rate"]')?.textContent).toBe('原声响度跟随');

    button(panel, '-12').click(); await nextTick();
    expect(pitch.value).toBe('-12');
    expect(panel.querySelector('[data-param-readout="pitch_shift"]')!.textContent).toBe('-12 半音');
    await vi.advanceTimersByTimeAsync(80);
    button(panel, '+12').click(); await nextTick();
    await vi.advanceTimersByTimeAsync(250); await flush();
    const pitchWrites = backend.fetcher.mock.calls.filter(([path, init]) => path === '/api/v1/config' && init?.method === 'PUT' && String(init.body).includes('pitch_shift'));
    expect(pitchWrites).toHaveLength(1);
    expect(JSON.parse(String(pitchWrites[0][1]!.body))).toEqual({ key: 'rvc.pitch_shift', value: '12' });
    expect(backend.snapshot.rvc_params!.pitch_shift).toBe(12);
    button(panel, '0').click();
    await vi.advanceTimersByTimeAsync(250); await flush();
    expect(backend.snapshot.rvc_params!.pitch_shift).toBe(0);
  });
  it('左侧模型区仅展示当前角色，进入独立模型页后高亮当前角色且刷新不丢失搜索词', async () => {
    mockBackend();
    const root = mount(); await flush();
    expect(root.querySelector('#model-select')).toBeNull();
    expect(root.querySelector('header.app-header [role="tablist"]')).toBeNull();
    expect(root.querySelector('.workspace > #sec-voice')).not.toBeNull();
    expect(root.querySelectorAll('[data-model-id]')).toHaveLength(0);
    expect(section(root, '变声音色').textContent).toContain('星野示例');
    expect(section(root, '变声音色').textContent).not.toContain('晴空男声');

    openModelsPage(root, '切换 / 管理'); await nextTick();
    expect(iconButton(root, '切换模型 model-a').disabled).toBe(true);
    expect(iconButton(root, '切换模型 model-b').disabled).toBe(false);
    const search = root.querySelector<HTMLInputElement>('#model-search')!;
    search.value = '晴空'; search.dispatchEvent(new Event('input', { bubbles: true })); await nextTick();
    expect(root.querySelectorAll('[data-model-id]')).toHaveLength(1);
    iconButton(root, '刷新').click(); await flush();
    expect(search.value).toBe('晴空');
    expect(root.querySelectorAll('[data-model-id]')).toHaveLength(1);
  });
  it('日志快速切换服务时忽略过期的旧请求结果', async () => {
    const backend = mockBackend(); const original = backend.fetcher.getMockImplementation()!;
    let resolveRvc!: (value: Response) => void;
    backend.fetcher.mockImplementation((path, init) => {
      if (path === '/api/v1/logs?name=rvc') return new Promise<Response>(resolve => { resolveRvc = resolve; });
      return original(path, init);
    });
    const root = mount(); await flush();
    const details = root.querySelector('details')!;
    details.open = true; details.dispatchEvent(new Event('toggle')); await flush();
    const select = details.querySelector<HTMLSelectElement>('#log-service')!;
    select.value = 'pre'; select.dispatchEvent(new Event('change')); await flush();
    expect(details.querySelector('pre')!.textContent).toContain('pre 日志第一行');
    resolveRvc(jsonResponse({ name: 'rvc', tail: '迟到的 rvc 日志' })); await flush();
    expect(details.querySelector('pre')!.textContent).toContain('pre 日志第一行');
    expect(details.querySelector('pre')!.textContent).not.toContain('迟到的 rvc 日志');
  });
  it('操作通知支持 M3 倒计时消隐、悬停暂停与手动关闭', async () => {
    const backend = mockBackend(true); const root = mount(); await flush();
    backend.markPresetDirty(); iconButton(root, '刷新').click(); await flush();
    iconButton(root, '保存为 default 预设').click(); await flush();
    const toast = () => toastStack()?.querySelector('.toast-info') ?? null;
    expect(toast()?.textContent).toContain('已保存为默认参数');
    expect(toast()?.querySelector('.m3-progress-countdown')).not.toBeNull();

    // 悬停期间暂停倒计时，离开后继续并在剩余时间后消隐。
    await vi.advanceTimersByTimeAsync(2000); await flush();
    toast()!.dispatchEvent(new MouseEvent('mouseenter')); await nextTick();
    expect(toast()?.querySelector('.m3-progress.is-paused')).not.toBeNull();
    await vi.advanceTimersByTimeAsync(4000); await flush();
    expect(toast()?.textContent).toContain('已保存为默认参数');
    toast()!.dispatchEvent(new MouseEvent('mouseleave')); await nextTick();
    await vi.advanceTimersByTimeAsync(1800); await flush();
    expect(toast()).toBeNull();

    // 支持手动关闭。
    backend.markPresetDirty(); iconButton(root, '刷新').click(); await flush();
    iconButton(root, '恢复 default 预设').click(); await flush();
    expect(toast()?.textContent).toContain('已恢复默认参数');
    iconButton(toastStack()!, '关闭通知').click();
    await vi.advanceTimersByTimeAsync(300); await flush();
    expect(toast()).toBeNull();
  });
  it('无本地主题存储时保留首屏检测到的暗色主题', async () => {
    mockBackend();
    document.documentElement.dataset.theme = 'dark';
    mount(); await flush();
    expect(document.documentElement.dataset.theme).toBe('dark');
  });
  it('参数前次写入在途时改回原值仍排队写回，不被在途结果覆盖', async () => {
    const backend = mockBackend(true); const original = backend.fetcher.getMockImplementation()!;
    let finishFirst!: () => void;
    let firstHeld = true;
    backend.fetcher.mockImplementation((path, init) => {
      if (path === '/api/v1/config' && init?.method === 'PUT' && firstHeld) {
        firstHeld = false;
        return new Promise<Response>(resolve => { finishFirst = () => resolve(original(path, init)); });
      }
      return original(path, init);
    });
    const root = mount(); await flush();
    const input = root.querySelector<HTMLInputElement>('#param-pitch_shift')!;
    input.value = '4'; input.dispatchEvent(new Event('input', { bubbles: true }));
    await vi.advanceTimersByTimeAsync(250); await flush();
    input.value = '0'; input.dispatchEvent(new Event('input', { bubbles: true }));
    await vi.advanceTimersByTimeAsync(250); await flush();
    finishFirst(); await flush();
    expect(backend.snapshot.rvc_params!.pitch_shift).toBe(0);
    expect(input.value).toBe('0');
  });
  it('日志切换服务期间先清空旧服务内容，不继续展示过期日志', async () => {
    const backend = mockBackend(); const original = backend.fetcher.getMockImplementation()!;
    let resolvePre!: (value: Response) => void;
    backend.fetcher.mockImplementation((path, init) => path === '/api/v1/logs?name=pre'
      ? new Promise<Response>(resolve => { resolvePre = resolve; }) : original(path, init));
    const root = mount(); await flush();
    const details = root.querySelector('details')!;
    details.open = true; details.dispatchEvent(new Event('toggle')); await flush();
    expect(details.querySelector('pre')!.textContent).toContain('rvc 日志第一行');
    const select = details.querySelector<HTMLSelectElement>('#log-service')!;
    select.value = 'pre'; select.dispatchEvent(new Event('change')); await nextTick();
    expect(details.querySelector('pre')!.textContent).toContain('正在读取日志');
    expect(details.querySelector('pre')!.textContent).not.toContain('rvc 日志第一行');
    resolvePre(jsonResponse({ name: 'pre', tail: 'pre 最新日志' })); await flush();
    expect(details.querySelector('pre')!.textContent).toContain('pre 最新日志');
  });
  it('无左侧翻译播报卡片，播报设置仅在翻译播报时显示且无占位文案', async () => {
    mockBackend(); const root = mount(); await flush();
    expect(root.querySelector('section[aria-label="翻译播报"]')).toBeNull();
    expect(root.querySelector('section[aria-label="播报设置"]')).toBeNull();
    routeButton(root, 'rvc').click(); await flush();
    expect(root.querySelector('section[aria-label="播报设置"]')).toBeNull();
    routeButton(root, 'broadcast').click(); await flush();
    const panel = section(root, '播报设置');
    expect(panel.textContent).toContain('开启中');
    expect(panel.textContent).toContain('清除播报队列');
    expect(panel.textContent).toContain('播报队列');
    expect(panel.textContent).not.toMatch(/敬请期待|即将|暂未/);
    const stream = sources.find(item => item.url.endsWith('/events/status'))!;
    const applied = statusFixture();
    applied.output_mode = { requested: 'broadcast', applied: 'broadcast', phase: 'applied', last_error: null };
    applied.bridge!.speech_enabled = true;
    stream.dispatchEvent(new MessageEvent('status', { data: JSON.stringify(applied) })); await nextTick();
    expect(section(root, '播报设置').textContent).toContain('播报中');
    routeButton(root, 'direct').click(); await flush();
    await vi.advanceTimersByTimeAsync(300); await flush();
    expect(root.querySelector('section[aria-label="播报设置"]')).toBeNull();
  });
  it('清除播报队列调用 POST /api/v1/speech/clear 并保持播报与托管模式', async () => {
    const backend = mockBackend();
    backend.snapshot.output_mode = { requested: 'broadcast', applied: 'broadcast', phase: 'applied', last_error: null };
    backend.snapshot.bridge!.speech_enabled = true;
    backend.snapshot.bridge!.speech_queue_depth = 3;
    const root = mount(); await flush();
    expect(section(root, '播报设置').textContent).toContain('播报队列 3');
    button(section(root, '播报设置'), '清除播报队列').click(); await flush();
    const writes = backend.fetcher.mock.calls.filter(([, init]) => init?.method && init.method !== 'GET');
    expect(writes.map(([path]) => path)).toContain('/api/v1/speech/clear');
    expect(writes.some(([path]) => path === '/api/v1/speech/stop' || path === '/api/v1/speech')).toBe(false);
    expect(backend.snapshot.bridge!.speech_enabled).toBe(true);
    expect(backend.snapshot.bridge!.speech_queue_depth).toBe(0);
    expect(root.querySelector('section[aria-label="播报设置"]')).not.toBeNull();
  });
  it('路由卡内独立翻译开关切换 PUT /api/v1/translate 并在播报设置提示状态', async () => {
    const backend = mockBackend();
    backend.snapshot.output_mode = { requested: 'broadcast', applied: 'broadcast', phase: 'applied', last_error: null };
    backend.snapshot.bridge!.speech_enabled = true;
    const root = mount(); await flush();
    const toggle = section(root, '路由').querySelector<HTMLButtonElement>('.translate-toggle')!;
    expect(toggle.getAttribute('aria-pressed')).toBe('true');
    toggle.click(); await flush();
    const writes = backend.fetcher.mock.calls.filter(([path, init]) => path === '/api/v1/translate' && init?.method === 'PUT');
    expect(writes).toHaveLength(1);
    expect(writes[0][1]!.body).toBe('{"enabled":false}');
    expect(toggle.getAttribute('aria-pressed')).toBe('false');
    expect(toggle.textContent).toContain('已关闭');
    expect(section(root, '播报设置').textContent).toContain('翻译已关闭，当前不会触发播报。');
    toggle.click(); await flush();
    expect(toggle.getAttribute('aria-pressed')).toBe('true');
    expect(section(root, '播报设置').textContent).not.toContain('翻译已关闭，当前不会触发播报。');
  });
  it('托管模式切换错误 output_mode.last_error 在路由卡内显示', async () => {
    const backend = mockBackend();
    backend.snapshot.output_mode = { requested: 'rvc', applied: null, phase: 'routing', last_error: 'rvc stream failed' };
    const root = mount(); await flush();
    expect(section(root, '路由').textContent).toContain('rvc stream failed');
  });
});

describe('设备草稿', () => {
  it('其他设备状态更新不覆盖用户未应用的选择', async () => {
    const status = reactive(statusFixture()); const baselines = reactive({ capture: 'mic-a', playback: 'speaker-a' });
    const root = document.createElement('div'); document.body.append(root);
    const app = createApp({ render: () => h(DevicesPanel, { status, baselines, devices: [], ready: true, busy: false }) });
    app.mount(root); mounts.push({ app, root });
    const input = root.querySelector<HTMLSelectElement>('#device-capture')!;
    // 为真实外部设备变更提供新选项。
    const option = document.createElement('option'); option.value = 'mic-b'; input.append(option);
    input.value = 'mic-b'; input.dispatchEvent(new Event('change', { bubbles: true })); await nextTick();
    status.pre!.playback_device = 'speaker-b'; await nextTick(); expect(input.value).toBe('mic-b');
  });

  it('回声消除 (AEC) 按钮按当前开关状态切换 pre.aec.enabled', async () => {
    const status = reactive(statusFixture());
    (status.pre as NonNullable<typeof status.pre> & { aec?: unknown }).aec = {
      enabled: false,
      backend: 'webrtc-aec3',
      active: false,
      delay_ms: null,
      erle_db: null,
      ref_dropped: 0,
      ref_underruns: 0,
      resets: 0,
      capture_clips: 0,
      last_error: null,
    };
    const emitted: Array<[string, string]> = [];
    const root = document.createElement('div');
    document.body.append(root);
    const app = createApp({
      render: () => h(DevicesPanel, {
        status,
        baselines: { capture: 'mic-a', playback: 'speaker-a' },
        devices: [],
        ready: true,
        busy: false,
        onSet: (key: string, value: string) => emitted.push([key, value]),
      }),
    });
    app.mount(root);
    mounts.push({ app, root });
    await nextTick();
    const button = Array.from(root.querySelectorAll('button')).find(el => el.textContent?.includes('回声消除 (AEC)'));
    expect(button).toBeDefined();
    expect(button!.getAttribute('aria-pressed')).toBe('false');
    button!.click();
    expect(emitted[0]).toEqual(['pre.aec.enabled', 'true']);

    (status.pre as NonNullable<typeof status.pre> & { aec?: { enabled: boolean; active: boolean } }).aec!.enabled = true;
    (status.pre as NonNullable<typeof status.pre> & { aec?: { enabled: boolean; active: boolean } }).aec!.active = true;
    await nextTick();
    expect(button!.getAttribute('aria-pressed')).toBe('true');
    button!.click();
    expect(emitted[1]).toEqual(['pre.aec.enabled', 'false']);
  });

  it('麦克风调校折叠栏支持调节硬件增益、软件增益与前置处理开关', async () => {
    const status = reactive(statusFixture());
    (status.pre as NonNullable<typeof status.pre> & {
      dsp?: unknown;
      capture_gain_db?: number;
      mic_mixer?: unknown;
      aec?: unknown;
    }).dsp = { denoise: true, gate: false, agc: false, limiter: true };
    (status.pre as NonNullable<typeof status.pre> & { capture_gain_db?: number }).capture_gain_db = -3;
    (status.pre as NonNullable<typeof status.pre> & { mic_mixer?: unknown }).mic_mixer = {
      supported: true,
      card_name: 'Audio',
      volume_percent: 65,
      gain_db: 20.5,
      min_db: 0,
      max_db: 32,
      agc_supported: true,
      agc_enabled: false,
      error: null,
    };
    (status.pre as NonNullable<typeof status.pre> & { aec?: unknown }).aec = {
      enabled: true, backend: 'webrtc-aec3', active: true, delay_ms: 16, erle_db: 0.2,
      ref_dropped: 0, ref_underruns: 0, resets: 0, capture_clips: 12, last_error: null,
    };
    const setCalls: Array<[string, string]> = [];
    const mixerCalls: Array<{ volume_percent?: number; agc_enabled?: boolean }> = [];
    const root = document.createElement('div');
    document.body.append(root);
    const app = createApp({
      render: () => h(DevicesPanel, {
        status,
        baselines: { capture: 'mic-a', playback: 'speaker-a' },
        devices: [],
        ready: true,
        busy: false,
        onSet: (key: string, value: string) => setCalls.push([key, value]),
        onMixer: (payload: { volume_percent?: number; agc_enabled?: boolean }) => mixerCalls.push(payload),
      }),
    });
    app.mount(root);
    mounts.push({ app, root });
    await nextTick();

    expect(root.textContent).toContain('削波 12');
    const hwDown = root.querySelector<HTMLButtonElement>('button[aria-label="降低硬件增益"]')!;
    hwDown.click();
    expect(mixerCalls[0]).toEqual({ volume_percent: 60 });

    const agcBtn = Array.from(root.querySelectorAll('button')).find(el => el.textContent?.includes('硬件自动增益 (AGC)'))!;
    agcBtn.click();
    expect(mixerCalls[1]).toEqual({ agc_enabled: true });

    const swUp = root.querySelector<HTMLButtonElement>('button[aria-label="提高软件增益"]')!;
    swUp.click();
    expect(setCalls[0]).toEqual(['pre.capture_gain_db', '-2']);

    const gateBtn = Array.from(root.querySelectorAll('button')).find(el => el.textContent?.includes('音量门'))!;
    gateBtn.click();
    expect(setCalls[1]).toEqual(['pre.dsp.gate', 'true']);

    // 默认回退三选一：未配置 [enhance] 时 UL-UNAS 禁用，可切换 关闭 / WOLA，点已选选项不重复发送。
    const radios = Array.from(root.querySelectorAll<HTMLButtonElement>('[role="radiogroup"] button[role="radio"]'));
    expect(radios.map(el => el.textContent?.trim())).toEqual(['关闭', 'WOLA', 'UL-UNAS']);
    expect(radios[1].getAttribute('aria-checked')).toBe('true');
    expect(radios[2].disabled).toBe(true);
    expect(root.querySelector('.denoise-summary')?.textContent).toContain('WOLA · 运行中');
    expect(root.textContent).toContain('UL-UNAS：需在配置中启用 [enhance] 模型');
    radios[1].click();
    expect(setCalls).toHaveLength(2);
    radios[0].click();
    expect(setCalls[2]).toEqual(['pre.dsp.denoise_mode', 'off']);

    // 后端下发动态目录（含未来扩展模型）时横向单选框自适应展示并可热切，异常仅在 IPC 模型激活时展示。
    const preExt = status.pre as NonNullable<typeof status.pre> & {
      denoise_backend?: string;
      denoise_backends?: Array<{ id: string; label: string; stage: string; available: boolean; unavailable_reason?: string | null }>;
      enhancement?: unknown;
    };
    preExt.denoise_backend = 'ulunas';
    preExt.denoise_backends = [
      { id: 'wola', label: 'WOLA', stage: '48k_sync', available: true },
      { id: 'ulunas', label: 'UL-UNAS', stage: '16k_enhance_ipc', available: true },
      { id: 'deepfilter', label: 'DeepFilter', stage: '48k_sync', available: true },
    ];
    preExt.enhancement = { enabled: true, connected: true, frames_in: 10, frames_out: 8, dropped_frames: 0, queue_depth: 0, last_error: 'enhance timeout' };
    await nextTick();

    const updatedRadios = Array.from(root.querySelectorAll<HTMLButtonElement>('[role="radiogroup"] button[role="radio"]'));
    expect(updatedRadios.map(el => el.textContent?.trim())).toEqual(['关闭', 'WOLA', 'UL-UNAS', 'DeepFilter']);
    expect(updatedRadios[2].getAttribute('aria-checked')).toBe('true');
    expect(updatedRadios[2].disabled).toBe(false);
    expect(root.querySelector('.denoise-summary')?.textContent).toContain('UL-UNAS · 已连接');
    expect(root.textContent).toContain('enhance timeout');
    updatedRadios[3].click();
    expect(setCalls[3]).toEqual(['pre.dsp.denoise_mode', 'deepfilter']);
  });

  it('控制台选择降噪模式发送 pre.dsp.denoise_mode 并提示模型名', async () => {
    const backend = mockBackend();
    const original = backend.fetcher.getMockImplementation()!;
    backend.fetcher.mockImplementation(async (path, init) => {
      if (path === '/api/v1/config' && init?.method === 'PUT') {
        const body = JSON.parse(String(init.body));
        if (body.key === 'pre.dsp.denoise_mode') {
          return jsonResponse({ ...body, restart_required: false, affected: [] });
        }
      }
      return original(path, init);
    });
    (backend.snapshot.pre as NonNullable<typeof backend.snapshot.pre> & Record<string, unknown>).dsp = {
      denoise: true,
      gate: false,
      agc: false,
      limiter: false,
    };
    (backend.snapshot.pre as NonNullable<typeof backend.snapshot.pre> & Record<string, unknown>).denoise_backend = 'wola';
    (backend.snapshot.pre as NonNullable<typeof backend.snapshot.pre> & Record<string, unknown>).denoise_backends = [
      { id: 'wola', label: 'WOLA', stage: '48k_sync', available: true },
      { id: 'ulunas', label: 'UL-UNAS', stage: '16k_enhance_ipc', available: true },
    ];
    const root = mount(); await flush();
    const radios = Array.from(root.querySelectorAll<HTMLButtonElement>('[role="radiogroup"][aria-label="降噪模型选择"] button[role="radio"]'));
    radios[2].click(); await flush();
    expect(backend.fetcher.mock.calls.some(([path, init]) =>
      path === '/api/v1/config'
      && typeof init?.body === 'string'
      && init.body.includes('"pre.dsp.denoise_mode"')
      && init.body.includes('"ulunas"'),
    )).toBe(true);
    expect(toastStack()?.querySelector('.toast-info')).toBeNull();
  });

  it('麦克风混音器写入按实际回读校正并在拒绝时回滚草稿，纯 AGC 设备也显示开关', async () => {
    const backend = mockBackend();
    const original = backend.fetcher.getMockImplementation()!;
    let mixerShouldFail = false;
    (backend.snapshot.pre as NonNullable<typeof backend.snapshot.pre> & { mic_mixer?: unknown }).mic_mixer = {
      supported: true, card_name: 'Audio', volume_percent: 80, gain_db: 24, min_db: 0, max_db: 32, agc_supported: false, agc_enabled: null, error: null,
    };
    backend.fetcher.mockImplementation(async (path, init) => {
      if (path === '/api/v1/devices/capture-mixer' && init?.method === 'PUT') {
        if (mixerShouldFail) return errorResponse('NotReady', '混音器不可用', 409);
        const body = JSON.parse(String(init.body));
        const mixer = { supported: true, card_name: 'Audio', volume_percent: body.volume_percent === 75 ? 77 : body.volume_percent, gain_db: 22, min_db: 0, max_db: 32, agc_supported: false, agc_enabled: null, error: null };
        (backend.snapshot.pre as NonNullable<typeof backend.snapshot.pre> & { mic_mixer?: unknown }).mic_mixer = mixer;
        return jsonResponse(mixer);
      }
      return original(path, init);
    });
    const root = mount(); await flush();
    const slider = () => root.querySelector<HTMLInputElement>('#mic-hw-gain')!;
    expect(slider().value).toBe('80');

    // 请求 75% 但硬件按步进量化回传 77%：待写完成后校正到实际回读 77%。
    iconButton(section(root, '设备'), '降低硬件增益').click(); await flush();
    expect(slider().value).toBe('77');

    // 后端拒绝后续写入：回滚到最近已确认值 77%。
    mixerShouldFail = true;
    const sw = root.querySelector<HTMLInputElement>('#mic-hw-gain')!;
    sw.value = '30';
    sw.dispatchEvent(new Event('input', { bubbles: true }));
    sw.dispatchEvent(new Event('change', { bubbles: true }));
    await flush();
    expect(slider().value).toBe('77');
    expect(section(root, '设备').textContent).toContain('混音器不可用');
    expect(section(root, '设备').textContent).not.toContain('NotReady：');

    // 无音量滑块但有 AGC 开关的设备仍应显示硬件 AGC 按钮。
    const status = reactive(statusFixture());
    (status.pre as NonNullable<typeof status.pre> & { mic_mixer?: unknown }).mic_mixer = {
      supported: false, card_name: 'AgcOnly', volume_percent: null, gain_db: null, min_db: null, max_db: null, agc_supported: true, agc_enabled: true, error: null,
    };
    const agcRoot = document.createElement('div');
    document.body.append(agcRoot);
    const agcApp = createApp({ render: () => h(DevicesPanel, { status, baselines: {}, devices: [], ready: true, busy: false }) });
    agcApp.mount(agcRoot);
    mounts.push({ app: agcApp, root: agcRoot });
    await nextTick();
    expect(agcRoot.textContent).toContain('未暴露硬件混音器滑块');
    expect(Array.from(agcRoot.querySelectorAll('button')).some(el => el.textContent?.includes('硬件自动增益 (AGC)'))).toBe(true);
  });
});

describe('模型管理、导入与定制训练演示', () => {
  it('有头像时展示图片，无头像或图片加载失败时隐藏头像容器', async () => {
    const sha = 'a'.repeat(64);
    mockBackend(false, [
      modelFixture({
        id: 'frieren-40k',
        loaded: true,
        meta: { display_name: '芙莉莲', tags: ['动漫', '清冷'], note: '轻柔慢语速女声', voice_hint: 'female', source: '自备素材', avatar_version: sha },
        capabilities: { sample_rate: 40000, has_realtime: true, has_file: true, has_sculptor: true },
      }),
      {
        id: 'legacy-voice',
        exists: true,
        loaded: false,
      },
      modelFixture({
        id: 'file-only-voice',
        loaded: false,
        meta: { display_name: '离线播音', tags: ['旁白'], note: null, voice_hint: 'neutral', source: null, avatar_version: null },
        capabilities: { sample_rate: 32000, has_realtime: false, has_file: true, has_sculptor: false },
      }),
    ]);
    const root = mount(); await flush();
    openModelsPage(root, '切换 / 管理'); await nextTick();
    const voice = section(root, '变声音色与模型管理');
    const frierenCard = voice.querySelector('[data-model-id="frieren-40k"]')!;
    const img = frierenCard.querySelector('img')!;
    expect(img.getAttribute('src')).toBe(`/api/v1/models/frieren-40k/avatar?v=${sha}`);
    expect(frierenCard.querySelector('.model-avatar.model-avatar-md')).not.toBeNull();
    expect(frierenCard.textContent).toContain('芙莉莲');
    expect(frierenCard.textContent).toContain('frieren-40k');
    expect(frierenCard.textContent).toContain('轻柔慢语速女声');
    // 卡片仅保留状态指示（当前/缺失），不展示采样率、能力、音域与标签徽章。
    expect([...frierenCard.querySelectorAll('.chip')].map(el => el.textContent?.trim())).toEqual(['当前']);
    expect(frierenCard.textContent).not.toContain('自动塑形');
    expect(frierenCard.textContent).not.toContain('动漫');
    expect(frierenCard.textContent).not.toContain('清冷');

    // 图片加载失败后直接隐藏头像容器与图片，不渲染首字占位方块。
    img.dispatchEvent(new Event('error')); await nextTick();
    expect(frierenCard.querySelector('img')).toBeNull();
    expect(frierenCard.querySelector('.model-avatar')).toBeNull();

    // 无 meta 的老模型回退显示 id，且不渲染头像容器与图片。
    const legacyCard = voice.querySelector('[data-model-id="legacy-voice"]')!;
    expect(legacyCard.querySelector('img')).toBeNull();
    expect(legacyCard.querySelector('.model-avatar')).toBeNull();
    expect(legacyCard.textContent).toContain('legacy-voice');

    // 仅文件模型卡片同样不渲染采样率、仅文件、音域或标签徽章。
    const fileOnlyCard = voice.querySelector('[data-model-id="file-only-voice"]')!;
    expect(fileOnlyCard.textContent).toContain('离线播音');
    expect(fileOnlyCard.querySelectorAll('.chip')).toHaveLength(0);
    expect(fileOnlyCard.textContent).not.toContain('32k');
    expect(fileOnlyCard.textContent).not.toContain('仅文件');
    expect(fileOnlyCard.textContent).not.toContain('中性');
    expect(fileOnlyCard.textContent).not.toContain('旁白');

    // 尽管卡片不显示标签徽章，搜索仍支持按标签、音域与备注过滤。
    const search = voice.querySelector<HTMLInputElement>('#model-search')!;
    search.value = '清冷'; search.dispatchEvent(new Event('input', { bubbles: true })); await nextTick();
    expect(voice.querySelectorAll('[data-model-id]')).toHaveLength(1);
    expect(voice.querySelector('[data-model-id="frieren-40k"]')).not.toBeNull();
    search.value = '动漫'; search.dispatchEvent(new Event('input', { bubbles: true })); await nextTick();
    expect(voice.querySelectorAll('[data-model-id]')).toHaveLength(1);
    search.value = '慢语速'; search.dispatchEvent(new Event('input', { bubbles: true })); await nextTick();
    expect(voice.querySelectorAll('[data-model-id]')).toHaveLength(1);
    iconButton(voice, '清空搜索').click(); await nextTick();
    expect(voice.querySelectorAll('[data-model-id]')).toHaveLength(3);
  });

  it('编辑角色资料、上传与清除头像实时刷新列表且不中断变声', async () => {
    const sha = 'a'.repeat(64);
    const backend = mockBackend(false, [
      modelFixture({
        id: 'model-a',
        loaded: true,
        meta: { display_name: '星野示例', tags: ['动漫'], note: '原备注', voice_hint: 'female', source: '旧来源', avatar_version: sha },
      }),
    ]);
    const root = mount(); await flush();
    openModelsPage(root, '切换 / 管理'); await nextTick();
    const voice = section(root, '变声音色与模型管理');
    iconButton(voice, '编辑 model-a 资料').click(); await flush();
    const dialog = document.body.querySelector<HTMLElement>('[role="dialog"][aria-label="编辑角色资料"]')!;
    expect(dialog).not.toBeNull();
    expect(dialog.closest('.modal-backdrop')?.parentElement).toBe(document.body);

    // 清除现有头像调用 DELETE /models/model-a/avatar。
    button(dialog, '清除头像').click(); await flush();
    expect(backend.fetcher.mock.calls.some(([p, i]) => p === '/api/v1/models/model-a/avatar' && i?.method === 'DELETE')).toBe(true);

    // 修改展示名、标签、清空备注并选新头像后保存。
    const nameInput = dialog.querySelector<HTMLInputElement>('#meta-display-name')!;
    nameInput.value = '新星野'; nameInput.dispatchEvent(new Event('input', { bubbles: true }));
    const tagsInput = dialog.querySelector<HTMLInputElement>('#meta-tags')!;
    tagsInput.value = '清亮， 舞台'; tagsInput.dispatchEvent(new Event('input', { bubbles: true }));
    const noteInput = dialog.querySelector<HTMLTextAreaElement>('#meta-note')!;
    noteInput.value = ''; noteInput.dispatchEvent(new Event('input', { bubbles: true }));
    const avatarInput = dialog.querySelector<HTMLInputElement>('input[aria-label="上传角色头像"]')!;
    const avatarFile = new File(['pngdata'], 'new.png', { type: 'image/png' });
    Object.defineProperty(avatarInput, 'files', { value: [avatarFile], configurable: true });
    avatarInput.dispatchEvent(new Event('change', { bubbles: true }));
    await nextTick();

    button(dialog, '保存资料').click(); await flush(); await flush();
    expect(document.body.querySelectorAll('.modal-backdrop')).toHaveLength(0);
    const metaWrite = backend.fetcher.mock.calls.find(([p, i]) => p === '/api/v1/models/model-a/meta' && i?.method === 'PUT');
    expect(metaWrite).toBeDefined();
    expect(JSON.parse(String(metaWrite![1]!.body))).toEqual({
      display_name: '新星野',
      tags: ['清亮', '舞台'],
      note: null,
    });
    const avatarWrite = backend.fetcher.mock.calls.find(([p, i]) => p === '/api/v1/models/model-a/avatar' && i?.method === 'PUT');
    expect(avatarWrite).toBeDefined();
    expect((avatarWrite![1]!.body as FormData).get('avatar')).toBe(avatarFile);
    expect(voice.textContent).toContain('新星野');
    expect(voice.textContent).not.toContain('舞台');
    // 标签虽不在卡片上展示，但仍被持久化并可用于搜索与重新编辑回显。
    const search = voice.querySelector<HTMLInputElement>('#model-search')!;
    search.value = '舞台'; search.dispatchEvent(new Event('input', { bubbles: true })); await nextTick();
    expect(voice.querySelectorAll('[data-model-id]')).toHaveLength(1);
    iconButton(voice, '编辑 model-a 资料').click(); await flush();
    const reopened = document.body.querySelector<HTMLElement>('[role="dialog"][aria-label="编辑角色资料"]')!;
    expect(reopened.querySelector<HTMLInputElement>('#meta-tags')!.value).toContain('舞台');
    button(reopened, '取消').click(); await nextTick();
  });

  it('在用模型禁删，空闲模型经二次确认删除，支持重载注册表', async () => {
    const backend = mockBackend();
    const root = mount(); await flush();
    openModelsPage(root, '切换 / 管理'); await nextTick();
    const voice = section(root, '变声音色与模型管理');

    const delActive = iconButton(voice, '删除 model-a');
    expect(delActive.disabled).toBe(true);
    expect(delActive.title).toContain('不可删除');

    const delIdle = iconButton(voice, '删除 model-b');
    expect(delIdle.disabled).toBe(false);
    delIdle.click(); await nextTick();
    const confirmDialog = document.body.querySelector<HTMLElement>('[role="dialog"][aria-label="确认删除空闲模型"]')!;
    expect(confirmDialog.textContent).toContain('晴空男声');
    button(confirmDialog, '确认删除').click(); await flush();
    expect(document.body.querySelectorAll('.modal-backdrop')).toHaveLength(0);
    expect(backend.fetcher.mock.calls.some(([p, i]) => p === '/api/v1/models/model-b' && i?.method === 'DELETE')).toBe(true);
    expect(voice.querySelector('[data-model-id="model-b"]')).toBeNull();

    iconButton(voice, '重载模型列表').click(); await flush();
    expect(backend.fetcher.mock.calls.some(([p, i]) => p === '/api/v1/models/reload' && i?.method === 'POST')).toBe(true);
  });

  it('导入表单自动生成英文与纯中文 model_id，提交前弹窗确认停服，完成自动刷新模型列表', async () => {
    // 验证纯函数英文 slug、重名避让与纯中文日期随机标识。
    expect(generateModelId('Frieren_40k.zip', ['model-a'])).toBe('frieren-40k');
    expect(generateModelId('Frieren_40k.zip', ['frieren-40k'])).toBe('frieren-40k-2');
    const cnId = generateModelId('芙莉莲角色.pth', ['model-a'], new Date(2026, 11, 4));
    expect(cnId).toMatch(/^voice-20261204-[a-z0-9]{4}$/);

    const backend = mockBackend();
    const root = mount(); await flush();
    openModelsPage(root, '导入'); await nextTick();
    const voice = section(root, '变声音色与模型管理');

    // 选择纯中文模型文件并检查自动生成 voice-YYYYMMDD-xxxx 与折叠高级区。
    const pkgInput = voice.querySelector<HTMLInputElement>('input[aria-label="主模型文件"]')!;
    const pth = new File(['weights'], '星尘角色.pth');
    Object.defineProperty(pkgInput, 'files', { value: [pth], configurable: true });
    pkgInput.dispatchEvent(new Event('change', { bubbles: true })); await nextTick();

    expect(voice.querySelector<HTMLInputElement>('#import-display-name')!.value).toBe('星尘角色');
    const voiceHintSelect = voice.querySelector<HTMLSelectElement>('#import-voice-hint')!;
    expect(voiceHintSelect).not.toBeNull();
    expect(voice.querySelector('#import-voice-hint-help')?.textContent).toContain('自动配置 Sculptor 自动塑形与试音校准参数');
    voiceHintSelect.value = 'female';
    voiceHintSelect.dispatchEvent(new Event('change', { bubbles: true })); await nextTick();
    expect(voice.querySelector('#import-model-id')).toBeNull();
    const advBtn = [...voice.querySelectorAll('button')].find(el => el.textContent?.includes('模型标识（自动生成）'))!;
    expect(advBtn.textContent).toMatch(/voice-\d{8}-[a-z0-9]{4}/);
    advBtn.click(); await nextTick();
    const idInput = voice.querySelector<HTMLInputElement>('#import-model-id')!;
    expect(idInput.value).toMatch(/^voice-\d{8}-[a-z0-9]{4}$/);

    // 手改标识校验非法与重名提示，然后改为合法标识。
    idInput.value = 'model-a'; idInput.dispatchEvent(new Event('input', { bubbles: true })); await nextTick();
    expect(voice.textContent).toContain('该模型标识已存在');
    expect(button(voice, '开始导入').disabled).toBe(true);
    idInput.value = 'stardust-40k'; idInput.dispatchEvent(new Event('input', { bubbles: true })); await nextTick();
    expect(button(voice, '开始导入').disabled).toBe(false);

    // 点击开始导入：先弹停服确认框，未确认前绝不发起 POST。
    button(voice, '开始导入').click(); await nextTick();
    expect(backend.fetcher.mock.calls.some(([p, i]) => p === '/api/v1/models/import' && i?.method === 'POST')).toBe(false);
    const dialog = document.body.querySelector<HTMLElement>('[role="dialog"][aria-label="确认暂停服务并开始导入"]')!;
    expect(dialog.textContent).toContain('暂停实时音频、变声与语音服务数分钟，完成后自动恢复');
    button(dialog, '确认停服并开始导入').click(); await flush();
    expect(document.body.querySelectorAll('.modal-backdrop')).toHaveLength(0);

    const submitCall = backend.fetcher.mock.calls.find(([p, i]) => p === '/api/v1/models/import' && i?.method === 'POST');
    expect(submitCall).toBeDefined();
    const form = submitCall![1]!.body as FormData;
    expect(form.get('file')).toBe(pth);
    expect(form.get('model_id')).toBe('stardust-40k');
    expect(form.get('voice_hint')).toBe('female');
    expect(form.get('confirm_stop_services')).toBe('true');

    // 推送各阶段人话进度并验证取消按钮与不泄露工具链词。
    const stream = sources.find(item => item.url.endsWith('/events/status'))!;
    for (const [stage, label] of Object.entries(MODEL_IMPORT_STAGE_LABELS)) {
      const nextStatus = statusFixture();
      nextStatus.model_import = modelImportFixture({
        state: 'running', job_id: 'imp-1', model_id: 'stardust-40k', display_name: '星尘角色',
        stage: stage as keyof typeof MODEL_IMPORT_STAGE_LABELS, percent: 50,
      });
      stream.dispatchEvent(new MessageEvent('status', { data: JSON.stringify(nextStatus) })); await nextTick();
      expect(voice.textContent).toContain(label);
      expect(voice.textContent).not.toMatch(/python|venv|onnx|trtexec|tensorrt|rvc_source|import_model\.py/i);
    }

    // 取消导入调用 POST /api/v1/models/import/cancel。
    button(voice, '取消导入').click(); await flush();
    expect(backend.fetcher.mock.calls.some(([p, i]) => p === '/api/v1/models/import/cancel' && i?.method === 'POST')).toBe(true);

    // 导入从 cancelling 转为 completed 时自动拉取 /api/v1/models 刷新列表。
    backend.modelList.push(modelFixture({ id: 'stardust-40k', loaded: false, meta: { display_name: '星尘角色', tags: [], note: null, voice_hint: null, source: null, avatar_version: null } }));
    const modelCallsBefore = backend.fetcher.mock.calls.filter(([p]) => p === '/api/v1/models').length;
    const completedStatus = statusFixture();
    completedStatus.model_import = modelImportFixture({ state: 'completed', job_id: 'imp-1', model_id: 'stardust-40k', display_name: '星尘角色', stage: 'restoring_services', percent: 100 });
    stream.dispatchEvent(new MessageEvent('status', { data: JSON.stringify(completedStatus) })); await flush();
    expect(backend.fetcher.mock.calls.filter(([p]) => p === '/api/v1/models').length).toBe(modelCallsBefore + 1);
    expect(voice.textContent).toContain('导入完成');
    expect(button(voice, '立即使用该角色').disabled).toBe(false);
  });

  it('导入表单将头像大小计入总上传上限，file + avatar 超限时拦截提交', async () => {
    const backend = mockBackend();
    backend.snapshot.model_import = modelImportFixture({ max_upload_bytes: 1024 });
    const root = mount(); await flush();
    openModelsPage(root, '导入'); await nextTick();
    const voice = section(root, '变声音色与模型管理');

    const pkgInput = voice.querySelector<HTMLInputElement>('input[aria-label="主模型文件"]')!;
    const pth = new File([new Uint8Array(600)], 'fit.pth');
    Object.defineProperty(pkgInput, 'files', { value: [pth], configurable: true });
    pkgInput.dispatchEvent(new Event('change', { bubbles: true })); await nextTick();
    expect(button(voice, '开始导入').disabled).toBe(false);

    // 选一张合法且单文件远小于 2 MiB 的头像（500 B），但与主模型合计 1100 B > max_upload_bytes(1024 B)。
    const avatarInput = voice.querySelector<HTMLInputElement>('input[aria-label="导入角色头像"]')!;
    const avatar = new File([new Uint8Array(500)], 'face.png', { type: 'image/png' });
    Object.defineProperty(avatarInput, 'files', { value: [avatar], configurable: true });
    avatarInput.dispatchEvent(new Event('change', { bubbles: true })); await nextTick();

    expect(voice.textContent).toContain('超过单次导入上限');
    expect(button(voice, '开始导入').disabled).toBe(true);
    expect(backend.fetcher.mock.calls.some(([p, i]) => p === '/api/v1/models/import' && i?.method === 'POST')).toBe(false);

    // 清除头像后回到上限内，恢复可提交。
    const avatarBox = avatarInput.parentElement!;
    button(avatarBox, '清除').click(); await nextTick();
    expect(voice.textContent).not.toContain('超过单次导入上限');
    expect(button(voice, '开始导入').disabled).toBe(false);
  });

  it('导入不可用与失败态严格屏蔽底层工具链名和本机路径', async () => {
    expect(sanitizeImportError('trtexec failed on /home/user/mozart-assets/a.onnx')).not.toMatch(/trtexec|onnx|\/home\//i);
    expect(sanitizeImportError('python venv missing /opt/rvc_source/import_model.py')).not.toMatch(/python|venv|rvc_source|import_model\.py|\/opt\//i);

    const backend = mockBackend();
    backend.snapshot.model_import = modelImportFixture({
      available: false,
      unavailable_reason: 'python venv /home/dev/rvc_source/.venv missing trtexec TensorRT import_model.py',
      state: 'failed',
      job_id: 'imp-bad',
      model_id: 'bad-voice',
      stage: 'compiling_realtime',
      percent: 60,
      error: 'trtexec exited 1 while compiling /home/dev/models/bad.onnx with TensorRT python venv',
    });
    const root = mount(); await flush();
    openModelsPage(root, '导入'); await nextTick();
    const voice = section(root, '变声音色与模型管理');

    const text = voice.textContent ?? '';
    expect(text).toContain('当前设备未启用本地模型导入功能，请检查设备配置后重试');
    expect(text).not.toMatch(/python|venv|onnx|trtexec|tensorrt|rvc_source|import_model\.py|\/home\//i);
    expect(button(voice, '开始导入').disabled).toBe(true);
  });

  it('定制训练演示页完全隔离：零后端写请求、不向真实模型列表注入假角色、支持一键快进与跳转本地导入', async () => {
    const backend = mockBackend();
    const root = mount(); await flush();
    const initialModelsCount = backend.modelList.length;
    backend.fetcher.mockClear();

    openModelsPage(root, '定制训练'); await nextTick();
    const voice = section(root, '变声音色与模型管理');
    expect(voice.textContent).toContain('演示预览');
    expect(voice.textContent).toContain('不发起真实训练');
    expect(button(voice, '开始演示定制').disabled).toBe(true);

    button(voice, '载入示例干声').click(); await nextTick();
    const consent = voice.querySelector<HTMLInputElement>('input[type="checkbox"]')!;
    consent.click(); await nextTick();
    expect(button(voice, '开始演示定制').disabled).toBe(false);

    button(voice, '开始演示定制').click(); await nextTick();
    expect(voice.textContent).toContain('步骤 1/3');
    button(voice, '一键快进').click(); await nextTick();
    expect(voice.textContent).toContain('私有交付预览');
    expect(voice.textContent).toContain('下载后自动销毁');

    // 全程零真实后端请求，且真实模型清单未被修改。
    expect(backend.fetcher).not.toHaveBeenCalled();
    expect(backend.modelList).toHaveLength(initialModelsCount);

    // 重置演示回到初始态，再次快进并点击跳转到「导入与管理」。
    button(voice, '重置演示').click(); await nextTick();
    expect(voice.textContent).not.toContain('私有交付预览');
    button(voice, '开始演示定制').click(); await nextTick();
    button(voice, '一键快进').click(); await nextTick();
    button(voice, '前往导入与管理').click(); await nextTick();
    expect(voice.querySelector('#tab-models-import')?.getAttribute('aria-selected')).toBe('true');
    expect(voice.textContent).toContain('开始导入');

    // 切回角色切换页确认真实模型数量未增假项。
    button(voice, '角色切换').click(); await nextTick();
    expect(voice.querySelectorAll('[data-model-id]')).toHaveLength(initialModelsCount);
    expect(backend.fetcher).not.toHaveBeenCalled();
  });

  it('导入提交结果未知且停服期 GET /models 返回 409 时不死锁，刷新后可核对且运行中可直接取消', async () => {
    const backend = mockBackend();
    const original = backend.fetcher.getMockImplementation()!;
    let servicesStoppedForImport = false;
    backend.fetcher.mockImplementation(async (path, init) => {
      if (path === '/api/v1/models/import' && init?.method === 'POST') {
        servicesStoppedForImport = true;
        backend.snapshot.model_import = modelImportFixture({
          state: 'running', job_id: 'imp-stuck', model_id: 'new-voice', display_name: '新角色', stage: 'exporting', percent: 25,
        });
        throw new TypeError('connection lost after accept');
      }
      if (path === '/api/v1/models' && servicesStoppedForImport) {
        return errorResponse('NotReady', '业务服务已暂停', 409);
      }
      return original(path, init);
    });
    const root = mount(); await flush();
    openModelsPage(root, '导入'); await nextTick();
    const voice = section(root, '变声音色与模型管理');

    const pkgInput = voice.querySelector<HTMLInputElement>('input[aria-label="主模型文件"]')!;
    Object.defineProperty(pkgInput, 'files', { value: [new File(['w'], 'new-voice.pth')], configurable: true });
    pkgInput.dispatchEvent(new Event('change', { bubbles: true })); await nextTick();
    button(voice, '开始导入').click(); await nextTick();
    const dialog = document.body.querySelector<HTMLElement>('[role="dialog"][aria-label="确认暂停服务并开始导入"]')!;
    button(dialog, '确认停服并开始导入').click(); await flush();

    // 提交触发 resultUnknown：此时未刷新，核对按钮禁用。
    expect(voice.textContent).toContain('执行结果未知');
    expect(button(voice, '已核对状态').disabled).toBe(true);

    // 刷新后 GET /status 成功（显示 running + job_id），但停服期间 GET /models 仍返回 409 NotReady。
    iconButton(root, '刷新').click(); await flush();
    expect(voice.textContent).toContain('正在解析模型结构');
    // 核对按钮不依赖 modelsFresh，已可点击；且在运行中可直接点击「取消导入」止损！
    expect(button(voice, '已核对状态').disabled).toBe(false);
    expect(button(voice, '取消导入').disabled).toBe(false);
    button(voice, '取消导入').click(); await flush();
    expect(backend.fetcher.mock.calls.some(([p, i]) => p === '/api/v1/models/import/cancel' && i?.method === 'POST' && String(i.body).includes('imp-stuck'))).toBe(true);

    // 点击「已核对状态」解除未知锁。
    button(voice, '已核对状态').click();
    await vi.advanceTimersByTimeAsync(300); await flush();
    expect(voice.textContent).not.toContain('执行结果未知');
  });

  it('真实后端导入报错映射精准命中且彻底拦截 python_bin / models_dir / 各类绝对路径', () => {
    const leakSamples = [
      'model import python_bin not found or not executable',
      'model import script import_model.py not found',
      'model import rvc_source directory not found',
      '[rvc].models_dir is not configured',
      '[rvc].models_dir does not exist',
      'configured trtexec executable not found or not executable',
      'rvc_venv failed with onnxruntime in /run/mozart/state.sock',
      'failed at /lib/x86_64-linux-gnu/libfoo.so and /bin/sh',
    ];
    for (const raw of leakSamples) {
      const clean = sanitizeImportError(raw);
      expect(clean).toBeTruthy();
      expect(clean).not.toMatch(/python|venv|onnx|trtexec|tensorrt|rvc_source|import_model|models_dir|\.py|\/run\/|\/lib\/|\/bin\//i);
    }

    expect(sanitizeImportError("unsupported RVC version 'v1'; Mozart requires 'v2'")).toContain('RVC v2');
    expect(sanitizeImportError('Mozart requires an F0-enabled RVC checkpoint (f0=1)')).toContain('音高特征');
    expect(sanitizeImportError('unsupported sampling_rate 24000; expected one of: 32000, 40000, 48000')).toContain('采样率');
    expect(sanitizeImportError('archive contains 2 .pth files; expected exactly 1')).toContain('恰好包含一个 .pth');
    expect(sanitizeImportError('archive contains no .pth model file')).toContain('恰好包含一个 .pth');
    expect(sanitizeImportError('archive contains 2 .index files; expected at most 1')).toContain('最多只能包含一个 .index');
    expect(sanitizeImportError('zip entry escapes target directory: ../evil.pth')).toContain('安全校验');
    expect(sanitizeImportError('zip contains symbolic link: bad.pth')).toContain('安全校验');
    expect(sanitizeImportError('insufficient free disk space for model import: 500 MiB available, 2048 MiB required')).toContain('存储空间不足');
    expect(sanitizeImportError('total upload size exceeds limit (536870912 bytes)')).toContain('上限');
    expect(sanitizeImportError('zip extracted size exceeds limit (1073741824 bytes)')).toContain('上限');
    const sculptorMsg = sanitizeImportError('sculptor.onnx and sculptor.json must appear as a pair');
    expect(sculptorMsg).toContain('自动塑形');
    expect(sculptorMsg).not.toMatch(/onnx/i);
  });

  it('导入错误与模型管理错误同时存在时完整保留两条文案不被吞掉', async () => {
    const backend = mockBackend();
    const original = backend.fetcher.getMockImplementation()!;
    backend.fetcher.mockImplementation(async (path, init) => {
      if (path === '/api/v1/models/import' && init?.method === 'POST') {
        return errorResponse('Busy', '当前已有导入任务在执行', 409);
      }
      if (path === '/api/v1/models/model-b' && init?.method === 'DELETE') {
        return errorResponse('Busy', '该模型仍被文件队列引用', 409);
      }
      return original(path, init);
    });
    const root = mount(); await flush();
    openModelsPage(root, '导入'); await nextTick();
    const voice = section(root, '变声音色与模型管理');

    // 先触发导入提交错误。
    const pkgInput = voice.querySelector<HTMLInputElement>('input[aria-label="主模型文件"]')!;
    Object.defineProperty(pkgInput, 'files', { value: [new File(['w'], 'demo.pth')], configurable: true });
    pkgInput.dispatchEvent(new Event('change', { bubbles: true })); await nextTick();
    button(voice, '开始导入').click(); await nextTick();
    button(document.body.querySelector('[role="dialog"]')!, '确认停服并开始导入').click(); await flush();

    // 再触发删除空闲模型错误（同时验证删除弹窗内也直接显示 409 Busy 原因）。
    const manageButtons = [...voice.querySelectorAll<HTMLButtonElement>('li button')].filter(el => el.textContent?.trim() === '删除' && !el.disabled);
    manageButtons[0].click(); await nextTick();
    const removeDialog = document.body.querySelector<HTMLElement>('[role="dialog"][aria-label="确认删除空闲模型"]')!;
    button(removeDialog, '确认删除').click(); await flush();
    expect(removeDialog.textContent).toContain('该模型仍被文件队列引用');
    button(removeDialog, '取消').click(); await nextTick();

    expect(voice.textContent).toContain('当前已有导入任务在执行');
    expect(voice.textContent).toContain('该模型仍被文件队列引用');
  });

  it('资料编辑弹窗在保存 resultUnknown 时展示核对框并禁用写按钮，慢 GET /meta 不覆盖已清除头像', async () => {
    const sha = 'a'.repeat(64);
    const backend = mockBackend(false, [
      modelFixture({
        id: 'model-a',
        loaded: true,
        meta: { display_name: '星野示例', tags: ['动漫'], note: '原备注', voice_hint: 'female', source: null, avatar_version: sha },
      }),
    ]);
    const original = backend.fetcher.getMockImplementation()!;
    let resolveSlowMeta!: (res: Response) => void;
    let failMetaSaveUnknown = false;
    backend.fetcher.mockImplementation((path, init) => {
      if (path === '/api/v1/models/model-a/meta' && (init?.method ?? 'GET') === 'GET') {
        return new Promise<Response>(resolve => { resolveSlowMeta = resolve; });
      }
      if (path === '/api/v1/models/model-a/meta' && init?.method === 'PUT' && failMetaSaveUnknown) {
        return Promise.reject(new TypeError('network lost on save'));
      }
      return original(path, init);
    });

    const root = mount(); await flush();
    openModelsPage(root, '切换 / 管理'); await nextTick();
    const voice = section(root, '变声音色与模型管理');
    iconButton(voice, '编辑 model-a 资料').click(); await nextTick();
    const dialog = document.body.querySelector<HTMLElement>('[role="dialog"][aria-label="编辑角色资料"]')!;
    expect(dialog.querySelector('img')).not.toBeNull();

    // 慢 GET /meta 尚未返回时先清除头像，随后慢响应到达不应把头像覆盖回来。
    button(dialog, '清除头像').click(); await flush();
    expect(dialog.querySelector('img')).toBeNull();
    resolveSlowMeta(jsonResponse({
      model_id: 'model-a',
      meta: { version: 1, display_name: '星野示例', tags: ['动漫'], note: '原备注', voice_hint: 'female', source: null, avatar: { file: 'avatar.png', mime: 'image/png', sha256: sha }, updated_at: null },
    }));
    await flush();
    expect(dialog.querySelector('img')).toBeNull();

    // 触发保存 resultUnknown：弹窗内立即显示未知结果提示并禁用保存与头像按钮。
    failMetaSaveUnknown = true;
    const nameInput = dialog.querySelector<HTMLInputElement>('#meta-display-name')!;
    nameInput.value = '改动后名字'; nameInput.dispatchEvent(new Event('input', { bubbles: true })); await nextTick();
    button(dialog, '保存资料').click(); await flush();
    expect(dialog.textContent).toContain('执行结果未知');
    expect(button(dialog, '保存资料').disabled).toBe(true);
    expect(button(dialog, '上传头像').disabled).toBe(true);
  });

  it('导入进行中锁住系统重启与设备写入，systemBlocked 时禁用立即使用该角色按钮', async () => {
    const backend = mockBackend();
    backend.snapshot.model_import = modelImportFixture({
      state: 'running', job_id: 'imp-live', model_id: 'model-b', display_name: '晴空男声', stage: 'compiling_realtime', percent: 45,
    });
    const root = mount(); await flush();
    expect(iconButton(section(root, '服务'), '重启 pre').disabled).toBe(true);
    expect(iconButton(section(root, '设备'), '设置输入设备').disabled).toBe(true);
    expect(section(root, '设备').querySelector<HTMLInputElement>('input[type=checkbox]')!.disabled).toBe(true);

    // 转为完成后，若系统存在未知写入锁（systemBlocked），「立即使用该角色」同样禁用。
    const stream = sources.find(item => item.url.endsWith('/events/status'))!;
    const completed = statusFixture();
    completed.model_import = modelImportFixture({ state: 'completed', job_id: 'imp-live', model_id: 'model-b', display_name: '晴空男声', stage: 'restoring_services', percent: 100 });
    stream.dispatchEvent(new MessageEvent('status', { data: JSON.stringify(completed) })); await flush();

    openModelsPage(root, '导入'); await nextTick();
    expect(button(section(root, '变声音色与模型管理'), '立即使用该角色').disabled).toBe(false);

    // 回到主页触发一次系统区域 resultUnknown（静音超时），再进入导入页校验按钮禁用。
    button(root, '返回控制台').click(); await nextTick();
    const original = backend.fetcher.getMockImplementation()!;
    backend.fetcher.mockImplementation((p, i) => p === '/api/v1/mute' ? Promise.resolve(errorResponse('GatewayTimeout', '超时', 504)) : original(p, i));
    section(root, '设备').querySelector<HTMLInputElement>('input[type=checkbox]')!.click(); await flush();
    openModelsPage(root, '导入'); await nextTick();
    expect(button(section(root, '变声音色与模型管理'), '立即使用该角色').disabled).toBe(true);
  });

  it('快速完成的未见终态 job_id 自动刷新模型列表，首屏历史终态不重复触发', async () => {
    const backend = mockBackend();
    backend.snapshot.model_import = modelImportFixture({
      state: 'completed', job_id: 'hist-job', model_id: 'model-a', display_name: '星野示例', stage: 'restoring_services', percent: 100,
    });
    const root = mount(); await flush();
    const initialModelFetches = backend.fetcher.mock.calls.filter(([p]) => p === '/api/v1/models').length;
    expect(toastStack()?.textContent ?? '').not.toContain('「星野示例」导入完成');

    // 跳过 running 态直接推送新 job_id 的 completed 终态：自动刷新 /models 并提示完成。
    const stream = sources.find(item => item.url.endsWith('/events/status'))!;
    const fast = statusFixture();
    fast.model_import = modelImportFixture({
      state: 'completed', job_id: 'fast-job-2', model_id: 'model-b', display_name: '晴空男声', stage: 'restoring_services', percent: 100,
    });
    stream.dispatchEvent(new MessageEvent('status', { data: JSON.stringify(fast) })); await flush();
    expect(backend.fetcher.mock.calls.filter(([p]) => p === '/api/v1/models').length).toBe(initialModelFetches + 1);
    expect(toastStack()?.textContent).toContain('「晴空男声」导入完成');

    // 重复收到同一 fast-job-2 不重复刷新。
    stream.dispatchEvent(new MessageEvent('status', { data: JSON.stringify(fast) })); await flush();
    expect(backend.fetcher.mock.calls.filter(([p]) => p === '/api/v1/models').length).toBe(initialModelFetches + 1);
  });

  it('无障碍与降级细节：本地坏预览图隐藏头像、弹窗首开按 Escape 关闭、Tab 方向键移动焦点且无嵌套同名 landmark', async () => {
    // 1. ModelAvatar 无图不渲染，previewUrl 加载失败后隐藏头像容器。
    const emptyAvatarRoot = mount(defineComponent({
      render: () => h(ModelAvatar, { modelId: 'no-img', displayName: '无图' }),
    }));
    await nextTick();
    expect(emptyAvatarRoot.querySelector('.model-avatar')).toBeNull();
    expect(emptyAvatarRoot.querySelector('img')).toBeNull();

    const avatarRoot = mount(defineComponent({
      render: () => h(ModelAvatar, { modelId: 'bad-img', displayName: '晴空', previewUrl: 'blob:corrupt' }),
    }));
    await nextTick();
    const previewImg = avatarRoot.querySelector('img')!;
    expect(previewImg).not.toBeNull();
    previewImg.dispatchEvent(new Event('error')); await nextTick();
    expect(avatarRoot.querySelector('img')).toBeNull();
    expect(avatarRoot.querySelector('.model-avatar')).toBeNull();

    // 2. 控制台无嵌套同名「变声参数」landmark，进入独立模型页后 Tab roving tabindex + 键盘焦点移动，弹窗按 Escape 可直接关闭。
    mockBackend();
    const root = mount(); await flush();
    expect(root.querySelectorAll('section[aria-label="变声参数"]')).toHaveLength(1);

    openModelsPage(root, '切换 / 管理'); await nextTick();
    const voice = section(root, '变声音色与模型管理');
    const tabs = [...voice.querySelectorAll<HTMLButtonElement>('[role="tab"]')];
    expect(tabs.map(t => t.tabIndex)).toEqual([0, -1, -1, -1]);
    tabs[0].focus();
    tabs[0].dispatchEvent(new KeyboardEvent('keydown', { key: 'ArrowRight', bubbles: true })); await nextTick();
    expect(tabs.map(t => t.tabIndex)).toEqual([-1, 0, -1, -1]);
    expect(document.activeElement).toBe(tabs[1]);

    // 切回角色切换页，打开删除弹窗后直接按 Escape（无需点击弹窗内部）即可关闭。
    tabs[1].dispatchEvent(new KeyboardEvent('keydown', { key: 'Home', bubbles: true })); await nextTick();
    expect(document.activeElement).toBe(tabs[0]);
    iconButton(voice, '删除 model-b').click(); await nextTick();
    expect(document.body.querySelector('[role="dialog"][aria-label="确认删除空闲模型"]')).not.toBeNull();
    window.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape' })); await nextTick();
    expect(document.body.querySelector('[role="dialog"][aria-label="确认删除空闲模型"]')).toBeNull();
    expect(document.body.querySelectorAll('.modal-backdrop')).toHaveLength(0);
  });

  it('主页仅展示当前 1 个模型，3 个入口分别直达独立整页对应分页并隐藏右侧栏与字幕，返回控制台恢复', async () => {
    const manyModels = Array.from({ length: 6 }, (_, idx) => modelFixture({
      id: idx === 0 ? 'model-a' : `voice-${idx}`,
      loaded: idx === 0,
      meta: {
        display_name: idx === 0 ? '当前主角' : `其他角色 ${idx}`,
        tags: idx === 0 ? ['动漫', '清亮', '柔和', '48k', '测试'] : ['旁白'],
        note: idx === 0 ? '主页单行截断备注示例' : '不应铺在主页',
        voice_hint: 'female',
        source: '自备素材',
        avatar_version: null,
      },
    }));
    const backend = mockBackend(false, manyModels); withDeviceClock(backend);
    const root = mount(); await flush();
    sendSubtitle('g1:100', { received_at: Date.now() / 1000, zh: '首屏实时字幕', en: 'live', translation_status: 'completed' });
    await nextTick();

    // 主页：顶栏不变、右侧栏与实时字幕和移动端导航可见，变声音色卡仅展示当前 1 个模型与 3 个跳转入口。
    expect(root.querySelector('header.app-header [role="tablist"]')).toBeNull();
    expect(root.querySelector('aside.right-sidebar')).not.toBeNull();
    expect(root.querySelector('section[aria-label="实时字幕"]')).not.toBeNull();
    expect(root.querySelector('nav.mobile-nav')).not.toBeNull();
    const activeCard = section(root, '变声音色');
    expect(activeCard.textContent).toContain('当前主角');
    expect(activeCard.textContent).toContain('主页单行截断备注示例');
    expect(activeCard.textContent).toContain('共 6 个角色');
    expect([...activeCard.querySelectorAll('.chip')].map(el => el.textContent?.trim())).toEqual([]);
    expect(activeCard.textContent).not.toContain('48k');
    expect(activeCard.textContent).not.toContain('自动塑形');
    expect(activeCard.textContent).not.toContain('女声');
    expect(activeCard.textContent).not.toContain('动漫');
    expect(activeCard.textContent).not.toContain('+1');
    expect(activeCard.textContent).not.toContain('其他角色 1');
    expect(root.querySelectorAll('[data-model-id]')).toHaveLength(0);

    // 1. 点击「切换 / 管理」→ 独立模型页 switch 分页，隐藏右侧栏、字幕、文件转换与底栏。
    openModelsPage(root, '切换 / 管理'); await nextTick();
    expect(window.location.hash).toBe('#models/switch');
    expect(root.querySelector('aside.right-sidebar')).toBeNull();
    expect(root.querySelector('section[aria-label="实时字幕"]')).toBeNull();
    expect(root.querySelector('nav.mobile-nav')).toBeNull();
    expect(root.querySelector('#tab-models-switch')?.getAttribute('aria-selected')).toBe('true');
    expect(root.querySelectorAll('[data-model-id]')).toHaveLength(6);

    // 点击「返回控制台」恢复主页与右侧栏和字幕。
    button(root, '返回控制台').click(); await nextTick();
    expect(window.location.hash).toBe('');
    expect(root.querySelector('aside.right-sidebar')).not.toBeNull();
    expect(root.querySelector('section[aria-label="实时字幕"]')).not.toBeNull();
    expect(root.querySelector('nav.mobile-nav')).not.toBeNull();

    // 2. 点击「导入」→ 直达 import 分页。
    openModelsPage(root, '导入'); await nextTick();
    expect(window.location.hash).toBe('#models/import');
    expect(root.querySelector('#tab-models-import')?.getAttribute('aria-selected')).toBe('true');
    expect(root.querySelector('aside.right-sidebar')).toBeNull();

    // 点击顶栏 MOZART 语义化按钮亦可快捷返回控制台。
    iconButton(root, 'MOZART，返回控制台').click(); await nextTick();
    expect(root.querySelector('aside.right-sidebar')).not.toBeNull();

    // 3. 点击「定制训练」→ 直达 training 分页。
    openModelsPage(root, '定制训练'); await nextTick();
    expect(window.location.hash).toBe('#models/training');
    expect(root.querySelector('#tab-models-training')?.getAttribute('aria-selected')).toBe('true');
    expect(root.textContent).toContain('演示预览');
  });

  it('后台导入进行中时通过过程 Toast 展示 M3 进度条并可一键跳转查看导入页', async () => {
    const backend = mockBackend();
    backend.snapshot.model_import = modelImportFixture({
      state: 'running', job_id: 'imp-bg', model_id: 'new-voice', display_name: '后台角色', stage: 'compiling_realtime', percent: 45,
    });
    const root = mount(); await flush();
    const activeCard = section(root, '变声音色');
    expect(activeCard.textContent).toContain('导入中 45%');
    const progressToast = toastStack()?.querySelector('.toast-progress') as HTMLElement | null;
    expect(progressToast).not.toBeNull();
    expect(progressToast!.textContent).toContain('正在优化实时变声适配');
    expect(progressToast!.querySelector('[role="progressbar"]')?.getAttribute('aria-valuenow')).toBe('45');
    button(progressToast!, '查看进度').click(); await nextTick();
    await vi.advanceTimersByTimeAsync(300); await flush();
    expect(root.querySelector('#tab-models-import')?.getAttribute('aria-selected')).toBe('true');
    expect(toastStack()?.querySelector('.toast-progress')).toBeNull();
    expect(section(root, '变声音色与模型管理').textContent).toContain('45%');
  });

  it('URL hashchange 同步独立模型页与控制台主页切换', async () => {
    mockBackend();
    const root = mount(); await flush();
    expect(root.querySelector('aside.right-sidebar')).not.toBeNull();

    window.location.hash = '#models/training';
    window.dispatchEvent(new HashChangeEvent('hashchange')); await nextTick();
    expect(root.querySelector('aside.right-sidebar')).toBeNull();
    expect(root.querySelector('#tab-models-training')?.getAttribute('aria-selected')).toBe('true');

    window.location.hash = '';
    window.dispatchEvent(new HashChangeEvent('hashchange')); await nextTick();
    expect(root.querySelector('aside.right-sidebar')).not.toBeNull();
    expect(section(root, '变声音色').textContent).toContain('切换 / 管理');
  });

  it('独立模型页切模遇 resultUnknown 时原地展示系统未知结果提示条，刷新拉回状态后自动解锁', async () => {
    const backend = mockBackend();
    const original = backend.fetcher.getMockImplementation()!;
    let failModelUse = true;
    backend.fetcher.mockImplementation((path, init) => {
      if (path === '/api/v1/model' && init?.method === 'PUT' && failModelUse) {
        failModelUse = false;
        return Promise.reject(new TypeError('network lost on model switch'));
      }
      return original(path, init);
    });
    const root = mount(); await flush();
    openModelsPage(root, '切换 / 管理'); await nextTick();
    const page = section(root, '变声音色与模型管理');

    iconButton(page, '切换模型 model-b').click(); await flush();
    expect(page.textContent).toContain('执行结果未知');
    expect(iconButton(page, '切换模型 model-b').disabled).toBe(true);
    expect([...page.querySelectorAll('button')].some(item => item.textContent?.trim() === '已核对状态')).toBe(false);

    iconButton(root, '刷新').click(); await flush();
    await vi.advanceTimersByTimeAsync(300); await flush();
    expect(page.textContent).not.toContain('执行结果未知');
    expect(iconButton(page, '切换模型 model-b').disabled).toBe(false);
  });

  it('离线或状态未就绪时主页当前模型卡片不渲染陈旧角色详情与头像', async () => {
    const sha = 'a'.repeat(64);
    mockBackend(false, [
      modelFixture({
        id: 'model-a',
        loaded: true,
        meta: { display_name: '星野示例', tags: ['动漫', '清亮'], note: '在线备注内容', voice_hint: 'female', source: '测试', avatar_version: sha },
      }),
    ]);
    const root = mount(); await flush();
    const card = section(root, '变声音色');
    expect(card.textContent).toContain('星野示例');
    expect(card.textContent).toContain('在线备注内容');
    expect(card.querySelector('img')).not.toBeNull();

    // 状态流中断使 ready 变为 false：卡片切换为状态未知占位，不残留旧模型详情。
    const source = sources.find(item => item.url.endsWith('/events/status'))!;
    source.onerror?.(new Event('error')); await nextTick();
    expect(card.textContent).toContain('状态未知');
    expect(card.textContent).toContain('等待设备状态连接');
    expect(card.textContent).not.toContain('星野示例');
    expect(card.textContent).not.toContain('在线备注内容');
    expect(card.textContent).not.toContain('清亮');
    expect(card.querySelector('img')).toBeNull();
  });

  it('独立模型页触发跳过链接 #content 不会意外跳回控制台主页', async () => {
    mockBackend();
    const root = mount(); await flush();
    openModelsPage(root, '导入'); await nextTick();
    expect(window.location.hash).toBe('#models/import');
    expect(root.querySelector('aside.right-sidebar')).toBeNull();

    // 1. 点击键盘跳过链接：阻止默认 hash 改写，仍停留在独立模型页且保留 #models/import。
    const skipLink = root.querySelector<HTMLAnchorElement>('a.skip-link')!;
    skipLink.click(); await nextTick();
    expect(window.location.hash).toBe('#models/import');
    expect(root.querySelector('aside.right-sidebar')).toBeNull();
    expect(root.querySelector('#tab-models-import')?.getAttribute('aria-selected')).toBe('true');

    // 2. 即便直接触发 #content 的 hashchange，也不会将用户踢回主页。
    window.location.hash = '#content';
    window.dispatchEvent(new HashChangeEvent('hashchange')); await nextTick();
    expect(root.querySelector('aside.right-sidebar')).toBeNull();
    expect(root.querySelector('#tab-models-import')?.getAttribute('aria-selected')).toBe('true');
  });

  it('rvcParams 双向映射与 protect toFixed(3) 往返精确无误', () => {
    expect(RVC_PARAM_FIELDS.map(field => field.key)).toEqual(['pitch_shift', 'index_rate', 'protect', 'rms_mix_rate']);
    expect(clamp(150, 0, 100)).toBe(100);
    expect(clamp(-20, -12, 12)).toBe(-12);
    expect(clamp(Number.NaN, 0, 100)).toBe(0);

    // protect: 1 - x/0.5，UI->后端必须使用 toFixed(3) 保持 0.005 粒度往返
    const protect = RVC_PARAM_MAP.protect;
    const protectCases: Array<[number, number, string]> = [
      [0.33, 34, '0.33'],
      [0.15, 70, '0.15'],
      [0.0, 100, '0'],
      [0.5, 0, '0.5'],
      [0.005, 99, '0.005'],
    ];
    for (const [backendVal, uiVal, expectedStr] of protectCases) {
      expect(protect.toUi(backendVal)).toBe(uiVal);
      expect(protect.toBackend(uiVal)).toBe(backendVal);
      expect(protect.toBackendString(uiVal)).toBe(expectedStr);
      expect(protect.format(uiVal)).toBe(`${uiVal}%`);
    }

    // rms_mix_rate: 1 - x（1.0 <-> 0%，0.0 <-> 100%）
    const rms = RVC_PARAM_MAP.rms_mix_rate;
    expect(rms.toUi(1.0)).toBe(0);
    expect(rms.toBackend(0)).toBe(1);
    expect(rms.toUi(0.0)).toBe(100);
    expect(rms.toBackend(100)).toBe(0);
    expect(rms.toUi(0.25)).toBe(75);
    expect(rms.toBackend(75)).toBe(0.25);

    // index_rate: 0..1 <-> 0..100%
    const index = RVC_PARAM_MAP.index_rate;
    expect(index.toUi(0)).toBe(0);
    expect(index.toBackend(0)).toBe(0);
    expect(index.toUi(1)).toBe(100);
    expect(index.toBackend(100)).toBe(1);
    expect(index.toUi(0.5)).toBe(50);
    expect(index.toBackend(50)).toBe(0.5);

    // pitch_shift: -12..12 带符号半音显示
    const pitch = RVC_PARAM_MAP.pitch_shift;
    expect(pitch.toUi(4)).toBe(4);
    expect(pitch.format(4)).toBe('+4 半音');
    expect(pitch.format(0)).toBe('0 半音');
    expect(pitch.format(-12)).toBe('-12 半音');
    expect(pitch.toBackendString(4)).toBe('4');
    expect(pitch.toBackendString(-12)).toBe('-12');
    expect(pitch.toUi(99)).toBe(12);
    expect(pitch.toUi(-99)).toBe(-12);
  });

  it('正向百分比滑块将 protect、rms_mix_rate 与 index_rate 准确转换为后端极性与精度', async () => {
    const backend = mockBackend(true); const root = mount(); await flush();
    const panel = section(root, '变声参数');
    const protect = panel.querySelector<HTMLInputElement>('#param-protect')!;
    const rms = panel.querySelector<HTMLInputElement>('#param-rms_mix_rate')!;
    const index = panel.querySelector<HTMLInputElement>('#param-index_rate')!;

    protect.value = '99'; protect.dispatchEvent(new Event('input', { bubbles: true }));
    rms.value = '100'; rms.dispatchEvent(new Event('input', { bubbles: true }));
    index.value = '50'; index.dispatchEvent(new Event('input', { bubbles: true }));
    await vi.advanceTimersByTimeAsync(250); await flush();

    const writes = backend.fetcher.mock.calls
      .filter(([path, init]) => path === '/api/v1/config' && init?.method === 'PUT')
      .map(([, init]) => JSON.parse(String(init?.body)));
    expect(writes).toEqual([
      { key: 'rvc.protect', value: '0.005' },
      { key: 'rvc.rms_mix_rate', value: '0' },
      { key: 'rvc.index_rate', value: '0.5' },
    ]);
    expect(backend.snapshot.rvc_params!.protect).toBe(0.005);
    expect(backend.snapshot.rvc_params!.rms_mix_rate).toBe(0);
    expect(backend.snapshot.rvc_params!.index_rate).toBe(0.5);
    expect(panel.querySelector('[data-param-readout="protect"]')!.textContent).toBe('99%');
    expect(panel.querySelector('[data-param-readout="rms_mix_rate"]')!.textContent).toBe('100%');
    expect(panel.querySelector('[data-param-readout="index_rate"]')!.textContent).toBe('50%');
  });

  it('ParamsPanel 在 inputsBlocked 锁定期间暂停防抖定时器，解锁后重新调度脏草稿', async () => {
    const onSet = vi.fn();
    const state = reactive({
      params: { pitch_shift: 0, index_rate: 0, rms_mix_rate: 1, protect: 0.33, f0_method: 'rmvpe' },
      modelId: 'model-a',
      manual: true,
      manualPending: null as boolean | null,
      sculptor: true,
      ready: true,
      blocked: false,
      presetDirty: false,
      presetBusy: false,
    });
    const root = mount(defineComponent({
      render: () => h(ParamsPanel, { ...state, onSet }),
    }));
    await nextTick();
    const protect = root.querySelector<HTMLInputElement>('#param-protect')!;
    protect.value = '70'; protect.dispatchEvent(new Event('input', { bubbles: true }));
    await vi.advanceTimersByTimeAsync(100);
    expect(onSet).not.toHaveBeenCalled();

    state.blocked = true;
    await nextTick();
    await vi.advanceTimersByTimeAsync(400);
    expect(onSet).not.toHaveBeenCalled();

    state.blocked = false;
    await nextTick();
    await vi.advanceTimersByTimeAsync(150);
    expect(onSet).not.toHaveBeenCalled();
    await vi.advanceTimersByTimeAsync(80);
    expect(onSet).toHaveBeenCalledTimes(1);
    expect(onSet).toHaveBeenCalledWith('rvc.protect', '0.15');
  });

  it('参数写入 504 结果未知后刷新拉回状态自动解锁，绝不自动重试已提交写入且同步为已确认状态', async () => {
    const backend = mockBackend(true);
    const original = backend.fetcher.getMockImplementation()!;
    let timeoutProtect = true;
    backend.fetcher.mockImplementation((path, init) => {
      if (path === '/api/v1/config' && init?.method === 'PUT' && timeoutProtect) {
        timeoutProtect = false;
        return Promise.resolve(errorResponse('GatewayTimeout', '网关超时', 504));
      }
      return original(path, init);
    });
    const root = mount(); await flush();
    const panel = section(root, '变声参数');
    const protect = panel.querySelector<HTMLInputElement>('#param-protect')!;
    expect(protect.value).toBe('34');

    protect.value = '70'; protect.dispatchEvent(new Event('input', { bubbles: true }));
    await vi.advanceTimersByTimeAsync(250); await flush();

    const configPuts = () => backend.fetcher.mock.calls.filter(([path, init]) => path === '/api/v1/config' && init?.method === 'PUT');
    expect(configPuts()).toHaveLength(1);
    expect(JSON.parse(String(configPuts()[0][1]!.body))).toEqual({ key: 'rvc.protect', value: '0.15' });
    expect(root.textContent).toContain('执行结果未知');
    expect(protect.disabled).toBe(true);

    iconButton(root, '刷新').click(); await flush();

    await vi.advanceTimersByTimeAsync(500); await flush();
    expect(configPuts()).toHaveLength(1);
    expect(protect.disabled).toBe(false);
    expect(protect.value).toBe('34');
    expect(backend.snapshot.rvc_params!.protect).toBe(0.33);
  });

  it('前次参数写入在途时回退原值且期间收到兄弟字段 SSE 更新，仍发送回滚写入而不被吞掉', async () => {
    const backend = mockBackend(true);
    const original = backend.fetcher.getMockImplementation()!;
    let finishFirst!: () => void;
    let holdFirst = true;
    backend.fetcher.mockImplementation((path, init) => {
      if (path === '/api/v1/config' && init?.method === 'PUT' && holdFirst) {
        holdFirst = false;
        return new Promise<Response>(resolve => { finishFirst = () => resolve(original(path, init)); });
      }
      return original(path, init);
    });
    const root = mount(); await flush();
    const panel = section(root, '变声参数');
    const protect = panel.querySelector<HTMLInputElement>('#param-protect')!;

    // 1. 先拖到 99%（0.005）并等待 200ms 发出在途请求。
    protect.value = '99'; protect.dispatchEvent(new Event('input', { bubbles: true }));
    await vi.advanceTimersByTimeAsync(250); await flush();

    // 2. 立即回退到 34%（0.33），并在 200ms 防抖窗口内收到兄弟字段 pitch_shift 变化的 SSE（此时 protect 仍为 0.33）。
    protect.value = '34'; protect.dispatchEvent(new Event('input', { bubbles: true }));
    await vi.advanceTimersByTimeAsync(50);
    const stream = sources.find(item => item.url.endsWith('/events/status'))!;
    const siblingUpdated = { ...backend.snapshot, rvc_params: { ...backend.snapshot.rvc_params!, pitch_shift: 1, protect: 0.33 } };
    stream.dispatchEvent(new MessageEvent('status', { data: JSON.stringify(siblingUpdated) }));
    await nextTick();

    // 3. 200ms 到期后仍必须发出 ['rvc.protect', '0.33'] 回滚写入，最终后端稳定在 0.33。
    await vi.advanceTimersByTimeAsync(200); await flush();
    finishFirst(); await flush();

    const puts = backend.fetcher.mock.calls
      .filter(([path, init]) => path === '/api/v1/config' && init?.method === 'PUT')
      .map(([, init]) => JSON.parse(String(init?.body)));
    expect(puts).toEqual([
      { key: 'rvc.protect', value: '0.005' },
      { key: 'rvc.protect', value: '0.33' },
    ]);
    expect(backend.snapshot.rvc_params!.protect).toBe(0.33);
    expect(protect.value).toBe('34');
  });

  it('防抖窗口内 SSE 断连（ready=false, params=null）后重连，脏草稿重新调度发送而不永久滞留', async () => {
    const backend = mockBackend(true);
    const root = mount(); await flush();
    const panel = section(root, '变声参数');
    const index = panel.querySelector<HTMLInputElement>('#param-index_rate')!;
    const puts = () => backend.fetcher.mock.calls
      .filter(([path, init]) => path === '/api/v1/config' && init?.method === 'PUT')
      .map(([, init]) => JSON.parse(String(init?.body)));

    // 1. 拖动到 80%，在 100ms 时断开状态流。
    index.value = '80'; index.dispatchEvent(new Event('input', { bubbles: true }));
    await vi.advanceTimersByTimeAsync(100);
    const stream = sources.find(item => item.url.endsWith('/events/status'))!;
    stream.onerror?.(new Event('error'));
    await nextTick();
    expect(index.disabled).toBe(true);

    // 2. 越过原 200ms 窗口期间不发送写入。
    await vi.advanceTimersByTimeAsync(200); await flush();
    expect(puts()).toHaveLength(0);

    // 3. 等待 1000ms 指数退避重连后新状态流推入状态恢复 ready=true（后端仍为 index_rate: 0），200ms 后重新调度并发出 0.8。
    await vi.advanceTimersByTimeAsync(850);
    const reconnectedStream = sources.filter(item => item.url.endsWith('/events/status')).at(-1)!;
    reconnectedStream.dispatchEvent(new MessageEvent('status', { data: JSON.stringify(backend.snapshot) }));
    await nextTick();
    expect(index.disabled).toBe(false);
    await vi.advanceTimersByTimeAsync(250); await flush();

    expect(puts()).toEqual([{ key: 'rvc.index_rate', value: '0.8' }]);
    expect(backend.snapshot.rvc_params!.index_rate).toBe(0.8);
    expect(index.value).toBe('80');
  });

  it('ParamsPanel 独立边界：504 解锁不重发、兄弟更新保留在途回滚、ready 断连重连恢复调度', async () => {
    const onSet = vi.fn();
    const state = reactive({
      params: { pitch_shift: 0, index_rate: 0, rms_mix_rate: 1, protect: 0.33, f0_method: 'rmvpe' } as { pitch_shift: number; index_rate: number; rms_mix_rate: number; protect: number; f0_method: string } | null,
      modelId: 'model-a',
      manual: true,
      manualPending: null as boolean | null,
      sculptor: true,
      ready: true,
      blocked: false,
      presetDirty: false,
      presetBusy: false,
    });
    const root = mount(defineComponent({
      render: () => h(ParamsPanel, { ...state, onSet }),
    }));
    await nextTick();
    const protect = root.querySelector<HTMLInputElement>('#param-protect')!;
    const index = root.querySelector<HTMLInputElement>('#param-index_rate')!;

    // Case A: protect 提交后遇 blocked=true -> false（模拟 504 后核对），绝不重发
    protect.value = '70'; protect.dispatchEvent(new Event('input', { bubbles: true }));
    await vi.advanceTimersByTimeAsync(220);
    expect(onSet).toHaveBeenCalledTimes(1);
    state.blocked = true; await nextTick();
    state.blocked = false; await nextTick();
    await vi.advanceTimersByTimeAsync(300);
    expect(onSet).toHaveBeenCalledTimes(1);
    expect(protect.value).toBe('34');

    // Case B: protect 99% 在途 + 回退 34% + 兄弟 pitch_shift SSE 更新 -> 仍发出 0.33
    onSet.mockClear();
    protect.value = '99'; protect.dispatchEvent(new Event('input', { bubbles: true }));
    await vi.advanceTimersByTimeAsync(220);
    expect(onSet).toHaveBeenLastCalledWith('rvc.protect', '0.005');
    protect.value = '34'; protect.dispatchEvent(new Event('input', { bubbles: true }));
    await vi.advanceTimersByTimeAsync(50);
    state.params = { ...state.params!, pitch_shift: 1 };
    await nextTick();
    await vi.advanceTimersByTimeAsync(200);
    expect(onSet).toHaveBeenNthCalledWith(2, 'rvc.protect', '0.33');
    state.params = { ...state.params!, protect: 0.33 };
    await nextTick();

    // Case C: index_rate 80% 防抖中 ready=false, params=null -> ready=true, params={...}
    onSet.mockClear();
    index.value = '80'; index.dispatchEvent(new Event('input', { bubbles: true }));
    await vi.advanceTimersByTimeAsync(100);
    state.ready = false; state.params = null; await nextTick();
    await vi.advanceTimersByTimeAsync(250);
    expect(onSet).not.toHaveBeenCalled();
    state.ready = true; state.params = { pitch_shift: 1, index_rate: 0, rms_mix_rate: 1, protect: 0.33, f0_method: 'rmvpe' };
    await nextTick();
    await vi.advanceTimersByTimeAsync(220);
    expect(onSet).toHaveBeenCalledTimes(1);
    expect(onSet).toHaveBeenCalledWith('rvc.index_rate', '0.8');
  });

  it('一键试音校准在 manual=false/true 与无 sculptor 能力下均可见，精简提示并在无模型或未知结果时禁用', async () => {
    const backend = mockBackend(false);
    backend.snapshot.rvc!.capabilities = ['realtime', 'file'];
    const root = mount(); await flush();
    const panel = section(root, '变声参数');
    const calBtn = button(panel, '一键试音校准');
    expect(calBtn.disabled).toBe(false);
    expect(panel.textContent).not.toContain('点击后自然说话或唱歌约 5 秒，无需固定念词。');
    expect(panel.querySelector('input')).toBeNull();

    // manual=true 时同样可见且可用
    manualOption(panel, 'manual').click(); await flush();
    expect(button(panel, '一键试音校准').disabled).toBe(false);

    // model_id 为空时禁用
    backend.snapshot.rvc!.model_id = null;
    sources.find(item => item.url.endsWith('/events/status'))!.dispatchEvent(new MessageEvent('status', { data: JSON.stringify(backend.snapshot) }));
    await nextTick();
    expect(button(panel, '一键试音校准').disabled).toBe(true);
  });

  it('一键试音校准在采音与分析期全卡接管展示大号倒计时、扬声器静音提示并锁定冲突控件，预览隐藏内部遥测', async () => {
    const backend = mockBackend(true);
    const original = backend.fetcher.getMockImplementation()!;
    let resolveCalibrate!: (resp: Response) => void;
    backend.fetcher.mockImplementation((path, init) => {
      if (path === '/api/v1/rvc/calibrate' && init?.method === 'POST') {
        return new Promise<Response>(resolve => { resolveCalibrate = resolve; });
      }
      return original(path, init);
    });
    const root = mount(); await flush();
    const paramsSection = () => root.querySelector<HTMLElement>('section[aria-label="变声参数"]')!;
    button(paramsSection(), '一键试音校准').click();
    await nextTick();

    // t=0: 全卡接管视图取代标题/调参栏/滑块；大号倒计时 5 s + 扬声器静音徽章，路由与切模锁定
    const takeover = paramsSection().querySelector('.calibrate-takeover');
    expect(takeover).not.toBeNull();
    expect(paramsSection().querySelector('h2')).toBeNull();
    expect(paramsSection().querySelector('.manual-segmented')).toBeNull();
    expect(paramsSection().querySelector('.param-list')).toBeNull();
    expect(takeover!.textContent).toContain('正在采音');
    expect(takeover!.textContent).toContain('扬声器已静音');
    expect(takeover!.textContent).toContain('自然说话或唱歌即可');
    expect(takeover!.querySelector('.calibrate-takeover-timer')?.textContent?.trim()).toBe('5 s');
    expect(routeButtons(root).every(btn => btn.disabled)).toBe(true);

    // 切到模型页确认切换按钮也被锁定
    openModelsPage(root, '切换 / 管理'); await nextTick();
    expect(iconButton(root, '切换模型 model-b').disabled).toBe(true);
    button(root, '返回控制台').click(); await nextTick();

    // 倒计时 5 -> 4 -> 1 -> 全卡接管「正在分析评分」与不确定进度条
    await vi.advanceTimersByTimeAsync(1000); await nextTick();
    expect(paramsSection().querySelector('.calibrate-takeover-timer')?.textContent?.trim()).toBe('4 s');
    await vi.advanceTimersByTimeAsync(3000); await nextTick();
    expect(paramsSection().querySelector('.calibrate-takeover-timer')?.textContent?.trim()).toBe('1 s');
    await vi.advanceTimersByTimeAsync(1000); await nextTick();
    expect(paramsSection().textContent).toContain('正在分析评分');
    expect(paramsSection().querySelector('.m3-progress-indeterminate')).not.toBeNull();

    resolveCalibrate(jsonResponse({
      pitch_shift: -3,
      index_rate: 0.0,
      protect: 0.33,
      rms_mix_rate: 0.25,
      diagnostics: {
        user_median_f0_hz: 140.2,
        target_f0_hz: 210.5,
        voiced_frames: 120,
        voiced_duration_s: 1.2,
        input_peak_dbfs: -3.5,
        noise_floor_dbfs: -52.0,
        snr_db: 48.5,
        has_index: false,
      },
    }));
    await flush();

    // 退出全卡接管，恢复正常标题与预览卡：保留 4 项推荐参数与无 .index 提醒，不展示内部 Hz/帧/dBFS 遥测
    const updatedPanel = section(root, '变声参数');
    expect(updatedPanel.querySelector('.calibrate-takeover')).toBeNull();
    expect(updatedPanel.textContent).toContain('校准推荐参数');
    expect(updatedPanel.textContent).toContain('-3 半音');
    expect(updatedPanel.textContent).toContain('0%');
    expect(updatedPanel.textContent).toContain('34%');
    expect(updatedPanel.textContent).toContain('75%');
    expect(updatedPanel.textContent).not.toContain('140.2 Hz');
    expect(updatedPanel.textContent).not.toContain('120 帧');
    expect(updatedPanel.textContent).not.toContain('dBFS');
    expect(updatedPanel.textContent).not.toContain('查看详细检测数据');
    expect(updatedPanel.textContent).toContain('当前模型无有效 .index，已跳过索引与保护搜索，保持默认回退（0% / 34%）。');
    // 预览阶段绝不修改后端参数
    expect(backend.snapshot.rvc_params!.pitch_shift).toBe(0);
    expect(routeButtons(root).every(btn => !btn.disabled)).toBe(true);
  });

  it('应用推荐参数先取消待发滑块防抖，再按四参数+manual_params顺序串行写回且不保存预设', async () => {
    const backend = mockBackend(true);
    backend.snapshot.rvc_params!.pitch_shift = 2;
    const root = mount(); await flush();
    const panel = section(root, '变声参数');

    // 先拖动滑块留下未到期的 200 ms 防抖草稿
    const indexSlider = panel.querySelector<HTMLInputElement>('#param-index_rate')!;
    indexSlider.value = '88'; indexSlider.dispatchEvent(new Event('input', { bubbles: true }));
    await vi.advanceTimersByTimeAsync(100);

    button(panel, '一键试音校准').click(); await flush();
    // 校准 mock 返回 pitch_shift: 4, index_rate: 0.5, protect: 0.33, rms_mix_rate: 0.25
    expect(panel.textContent).toContain('校准推荐参数');
    button(panel, '应用推荐参数').click(); await flush();
    // 等足时间确认先前 88% 防抖草稿不会在解锁后覆盖回来
    await vi.advanceTimersByTimeAsync(500); await flush();

    const puts = backend.fetcher.mock.calls
      .filter(([path, init]) => path === '/api/v1/config' && init?.method === 'PUT')
      .map(([, init]) => JSON.parse(String(init?.body)));
    expect(puts).toEqual([
      { key: 'rvc.pitch_shift', value: '4' },
      { key: 'rvc.index_rate', value: '0.5' },
      { key: 'rvc.protect', value: '0.33' },
      { key: 'rvc.rms_mix_rate', value: '0.25' },
      { key: 'rvc.manual_params', value: 'true' },
    ]);
    expect(backend.fetcher.mock.calls.some(([path]) => path === '/api/v1/preset/save')).toBe(false);
    expect(backend.snapshot.rvc_params!.index_rate).toBe(0.5);
    expect(backend.snapshot.rvc_params!.protect).toBe(0.33);
    expect(backend.snapshot.rvc_manual_params).toBe(true);
    expect(panel.textContent).not.toContain('校准推荐参数');
  });

  it('校准失败 409/400 保持可用；校准 504 resultUnknown 锁定直至刷新核对；串行应用部分失败保留预览与未知锁', async () => {
    // Case A: 校准 409 NotReady
    const backendA = mockBackend(false);
    const origA = backendA.fetcher.getMockImplementation()!;
    backendA.fetcher.mockImplementation((path, init) => {
      if (path === '/api/v1/rvc/calibrate') return Promise.resolve(errorResponse('NotReady', 'sculptor.json 缺失', 409));
      return origA(path, init);
    });
    const rootA = mount(); await flush();
    const panelA = section(rootA, '变声参数');
    button(panelA, '一键试音校准').click(); await flush();
    expect(panelA.textContent).toContain('当前模型缺少目标音高配置（sculptor.json）');
    expect(panelA.textContent).not.toContain('NotReady：');
    expect(button(panelA, '一键试音校准').disabled).toBe(false);
    expect(manualOption(panelA, 'manual').disabled).toBe(false);

    // Case B: 校准 504 resultUnknown -> 锁定，刷新拉回最新状态后自动解锁
    const backendB = mockBackend(false);
    const origB = backendB.fetcher.getMockImplementation()!;
    let failCal = true;
    backendB.fetcher.mockImplementation((path, init) => {
      if (path === '/api/v1/rvc/calibrate' && failCal) {
        failCal = false;
        return Promise.resolve(errorResponse('GatewayTimeout', '控制请求超时，执行结果未知', 504));
      }
      return origB(path, init);
    });
    const rootB = mount(); await flush();
    const voiceCardB = section(rootB, '变声参数');
    const panelB = section(rootB, '变声参数');
    button(panelB, '一键试音校准').click(); await flush();
    expect(voiceCardB.textContent).toContain('执行结果未知');
    expect(button(panelB, '一键试音校准').disabled).toBe(true);
    iconButton(rootB, '刷新').click(); await flush();
    await vi.advanceTimersByTimeAsync(300); await flush();
    expect(voiceCardB.textContent).not.toContain('执行结果未知');
    expect(button(panelB, '一键试音校准').disabled).toBe(false);

    // Case C: 串行应用第 3 步 (rvc.protect) 400 错误 -> 中止 4-5 步、保留预览卡、可重试成功
    const backendC = mockBackend(false);
    const origC = backendC.fetcher.getMockImplementation()!;
    let failProtect = true;
    backendC.fetcher.mockImplementation((path, init) => {
      if (path === '/api/v1/config' && init?.method === 'PUT') {
        const payload = JSON.parse(String(init.body));
        if (payload.key === 'rvc.protect' && failProtect) {
          failProtect = false;
          return Promise.resolve(errorResponse('InvalidArgument', 'protect 超出范围', 400));
        }
      }
      return origC(path, init);
    });
    const rootC = mount(); await flush();
    const panelC = section(rootC, '变声参数');
    button(panelC, '一键试音校准').click(); await flush();
    button(panelC, '应用推荐参数').click(); await flush();
    const putsC1 = backendC.fetcher.mock.calls
      .filter(([path, init]) => path === '/api/v1/config' && init?.method === 'PUT')
      .map(([, init]) => JSON.parse(String(init?.body)).key);
    expect(putsC1).toEqual(['rvc.pitch_shift', 'rvc.index_rate', 'rvc.protect']);
    expect(panelC.textContent).toContain('protect 超出范围');
    expect(panelC.textContent).not.toContain('InvalidArgument：');
    expect(panelC.textContent).toContain('校准推荐参数');
    // 重试成功
    button(panelC, '应用推荐参数').click(); await flush(); await flush();
    await vi.advanceTimersByTimeAsync(300); await flush();
    expect(panelC.textContent).not.toContain('校准推荐参数');
    expect(panelC.textContent).not.toContain('InvalidArgument');
    expect(backendC.snapshot.rvc_manual_params).toBe(true);

    // Case D: 串行应用第 3 步 504 resultUnknown -> 立即中止、禁止自动重试、锁定直至刷新拉回状态自动解锁
    const backendD = mockBackend(false);
    const origD = backendD.fetcher.getMockImplementation()!;
    let timeoutProtect = true;
    backendD.fetcher.mockImplementation((path, init) => {
      if (path === '/api/v1/config' && init?.method === 'PUT') {
        const payload = JSON.parse(String(init.body));
        if (payload.key === 'rvc.protect' && timeoutProtect) {
          timeoutProtect = false;
          return Promise.resolve(errorResponse('GatewayTimeout', '控制请求超时，执行结果未知', 504));
        }
      }
      return origD(path, init);
    });
    const rootD = mount(); await flush();
    const voiceCardD = section(rootD, '变声参数');
    const panelD = section(rootD, '变声参数');
    button(panelD, '一键试音校准').click(); await flush();
    button(panelD, '应用推荐参数').click(); await flush();
    await vi.advanceTimersByTimeAsync(500); await flush();
    const putsD = backendD.fetcher.mock.calls
      .filter(([path, init]) => path === '/api/v1/config' && init?.method === 'PUT')
      .map(([, init]) => JSON.parse(String(init?.body)).key);
    expect(putsD).toEqual(['rvc.pitch_shift', 'rvc.index_rate', 'rvc.protect']);
    expect(voiceCardD.textContent).toContain('执行结果未知');
    expect(button(panelD, '应用推荐参数').disabled).toBe(true);
    iconButton(rootD, '刷新').click(); await flush();
    await vi.advanceTimersByTimeAsync(300); await flush();
    expect(voiceCardD.textContent).not.toContain('执行结果未知');
    expect(button(panelD, '应用推荐参数').disabled).toBe(false);
  });

  it('预览期间切换模型自动清除旧模型的校准推荐结果', async () => {
    const backend = mockBackend(false);
    const root = mount(); await flush();
    const panel = section(root, '变声参数');
    button(panel, '一键试音校准').click(); await flush();
    expect(panel.textContent).toContain('校准推荐参数');

    openModelsPage(root, '切换 / 管理'); await nextTick();
    iconButton(root, '切换模型 model-b').click(); await flush();
    button(root, '返回控制台').click(); await nextTick();
    expect(section(root, '变声参数').textContent).not.toContain('校准推荐参数');
  });

  it('校准在途收到 SSE 切换模型推送时丢弃过期结果、不打开预览且零参数写回', async () => {
    const backend = mockBackend(false);
    const original = backend.fetcher.getMockImplementation()!;
    let resolveCalibrate!: (resp: Response) => void;
    backend.fetcher.mockImplementation((path, init) => {
      if (path === '/api/v1/rvc/calibrate' && init?.method === 'POST') {
        return new Promise<Response>(resolve => { resolveCalibrate = resolve; });
      }
      return original(path, init);
    });
    const root = mount(); await flush();
    const panel = section(root, '变声参数');

    button(panel, '一键试音校准').click(); await nextTick();
    expect(root.querySelector('section[aria-label="变声参数"]')!.textContent).toContain('正在采音');
    expect(root.querySelector('.calibrate-takeover-timer')?.textContent?.trim()).toBe('5 s');

    // 校准仍在途时，SSE 将当前模型从 model-a 切到 model-b
    backend.snapshot.rvc!.model_id = 'model-b';
    sources.find(item => item.url.endsWith('/events/status'))!
      .dispatchEvent(new MessageEvent('status', { data: JSON.stringify(backend.snapshot) }));
    await nextTick();

    resolveCalibrate(jsonResponse({
      pitch_shift: 7,
      index_rate: 0.6,
      protect: 0.2,
      rms_mix_rate: 0.3,
      diagnostics: {
        user_median_f0_hz: 150.0,
        target_f0_hz: 225.0,
        voiced_frames: 180,
        voiced_duration_s: 1.8,
        input_peak_dbfs: -4.0,
        noise_floor_dbfs: -50.0,
        snr_db: 46.0,
        has_index: true,
      },
    }));
    await flush();

    const updatedPanel = section(root, '变声参数');
    expect(updatedPanel.textContent).not.toContain('校准推荐参数');
    expect(updatedPanel.querySelectorAll('button').length).toBeGreaterThan(0);
    expect([...updatedPanel.querySelectorAll('button')].some(b => b.textContent?.trim() === '应用推荐参数')).toBe(false);
    expect(updatedPanel.textContent).toContain('当前模型已变更，请重新试音校准。');
    expect(button(updatedPanel, '一键试音校准').disabled).toBe(false);
    expect(backend.fetcher.mock.calls.filter(([path, init]) => path === '/api/v1/config' && init?.method === 'PUT')).toHaveLength(0);
  });

  it('校准在途模型卸载（model_id=null）时丢弃结果并禁用应用按钮', async () => {
    const backend = mockBackend(false);
    const original = backend.fetcher.getMockImplementation()!;
    let resolveCalibrate!: (resp: Response) => void;
    backend.fetcher.mockImplementation((path, init) => {
      if (path === '/api/v1/rvc/calibrate' && init?.method === 'POST') {
        return new Promise<Response>(resolve => { resolveCalibrate = resolve; });
      }
      return original(path, init);
    });
    const root = mount(); await flush();
    const panel = section(root, '变声参数');

    button(panel, '一键试音校准').click(); await nextTick();

    // 校准仍在途时，SSE 将 model_id 置为 null
    backend.snapshot.rvc!.model_id = null;
    sources.find(item => item.url.endsWith('/events/status'))!
      .dispatchEvent(new MessageEvent('status', { data: JSON.stringify(backend.snapshot) }));
    await nextTick();

    resolveCalibrate(jsonResponse({
      pitch_shift: 5,
      index_rate: 0.5,
      protect: 0.33,
      rms_mix_rate: 0.25,
      diagnostics: {
        user_median_f0_hz: 160.0,
        target_f0_hz: 220.0,
        voiced_frames: 150,
        voiced_duration_s: 1.5,
        input_peak_dbfs: -5.0,
        noise_floor_dbfs: -51.0,
        snr_db: 46.0,
        has_index: true,
      },
    }));
    await flush();

    const updatedPanel = section(root, '变声参数');
    expect(updatedPanel.textContent).not.toContain('校准推荐参数');
    expect([...updatedPanel.querySelectorAll('button')].some(b => b.textContent?.trim() === '应用推荐参数')).toBe(false);
    expect(updatedPanel.textContent).toContain('当前模型已变更，请重新试音校准。');
    expect(button(updatedPanel, '一键试音校准').disabled).toBe(true);
    expect(backend.fetcher.mock.calls.filter(([path, init]) => path === '/api/v1/config' && init?.method === 'PUT')).toHaveLength(0);

    // 独立 ParamsPanel 组件边界：预览存在但 modelId 为 null 时「应用推荐参数」必须禁用且不触发事件
    const onApplyCalibration = vi.fn();
    const state = reactive({
      params: { pitch_shift: 0, index_rate: 0, rms_mix_rate: 1, protect: 0.33, f0_method: 'rmvpe' },
      modelId: null as string | null,
      manual: false,
      manualPending: null as boolean | null,
      sculptor: false,
      ready: true,
      blocked: false,
      presetDirty: false,
      presetBusy: false,
      calibrationPhase: 'preview' as const,
      calibrationCountdown: 0,
      calibrationResult: {
        pitch_shift: 5,
        index_rate: 0.5,
        protect: 0.33,
        rms_mix_rate: 0.25,
        diagnostics: {
          user_median_f0_hz: 160.0,
          target_f0_hz: 220.0,
          voiced_frames: 150,
          voiced_duration_s: 1.5,
          input_peak_dbfs: -5.0,
          noise_floor_dbfs: -51.0,
          snr_db: 46.0,
          has_index: true,
        },
      },
    });
    const standalone = mount(defineComponent({
      render: () => h(ParamsPanel, { ...state, onApplyCalibration }),
    }));
    await nextTick();
    const applyBtn = button(standalone, '应用推荐参数');
    expect(applyBtn.disabled).toBe(true);
    applyBtn.click();
    expect(onApplyCalibration).not.toHaveBeenCalled();

    state.modelId = 'model-a';
    await nextTick();
    expect(applyBtn.disabled).toBe(false);
  });

  it('试音采集不过关时明确展示中文原因与建议，不暴露英文错误码与调试参数', async () => {
    const voicedErr = formatCalibrateError('InvalidArgument', 'insufficient voiced speech (24 frames / 0.24s < 0.50 s)');
    expect(voicedErr).toContain('有效人声不足');
    expect(voicedErr).toContain('0.2 秒');
    expect(voicedErr).not.toMatch(/InvalidArgument|frames/i);

    const quietErr = formatCalibrateError('InvalidArgument', 'input audio is silent or too quiet (input_peak=-54.71 dBFS, max_frame=-66.71 dBFS)');
    expect(quietErr).toContain('几乎没有收到声音');
    expect(quietErr).not.toMatch(/dBFS|input_peak/i);

    const clipErr = formatCalibrateError('InvalidArgument', 'input audio is clipping (peak=1.0000, peak_dbfs=0.00, clip_ratio=0.1550)');
    expect(clipErr).toContain('爆音失真');
    expect(clipErr).not.toMatch(/clip_ratio|peak_dbfs/i);

    const snrErr = formatCalibrateError('InvalidArgument', 'low SNR (6.75 dB < 10.0 dB, noise_floor=-25.41 dBFS)');
    expect(snrErr).toContain('环境噪声偏大');
    expect(snrErr).not.toMatch(/noise_floor|dBFS/i);

    const backend = mockBackend(false);
    const orig = backend.fetcher.getMockImplementation()!;
    backend.fetcher.mockImplementation((path, init) => {
      if (path === '/api/v1/rvc/calibrate') {
        return Promise.resolve(errorResponse('InvalidArgument', 'insufficient voiced speech (18 frames / 0.18s < 0.50 s)', 400));
      }
      return orig(path, init);
    });
    const root = mount(); await flush();
    const panel = section(root, '变声参数');
    button(panel, '一键试音校准').click(); await flush();
    expect(panel.textContent).toContain('有效人声不足');
    expect(panel.textContent).not.toContain('InvalidArgument');
    expect(panel.textContent).not.toContain('frames');
  });

  it('操作报错保持展示不自动消失，直到手动关闭或再次操作；待核对提示提供「立即刷新」按钮', async () => {
    vi.useFakeTimers();
    try {
      const backend = mockBackend(false);
      const orig = backend.fetcher.getMockImplementation()!;
      let mode = 'err';
      backend.fetcher.mockImplementation((path, init) => {
        if (path === '/api/v1/rvc/calibrate' && mode === 'err') {
          return Promise.resolve(errorResponse('InvalidArgument', 'insufficient voiced speech (10 frames / 0.10s < 0.50 s)', 400));
        }
        if (path === '/api/v1/mute' && mode === 'unknown') {
          mode = 'ok';
          return Promise.resolve(errorResponse('GatewayTimeout', '网关超时', 504));
        }
        return orig(path, init);
      });
      const root = mount();
      await vi.advanceTimersByTimeAsync(0);
      const panel = section(root, '变声参数');
      button(panel, '一键试音校准').click();
      await vi.advanceTimersByTimeAsync(0);
      expect(panel.textContent).toContain('有效人声不足');

      // 超过原 8 秒阈值后报错依然清晰保留，不自动溜走。
      await vi.advanceTimersByTimeAsync(12000);
      expect(panel.textContent).toContain('有效人声不足');

      // 用户手动关闭后清除。
      iconButton(panel, '关闭提示').click();
      await vi.advanceTimersByTimeAsync(300);
      expect(panel.textContent).not.toContain('有效人声不足');

      // 结果未知时，PendingResult 内直接提供「立即刷新」按钮，点击后立刻拉取状态自动解锁。
      mode = 'unknown';
      section(root, '设备').querySelector<HTMLInputElement>('input[type=checkbox]')!.click();
      await vi.advanceTimersByTimeAsync(0);
      const pending = section(root, '路由').parentElement!.querySelector('.pending-box') as HTMLElement;
      expect(pending.getAttribute('role')).toBe('alert');
      expect(pending.textContent).toContain('执行结果未知');
      button(pending, '立即刷新').click();
      await vi.advanceTimersByTimeAsync(300);
      expect(section(root, '路由').parentElement!.querySelector('.pending-box')).toBeNull();
    } finally {
      vi.useRealTimers();
    }
  });

  it('削波告警在 10 秒无新增后自动收起，再次削波重新亮起并支持手动关闭', async () => {
    vi.useFakeTimers();
    try {
      const aecState = reactive({
        enabled: true, backend: 'webrtc-aec3', active: true, delay_ms: 16, erle_db: 0.2,
        ref_dropped: 0, ref_underruns: 0, resets: 0, capture_clips: 12, last_error: null,
      });
      const status = reactive(statusFixture());
      (status.pre as NonNullable<typeof status.pre> & { aec?: unknown }).aec = aecState;
      const standalone = mount(defineComponent({
        render: () => h(DevicesPanel, {
          status,
          baselines: { capture: 'mic-a', playback: 'speaker-a' },
          devices: [],
          ready: true,
          busy: false,
        }),
      }));
      await nextTick();
      expect(standalone.textContent).toContain('削波 12');

      await vi.advanceTimersByTimeAsync(10000);
      await nextTick();
      expect(standalone.textContent).not.toContain('削波');

      aecState.capture_clips = 15;
      await nextTick();
      expect(standalone.textContent).toContain('削波 3');

      iconButton(standalone, '关闭提示').click();
      await nextTick();
      expect(standalone.textContent).not.toContain('削波');
    } finally {
      vi.useRealTimers();
    }
  });

  it('播放欠载与采集溢出已恢复告警中文化并 10 秒无新增自动收起，真设备错误保持常驻', async () => {
    vi.useFakeTimers();
    try {
      const status = reactive(statusFixture());
      status.pre!.last_error = 'playback underrun recovered (total 1)';
      const standalone = mount(defineComponent({
        render: () => h(DevicesPanel, {
          status,
          baselines: { capture: 'mic-a', playback: 'speaker-a' },
          devices: [],
          ready: true,
          busy: false,
        }),
      }));
      await nextTick();
      expect(standalone.textContent).toContain('播放缓冲发生短暂欠载并已恢复（近期 1 次）');
      expect(standalone.textContent).not.toContain('playback underrun recovered');

      await vi.advanceTimersByTimeAsync(10000);
      await nextTick();
      expect(standalone.textContent).not.toContain('播放缓冲发生短暂欠载');

      status.pre!.last_error = 'playback underrun recovered (total 3)';
      await nextTick();
      expect(standalone.textContent).toContain('播放缓冲发生短暂欠载并已恢复（近期 2 次）');

      iconButton(standalone, '关闭提示').click();
      await nextTick();
      expect(standalone.textContent).not.toContain('播放缓冲发生短暂欠载');

      status.pre!.last_error = 'capture overrun recovered (total 1)';
      await nextTick();
      expect(standalone.textContent).toContain('采集缓冲发生短暂溢出并已恢复（近期 1 次）');
      await vi.advanceTimersByTimeAsync(10000);
      await nextTick();
      expect(standalone.textContent).not.toContain('采集缓冲发生短暂溢出');

      status.pre!.last_error = 'playback open (speaker-a): ENODEV';
      await nextTick();
      await vi.advanceTimersByTimeAsync(15000);
      await nextTick();
      expect(standalone.textContent).toContain('playback open (speaker-a): ENODEV');
    } finally {
      vi.useRealTimers();
    }
  });

  it('按需刷新：普通写入与局部刷新绝不误拉设备与模型列表，系统拉起与断线恢复才全量补拉', async () => {
    const backend = mockBackend(true);
    backend.snapshot.output_mode = { requested: 'broadcast', applied: 'broadcast', phase: 'applied', last_error: null };
    backend.snapshot.bridge!.speech_enabled = true;
    (backend.snapshot.pre as NonNullable<typeof backend.snapshot.pre> & Record<string, unknown>).aec = {
      enabled: false, backend: 'webrtc-aec3', active: false, delay_ms: null, erle_db: null,
      ref_dropped: 0, ref_underruns: 0, resets: 0, capture_clips: 0, last_error: null,
    };
    (backend.snapshot.pre as NonNullable<typeof backend.snapshot.pre> & Record<string, unknown>).dsp = {
      denoise: true, gate: false, agc: false, limiter: false,
    };
    const root = mount(); await flush();
    const paths = () => backend.fetcher.mock.calls.map(([path]) => String(path));

    // 1. 切路由、切翻译、清播报、开 AEC、调软件增益、停服：只拉 /health + /status，不拉 /devices、/models、/preset、/config?key=pre.*
    backend.fetcher.mockClear();
    button(section(root, '播报设置'), '清除播报队列').click(); await flush();
    section(root, '路由').querySelector<HTMLButtonElement>('.translate-toggle')!.click(); await flush();
    routeButton(root, 'rvc').click(); await flush();
    const aecBtn = [...section(root, '设备').querySelectorAll('button')].find(el => el.textContent?.includes('回声消除 (AEC)'))!;
    aecBtn.click(); await flush();
    iconButton(section(root, '设备'), '提高软件增益').click(); await flush();
    expect(paths().some(p => p === '/api/v1/devices' || p === '/api/v1/models' || p === '/api/v1/preset' || p.startsWith('/api/v1/config?key=pre.'))).toBe(false);

    // 2. 保存/恢复预设只拉 /preset，不拉 /models 或 /devices
    backend.markPresetDirty(); iconButton(root, '刷新').click(); await flush();
    backend.fetcher.mockClear();
    iconButton(root, '保存为 default 预设').click(); await flush();
    expect(paths()).toEqual(['/api/v1/preset/save', '/api/v1/health', '/api/v1/status', '/api/v1/preset']);

    // 3. 文件转换局部「刷新」只拉 /health + /status + /files，不拉 /devices 或 /models
    backend.fetcher.mockClear();
    iconButton(section(root, '文件转换'), '刷新').click(); await flush();
    expect(paths()).toEqual(['/api/v1/health', '/api/v1/status', '/api/v1/files']);

    // 4. 停止系统不拉 /models、/preset、/devices；启动系统按全量拉起补齐全部资源
    backend.fetcher.mockClear();
    button(root, '停止系统').click(); await flush();
    expect(paths()).toEqual(['/api/v1/system/down', '/api/v1/health', '/api/v1/status']);

    backend.fetcher.mockClear();
    button(root, '启动系统').click(); await flush();
    expect(paths()).toContain('/api/v1/devices');
    expect(paths()).toContain('/api/v1/models');
    expect(paths()).toContain('/api/v1/preset');
    expect(paths()).toContain('/api/v1/config?key=pre.capture_device');
    expect(paths()).toContain('/api/v1/config?key=pre.playback_device');

    // 5. 适配器短暂离线后在定时轮询中恢复：自动全量补拉设备与模型列表
    const original = backend.fetcher.getMockImplementation()!;
    let offline = true;
    backend.fetcher.mockImplementation((path, init) => offline && path === '/api/v1/health'
      ? Promise.reject(new TypeError('offline')) : original(path, init));
    await vi.advanceTimersByTimeAsync(3000); await flush();
    const banner = root.querySelector('[aria-label="系统连接状态"]')!;
    expect(banner.textContent).toContain('无法连接到设备服务');
    expect(toastStack()?.textContent ?? '').not.toContain('无法连接到设备服务');
    offline = false;
    backend.fetcher.mockClear();
    await vi.advanceTimersByTimeAsync(3000); await flush();
    expect(paths()).toContain('/api/v1/devices');
    expect(paths()).toContain('/api/v1/models');
    expect(paths()).toContain('/api/v1/preset');
  });

  it('SSE 在线时幂等写入 504 由定时 HTTP 轮询自动解锁；文件暂停自动解锁而文件提交保留人工确认', async () => {
    const backend = mockBackend();
    const original = backend.fetcher.getMockImplementation()!;
    let failMute = true;
    let failPause = true;
    backend.fetcher.mockImplementation((path, init) => {
      if (path === '/api/v1/mute' && failMute) {
        failMute = false;
        return Promise.resolve(errorResponse('GatewayTimeout', '网关超时', 504));
      }
      if (path === '/api/v1/files/pause' && failPause) {
        failPause = false;
        return Promise.resolve(errorResponse('GatewayTimeout', '网关超时', 504));
      }
      return original(path, init);
    });
    const root = mount(); await flush();
    const statusStream = sources.find(item => item.url.endsWith('/events/status'))!;
    statusStream.onopen?.(new Event('open'));
    statusStream.dispatchEvent(new MessageEvent('status', { data: JSON.stringify(backend.snapshot) }));
    await nextTick();

    // 1. 静音（幂等）504 后，即使 SSE 立即推送状态也不会提前解锁；3 s 定时轮询主动发 HTTP GET /status 后自动解锁。
    section(root, '设备').querySelector<HTMLInputElement>('input[type=checkbox]')!.click(); await flush();
    expect(section(root, '路由').parentElement!.textContent).toContain('执行结果未知');
    statusStream.dispatchEvent(new MessageEvent('status', { data: JSON.stringify(backend.snapshot) }));
    await nextTick();
    expect(section(root, '路由').parentElement!.textContent).toContain('执行结果未知');
    await vi.advanceTimersByTimeAsync(3000); await flush();
    await vi.advanceTimersByTimeAsync(300); await flush();
    expect(section(root, '路由').parentElement!.textContent).not.toContain('执行结果未知');

    // 2. 文件暂停（幂等）504 不展示人工按钮，轮询拉回队列后自动解锁；文件提交（不可幂等）仍保留「已核对队列」人工按钮。
    const files = section(root, '文件转换');
    iconButton(files, '暂停队列').click(); await flush();
    expect(files.textContent).toContain('执行结果未知');
    expect([...files.querySelectorAll('button')].some(el => el.textContent?.trim() === '已核对队列')).toBe(false);
    await vi.advanceTimersByTimeAsync(3000); await flush();
    await vi.advanceTimersByTimeAsync(300); await flush();
    expect(files.textContent).not.toContain('执行结果未知');

    backend.failSubmit();
    pickFile(files, 'sample.wav'); await flush();
    expect(button(files, '已核对队列').disabled).toBe(true);
    await vi.advanceTimersByTimeAsync(3000); await flush();
    expect(files.textContent).toContain('执行结果未知');
    expect(button(files, '已核对队列').disabled).toBe(false);
  });

  it('手动刷新在途不闪烁为未知状态，热切输出声卡设为默认支持无重启保存', async () => {
    const backend = mockBackend();
    const original = backend.fetcher.getMockImplementation()!;
    let releaseStatus: ((res: Response) => void) | undefined;
    backend.fetcher.mockImplementation((path, init) => {
      if (path === '/api/v1/status' && releaseStatus === undefined && backend.fetcher.mock.calls.filter(([p]) => p === '/api/v1/status').length >= 2) {
        return new Promise<Response>(resolve => { releaseStatus = resolve; });
      }
      if (path === '/api/v1/config' && init?.method === 'PUT') {
        const body = JSON.parse(String(init.body));
        if (body.key === 'pre.playback_device') {
          return original(path, init).then(async () => jsonResponse({ ...body, restart_required: false, affected: [] }));
        }
      }
      return original(path, init);
    });
    const root = mount(); await flush();

    // 手动刷新期间，页面保持在线与当前状态，不闪成未知。
    iconButton(root, '刷新').click(); await flush();
    expect(routeButtons(root).every(btn => !btn.disabled)).toBe(true);
    expect(section(root, '变声音色').textContent).not.toContain('状态未知');
    releaseStatus?.(jsonResponse(backend.snapshot));
    await flush();

    // 热切输出声卡到 speaker-b 后，设为默认（restart_required=false）不重启 pre 并清除差异按钮。
    const panel = section(root, '设备');
    const playback = root.querySelector<HTMLSelectElement>('#device-playback')!;
    playback.value = 'speaker-b'; playback.dispatchEvent(new Event('change', { bubbles: true })); await nextTick();
    iconButton(panel, '设置输出设备').click(); await flush();
    expect(toastStack()?.textContent).toContain('已切换输出设备：扬声器 B');
    expect(panel.textContent).toContain('当前仅临时生效');

    backend.fetcher.mockClear();
    button(panel, '设为默认').click(); await flush();
    expect(backend.fetcher.mock.calls.some(([p]) => p === '/api/v1/services/pre/restart')).toBe(false);
    expect(toastStack()?.textContent).toContain('已设为默认输出设备');
    expect(panel.textContent).not.toContain('当前仅临时生效');
    expect([...panel.querySelectorAll('button')].some(el => el.textContent?.trim() === '设为默认')).toBe(false);
  });

  it('字幕流持久数据错误在主界面展示单独降级提示，恢复正常数据后自动清除', async () => {
    mockBackend();
    const root = mount(); await flush();
    const emitSubError = () => {
      const stream = sources.filter(item => item.url.includes('/events/subtitles')).at(-1)!;
      stream.onerror?.(new MessageEvent('error', { data: JSON.stringify({ status: 'error', code: 'SourceUnavailable', reason: '字幕损坏', data: null }) }));
    };
    emitSubError(); await nextTick();
    expect(root.textContent).not.toContain('持续异常，已降级为低频重试');
    await vi.advanceTimersByTimeAsync(1000);
    emitSubError(); await nextTick();
    expect(root.textContent).not.toContain('持续异常，已降级为低频重试');
    await vi.advanceTimersByTimeAsync(2000);
    emitSubError(); await nextTick();
    const banner = root.querySelector('[aria-label="系统连接状态"]')!;
    expect(banner.textContent).toContain('实时字幕同步异常：字幕损坏（持续异常，已降级为低频重试）');
    expect(banner.textContent).not.toContain('SourceUnavailable');
    expect(toastStack()?.textContent ?? '').not.toContain('字幕损坏');

    await vi.advanceTimersByTimeAsync(10000);
    sendSubtitle('g1:10', { zh: '恢复', en: 'ok', translation_status: 'completed' });
    await vi.advanceTimersByTimeAsync(300); await flush();
    expect(root.textContent).not.toContain('持续异常，已降级为低频重试');
  });

  it('业务服务停止（status.pre=null）时禁用热切但保留「设为默认」入口以修改持久化声卡基线', async () => {
    const backend = mockBackend();
    backend.snapshot.pre = null;
    backend.snapshot.processes.pre.state = 'stopped';
    const root = mount(); await flush();
    const panel = section(root, '设备');

    // pre 未运行时热切按钮禁用，基线未改时不显示「设为默认」。
    expect(iconButton(panel, '设置输入设备').disabled).toBe(true);
    expect(iconButton(panel, '设置输出设备').disabled).toBe(true);
    expect([...panel.querySelectorAll('button')].some(el => el.textContent?.trim() === '设为默认')).toBe(false);

    // 切换输入下拉到 mic-b：显示「设为默认」，点击后经 PUT /api/v1/config 保存基线，不调用 /devices/use。
    const capture = root.querySelector<HTMLSelectElement>('#device-capture')!;
    capture.value = 'mic-b'; capture.dispatchEvent(new Event('change', { bubbles: true })); await nextTick();
    expect(iconButton(panel, '设置输入设备').disabled).toBe(true);
    backend.fetcher.mockClear();
    button(panel, '设为默认').click(); await flush();
    expect(backend.fetcher.mock.calls.some(([p]) => p === '/api/v1/devices/use')).toBe(false);
    expect(backend.fetcher.mock.calls.some(([p, init]) =>
      p === '/api/v1/config' && init?.method === 'PUT'
      && init.body === JSON.stringify({ key: 'pre.capture_device', value: 'mic-b' }),
    )).toBe(true);
    expect(capture.value).toBe('mic-b');
    expect([...panel.querySelectorAll('button')].some(el => el.textContent?.trim() === '设为默认')).toBe(false);
  });

  it('HTTP 状态查询在途遇 SSE 先推高版本号后断连，HTTP 返回后仍恢复 ready=true', async () => {
    const backend = mockBackend(); let ui!: ReturnType<typeof useConsole>;
    mount(defineComponent({ setup() { ui = useConsole(); return () => h('div'); } })); await flush();
    const stream = sources.find(item => item.url.endsWith('/events/status'))!;
    const original = backend.fetcher.getMockImplementation()!;
    let resolveStatus!: (res: Response) => void;
    backend.fetcher.mockImplementation((path, init) => path === '/api/v1/status'
      ? new Promise<Response>(resolve => { resolveStatus = resolve; }) : original(path, init));

    const reload = ui.reload(); await flush();
    // 在途期间 SSE 先推一次新快照，随后立刻断连把 statusFresh 置 false。
    const pushed = statusFixture();
    pushed.hw!.cpu_percent = 77;
    stream.dispatchEvent(new MessageEvent('status', { data: JSON.stringify(pushed) }));
    stream.onerror?.(new Event('error'));
    expect(ui.ready.value).toBe(false);

    // HTTP 状态查询成功返回后，必须恢复 ready=true，不卡死在未就绪。
    const httpSnap = statusFixture();
    httpSnap.hw!.cpu_percent = 55;
    resolveStatus(jsonResponse(httpSnap));
    await reload;
    expect(ui.ready.value).toBe(true);
    expect(ui.status.value?.hw?.cpu_percent).toBe(55);
  });

  it('重启 rvc 同步重拉 models 与 preset（不拉 devices），重启 pre 不拉 models 与 preset', async () => {
    const backend = mockBackend();
    const root = mount(); await flush();
    const paths = () => backend.fetcher.mock.calls.map(([p]) => String(p));

    backend.fetcher.mockClear();
    iconButton(section(root, '服务'), '重启 rvc').click(); await flush();
    expect(paths()).toContain('/api/v1/models');
    expect(paths()).toContain('/api/v1/preset');
    expect(paths()).not.toContain('/api/v1/devices');

    backend.fetcher.mockClear();
    iconButton(section(root, '服务'), '重启 pre').click(); await flush();
    expect(paths()).toEqual(['/api/v1/services/pre/restart', '/api/v1/health', '/api/v1/status']);
  });

  it('横向调参方式分段栏与右侧栏顺序（变声参数位于设备上方）符合控制台布局约定', async () => {
    mockBackend();
    const root = mount(); await flush();
    const panel = section(root, '变声参数');
    const devicesCard = section(root, '设备');
    // 变声参数在 DOM 顺序中位于设备卡片之前（桌面端与移动端一致）
    expect(Boolean(panel.compareDocumentPosition(devicesCard) & Node.DOCUMENT_POSITION_FOLLOWING)).toBe(true);
    expect(panel.classList.contains('order-3')).toBe(true);
    expect(devicesCard.parentElement?.classList.contains('order-4')).toBe(true);

    const group = panel.querySelector('.manual-segmented[role="radiogroup"]')!;
    expect(group).not.toBeNull();
    const autoBtn = manualOption(panel, 'auto');
    const manualBtn = manualOption(panel, 'manual');
    expect(autoBtn.classList.contains('is-active')).toBe(true);
    expect(manualBtn.classList.contains('is-active')).toBe(false);
    manualBtn.click(); await flush();
    expect(manualBtn.classList.contains('is-active')).toBe(true);
    expect(autoBtn.classList.contains('is-active')).toBe(false);
  });

  it('点击主页角色头像直接打开快速切换弹窗，支持搜索、切换模型、Escape 关闭与跳转到管理页', async () => {
    const backend = mockBackend();
    const root = mount(); await flush();
    const card = section(root, '变声音色');
    // 不再渲染独立的「快速切换」文字按钮，改由点击头像本身触发
    expect([...card.querySelectorAll('button')].some(b => b.textContent?.trim() === '快速切换')).toBe(false);
    const trigger = avatarTrigger(card);
    expect(trigger.disabled).toBe(false);
    expect(trigger.getAttribute('aria-label')).toBe('点击头像快速切换角色');
    expect(trigger.querySelector('.voice-avatar-badge')).not.toBeNull();

    // 1. 点击头像打开弹窗、按关键词搜索并直接切换到 model-b
    trigger.click(); await nextTick();
    const dialog = document.body.querySelector<HTMLElement>('[role="dialog"][aria-label="快速切换角色"]')!;
    expect(dialog).not.toBeNull();
    expect(dialog.querySelectorAll('[data-quick-model-id]')).toHaveLength(2);
    expect(iconButton(dialog, '快速切换模型 model-a').disabled).toBe(true);
    expect(iconButton(dialog, '快速切换模型 model-b').disabled).toBe(false);

    const search = dialog.querySelector<HTMLInputElement>('#quick-model-search')!;
    search.value = '晴空'; search.dispatchEvent(new Event('input', { bubbles: true })); await nextTick();
    expect(dialog.querySelectorAll('[data-quick-model-id]')).toHaveLength(1);
    iconButton(dialog, '快速切换模型 model-b').click(); await flush();

    expect(document.body.querySelector('[role="dialog"][aria-label="快速切换角色"]')).toBeNull();
    expect(card.textContent).toContain('晴空男声');
    expect(backend.snapshot.rvc?.model_id).toBe('model-b');

    // 2. 再次点击头像打开后按 Escape 关闭
    avatarTrigger(card).click(); await nextTick();
    expect(document.body.querySelector('[role="dialog"][aria-label="快速切换角色"]')).not.toBeNull();
    window.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape' })); await nextTick();
    expect(document.body.querySelector('[role="dialog"][aria-label="快速切换角色"]')).toBeNull();

    // 3. 点击「管理全部角色」关闭弹窗并进入独立模型管理页
    avatarTrigger(card).click(); await nextTick();
    button(document.body.querySelector('[role="dialog"][aria-label="快速切换角色"]')!, '管理全部角色').click(); await nextTick();
    expect(document.body.querySelector('[role="dialog"][aria-label="快速切换角色"]')).toBeNull();
    expect(window.location.hash).toBe('#models/switch');
  });

  it('导入进行中或状态未就绪时主页头像切换触发按钮禁用', async () => {
    const backend = mockBackend();
    backend.snapshot.model_import = modelImportFixture({
      state: 'running', job_id: 'imp-lock', model_id: 'new-voice', display_name: '导入中角色', stage: 'exporting', percent: 25,
    });
    const root = mount(); await flush();
    const card = section(root, '变声音色');
    const trigger = avatarTrigger(card);
    expect(trigger.disabled).toBe(true);
    expect(trigger.querySelector('.voice-avatar-badge')).toBeNull();
  });

  it('主页精简冗余小字与技术徽章，变声参数、设备、服务与文件卡片不堆砌工程遥测（诊断收拢至 INFO）', async () => {
    const backend = mockBackend(true);
    backend.snapshot.pre!.aec = {
      enabled: true, backend: 'webrtc-aec3', active: true, delay_ms: 96, erle_db: 0.2,
      erl_db: 20, divergent_fraction: 0, ref_dropped: 2, ref_underruns: 0, resets: 0, capture_clips: 0, last_error: null,
    };
    backend.snapshot.enhance = {
      backend: 'ulunas', frames_in: 100, frames_out: 100, sessions: 1, algorithm_delay_samples: 640, last_error: null,
    };
    const root = mount(); await flush();
    const paramsCard = section(root, '变声参数');
    expect(paramsCard.textContent).not.toContain('星野示例');
    expect(paramsCard.textContent).not.toContain('未加载');
    expect(paramsCard.textContent).not.toContain('音高提取');

    const devicesCard = section(root, '设备');
    expect(devicesCard.textContent).not.toContain('REALTIME');
    expect(devicesCard.textContent).not.toContain('实际：');
    expect(devicesCard.textContent).not.toContain('无硬件混音');
    expect(devicesCard.textContent).not.toContain('webrtc-aec3');
    expect(devicesCard.textContent).not.toContain('ERLE');

    const systemCard = section(root, '服务');
    expect(systemCard.textContent).not.toContain('增强后端');
    expect(systemCard.textContent).not.toContain('算法延迟');
    expect(systemCard.textContent).not.toContain('GPU 占用');

    const filesCard = section(root, '文件转换');
    expect(filesCard.textContent).not.toContain('未选择文件');
    expect(filesCard.textContent).not.toContain('0 项');

    const infoDrawer = root.querySelector('details.console-log')!;
    expect(infoDrawer.textContent).toContain('增强后端：ulunas');
    expect(infoDrawer.textContent).toContain('AEC webrtc-aec3');
  });

  it('单服务重启仅弹出一条重启过程 Toast（不冲突显示启动系统），且 Toast 悬停与聚焦状态互相独立', async () => {
    const backend = mockBackend(true);
    backend.snapshot.processes.rvc.state = 'restarting';
    const root = mount(); await flush();

    // 单服务 restarting 时只弹「正在重启变声引擎…」，不误弹「正在启动系统服务…」。
    const progressToasts = [...(toastStack()?.querySelectorAll('.toast-progress') ?? [])].map(el => el.textContent?.trim() ?? '');
    expect(progressToasts).toEqual(['正在重启变声引擎…']);

    // 同时悬停与聚焦通知时，仅移出鼠标不恢复倒计时；失去焦点后才恢复并自动消隐。
    backend.snapshot.processes.rvc.state = 'running';
    backend.markPresetDirty(); iconButton(root, '刷新').click(); await flush();
    iconButton(root, '保存为 default 预设').click(); await flush();
    const toast = () => toastStack()?.querySelector('.toast-info') as HTMLElement | null;
    expect(toast()?.textContent).toContain('已保存为默认参数');
    await vi.advanceTimersByTimeAsync(2000); await flush();
    toast()!.dispatchEvent(new MouseEvent('mouseenter'));
    toast()!.dispatchEvent(new FocusEvent('focusin', { bubbles: true }));
    await nextTick();
    toast()!.dispatchEvent(new MouseEvent('mouseleave'));
    await nextTick();
    await vi.advanceTimersByTimeAsync(4000); await flush();
    expect(toast()?.textContent).toContain('已保存为默认参数');
    toast()!.dispatchEvent(new FocusEvent('focusout', { bubbles: true, relatedTarget: document.body }));
    await nextTick();
    await vi.advanceTimersByTimeAsync(1800); await flush();
    expect(toast()).toBeNull();
  });

  it('Toast 挂载于 body 顶层，滚顶时带避让类，并支持触控横滑或上滑关闭', async () => {
    const backend = mockBackend(true);
    const root = mount(); await flush();

    // 默认 scrollY=0 时挂载在 body 直接子级并带有 .is-below-header，滚过顶栏后自动移除。
    const stack = toastStack()!;
    expect(stack.parentElement).toBe(document.body);
    expect(stack.classList.contains('is-below-header')).toBe(true);
    Object.defineProperty(window, 'scrollY', { value: 160, configurable: true });
    window.dispatchEvent(new Event('scroll')); await nextTick();
    expect(stack.classList.contains('is-below-header')).toBe(false);
    Object.defineProperty(window, 'scrollY', { value: 0, configurable: true });
    window.dispatchEvent(new Event('scroll')); await nextTick();
    expect(stack.classList.contains('is-below-header')).toBe(true);

    const dispatchTouch = (el: Element, type: string, x: number, y: number) => {
      const event = new Event(type, { bubbles: true, cancelable: true });
      Object.defineProperty(event, 'touches', { value: type === 'touchend' ? [] : [{ clientX: x, clientY: y }] });
      el.dispatchEvent(event);
    };

    // 触发瞬态通知：触控按住期间暂停倒计时，小幅抖动/多指触碰不关闭，横向滑动超过阈值即关闭。
    backend.markPresetDirty(); iconButton(root, '刷新').click(); await flush();
    iconButton(root, '保存为 default 预设').click(); await flush();
    const infoToast = () => stack.querySelector<HTMLElement>('.toast-info');
    expect(infoToast()).not.toBeNull();
    expect(infoToast()!.classList.contains('toast-dismissible')).toBe(true);
    dispatchTouch(infoToast()!, 'touchstart', 100, 200);
    await nextTick();
    expect(infoToast()!.querySelector('.m3-progress.is-paused')).not.toBeNull();
    await vi.advanceTimersByTimeAsync(4500); await flush();
    expect(infoToast()).not.toBeNull();
    dispatchTouch(infoToast()!, 'touchmove', 120, 200);
    dispatchTouch(infoToast()!, 'touchend', 120, 200);
    await nextTick();
    expect(infoToast()).not.toBeNull();
    expect(infoToast()!.querySelector('.m3-progress.is-paused')).toBeNull();

    // 多指触控时中止拖拽，不误触发关闭。
    dispatchTouch(infoToast()!, 'touchstart', 100, 200);
    dispatchTouch(infoToast()!, 'touchmove', 180, 200);
    const multiTouch = new Event('touchmove', { bubbles: true, cancelable: true });
    Object.defineProperty(multiTouch, 'touches', { value: [{ clientX: 180, clientY: 200 }, { clientX: 200, clientY: 220 }] });
    infoToast()!.dispatchEvent(multiTouch);
    dispatchTouch(infoToast()!, 'touchend', 180, 200);
    await vi.advanceTimersByTimeAsync(300); await flush();
    expect(infoToast()).not.toBeNull();

    dispatchTouch(infoToast()!, 'touchstart', 100, 200);
    dispatchTouch(infoToast()!, 'touchmove', 180, 200);
    dispatchTouch(infoToast()!, 'touchend', 180, 200);
    await vi.advanceTimersByTimeAsync(300); await flush();
    expect(infoToast()).toBeNull();

    // 上滑超过阈值同样可关闭。
    backend.markPresetDirty(); iconButton(root, '刷新').click(); await flush();
    iconButton(root, '恢复 default 预设').click(); await flush();
    expect(infoToast()).not.toBeNull();
    dispatchTouch(infoToast()!, 'touchstart', 100, 200);
    dispatchTouch(infoToast()!, 'touchmove', 100, 150);
    dispatchTouch(infoToast()!, 'touchend', 100, 150);
    await vi.advanceTimersByTimeAsync(300); await flush();
    expect(infoToast()).toBeNull();
  });
});

describe('AI 找音色与原料工作区', () => {
  it('错误与状态提示清洗拦截底层工具链、Agent 工具名与本机路径', () => {
    const cleanErr1 = sanitizeFinderError('rig-core tool http_read failed on /var/lib/mozart/finder.sock with ONNX trtexec');
    expect(cleanErr1).not.toMatch(/rig-core|http_read|finder\.sock|onnx|trtexec|\/var\//i);
    expect(cleanErr1).toContain('未能完成');

    const cleanErr2 = sanitizeFinderError('api_key missing or 401 unauthorized');
    expect(cleanErr2).toContain('设置');

    expect(sanitizeFinderHint('calling http_read for query')).toBe('正在公开社区检索合适音色…');
    expect(sanitizeFinderHint('ws_inspect /home/demo/staging/a.zip')).toBe('正在核对压缩包与兼容性…');
    expect(sanitizeFinderHint('{"tool":"ws_fetch"}')).toBe('正在安全获取候选音色文件…');
    expect(sanitizeFinderHint('主站偏慢，已切到备用镜像…')).toBe('主站偏慢，已切到备用镜像…');
  });

  it('进入 AI 找音色自动恢复活跃会话、支持新对话、历史进行中徽章、分组数据源/步数设置与权重库缓存/安装记录', async () => {
    const backend = mockBackend();
    const original = backend.fetcher.getMockImplementation()!;
    let savedConfigBody: Record<string, unknown> | null = null;
    let cleanupOrphansCalled = false;
    backend.fetcher.mockImplementation(async (path, init = {}) => {
      const method = init.method ?? 'GET';
      if (path === '/api/v1/finder/config' && method === 'GET') {
        return jsonResponse({
          enabled: true,
          idle_timeout_secs: 300,
          llm_base_url: 'https://api.example.com/v1',
          llm_model: 'demo-chat',
          api_key_configured: true,
          api_key_hint: 'sk-...demo',
          llm_ready: true,
          max_staging_bytes: 2 * 1024 * 1024 * 1024,
          max_tool_steps: 0,
          max_sessions: 20,
          enabled_sources: ['modelscope', 'moegirl'],
          token_slots: { hf_token: { configured: true, hint: 'hf_...99' } },
        });
      }
      if (path === '/api/v1/finder/config' && method === 'PUT') {
        savedConfigBody = JSON.parse(String(init.body));
        return jsonResponse({
          enabled: true,
          idle_timeout_secs: 300,
          llm_base_url: String(savedConfigBody?.llm_base_url ?? 'https://api.example.com/v1'),
          llm_model: String(savedConfigBody?.llm_model ?? 'demo-chat-2'),
          api_key_configured: true,
          api_key_hint: 'sk-...demo',
          llm_ready: true,
          max_staging_bytes: 2 * 1024 * 1024 * 1024,
          max_tool_steps: Number(savedConfigBody?.max_tool_steps ?? 0),
          max_sessions: 20,
          enabled_sources: (savedConfigBody?.enabled_sources as string[]) ?? ['modelscope'],
          token_slots: { hf_token: { configured: true, hint: 'hf_...99' } },
        });
      }
      if (path === '/api/v1/finder/sources' || (path === '/api/v1/finder/sources/reload' && method === 'POST')) {
        return jsonResponse({
          reloaded: path.endsWith('/reload'),
          sources: [
            { name: 'modelscope', display_name: 'ModelScope 魔搭', asset_kinds: ['rvc'], enabled: true, priority: 10, default_enabled: true, region: 'domestic', token_slot: 'modelscope_token', builtin: true },
            { name: 'moegirl', display_name: '萌娘百科', asset_kinds: ['avatar'], enabled: true, priority: 10, default_enabled: true, region: 'domestic', builtin: true },
            { name: 'custom-mirror', display_name: '自定义国际站', asset_kinds: ['rvc'], enabled: false, priority: 80, default_enabled: false, region: 'global', token_slot: 'custom_demo_token', builtin: false },
          ],
          rejected: [],
        });
      }
      if (path === '/api/v1/finder/staging') {
        return jsonResponse({
          items: [
            {
              item_id: 'demo-item-1',
              model_id: 'demo-voice-1',
              display_name: '示例清亮音色',
              source_id: 'modelscope',
              source_name: 'ModelScope 魔搭',
              license: 'MIT',
              total_bytes: 52 * 1024 * 1024,
              has_avatar: true,
              preflight: 'ok',
              preflight_ok: true,
              installed: true,
              downloaded_at: '1700000000',
            },
          ],
          used_bytes: 52 * 1024 * 1024,
          max_bytes: 1024 * 1024 * 1024,
          orphan_download_bytes: cleanupOrphansCalled ? 0 : 18 * 1024 * 1024,
          import_active: false,
          active_session_id: 'sess-old',
          download: null,
        });
      }
      if (path === '/api/v1/finder/staging/cleanup-orphans' && method === 'POST') {
        cleanupOrphansCalled = true;
        return jsonResponse({ freed_bytes: 18 * 1024 * 1024, removed_dirs: 1 });
      }
      if (path === '/api/v1/finder/staging/demo-item-1' && method === 'DELETE') {
        return jsonResponse({ item_id: 'demo-item-1', deleted: true, freed_bytes: 52 * 1024 * 1024 });
      }
      if (path.startsWith('/api/v1/models/import/history') && method === 'GET') {
        return jsonResponse({
          records: [
            {
              job_id: 'imp-ok',
              model_id: 'demo-voice-1',
              display_name: '示例清亮音色',
              state: 'completed',
              stage: 'restoring_services',
              started_unix_ms: 1700000000000,
              finished_unix_ms: 1700000060000,
            },
            {
              job_id: 'imp-oom',
              model_id: 'heavy-voice',
              display_name: '重型音色',
              state: 'failed',
              stage: 'compiling_realtime',
              failure_class: 'resource_or_timeout',
              error: 'oom',
              started_unix_ms: 1700000100000,
              finished_unix_ms: 1700000150000,
            },
          ],
        });
      }
      if (path === '/api/v1/finder/sessions' && method === 'GET') {
        return jsonResponse({
          active_session_id: 'sess-old',
          sessions: [
            { session_id: 'sess-old', title: '上次找过的示例声线', message_count: 2, running: false, updated_at: '2026-12-06' },
            { session_id: 'sess-live-bg', title: '后台检索任务', message_count: 1, running: true, updated_at: '2026-12-08' },
          ],
        });
      }
      if (path === '/api/v1/finder/sessions/sess-old' && method === 'GET') {
        return jsonResponse({
          session_id: 'sess-old',
          title: '上次找过的示例声线',
          running: false,
          messages: [
            { id: 'msg_0', role: 'user', text: '找个柔和声音', cards: [], proposals: [] },
            {
              id: 'msg_1',
              role: 'assistant',
              text: '已找到 **示例柔和音色**。',
              status: 'completed',
              status_summary: '已完成检索 · 2 步',
              status_hints: ['正在 ModelScope 检索…', '正在核对兼容性…'],
              cards: [],
              proposals: [],
            },
          ],
        });
      }
      return original(path, init);
    });

    const root = mount(); await flush();
    expect(root.querySelector('header.app-header [role="tablist"]')).toBeNull();

    // 点击主页「AI 找音色」直达 #models/finder，并自动恢复活跃会话 sess-old（含状态摘要与 Markdown 渲染）。
    openModelsPage(root, 'AI 找音色'); await flush();
    expect(window.location.hash).toBe('#models/finder');
    expect(root.querySelector('#tab-models-finder')?.getAttribute('aria-selected')).toBe('true');

    const finderStage = root.querySelector('[aria-label="AI 找音色主交互区"]')!;
    expect(finderStage.textContent).toContain('已找到 示例柔和音色。');
    expect(finderStage.querySelector('.finder-assistant-md strong')?.textContent).toBe('示例柔和音色');
    expect(finderStage.textContent).toContain('已完成检索 · 2 步');

    // 点击「新对话」随时清空回空白声纹舞台。
    button(finderStage, '新对话').click(); await nextTick();
    expect(finderStage.textContent).toContain('想找什么样的音色？');
    expect(finderStage.textContent).toContain('温柔清亮女声');

    // 打开「历史」弹层：运行中会话展示「进行中」徽章，点击历史可恢复。
    iconButton(finderStage, '打开历史对话').click(); await flush();
    const historyDialog = document.body.querySelector('[role="dialog"][aria-label="历史对话"]')!;
    expect(historyDialog.textContent).toContain('后台检索任务');
    expect(historyDialog.textContent).toContain('进行中');
    iconButton(historyDialog, '恢复历史 上次找过的示例声线').click(); await flush();
    expect(finderStage.textContent).toContain('已找到 示例柔和音色。');

    // 打开「设置」弹层：验证最大检索步数（0=不限制/32/64）、国内首选/国际备选分组、密钥脱敏与自定义 token_slot。
    iconButton(finderStage, '打开找音色设置').click(); await flush();
    const settingsDialog = document.body.querySelector('[role="dialog"][aria-label="AI 找音色设置"]')!;
    expect(settingsDialog.textContent).toContain('sk-...demo');
    expect(settingsDialog.textContent).toContain('最大检索步数');
    expect(settingsDialog.textContent).toContain('不限制（默认）');
    expect(settingsDialog.textContent).toContain('国内首选');
    expect(settingsDialog.textContent).toContain('国际备选');
    expect(settingsDialog.textContent).toContain('音色源');
    expect(settingsDialog.textContent).toContain('图源');
    expect(settingsDialog.textContent).toContain('自定义国际站 令牌（可选）');
    const apiKeyInput = settingsDialog.querySelector<HTMLInputElement>('#finder-api-key')!;
    expect(apiKeyInput.value).toBe('');
    button(settingsDialog, '32 步').click(); await nextTick();
    const stepsInput = settingsDialog.querySelector<HTMLInputElement>('#finder-max-tool-steps')!;
    expect(stepsInput.value).toBe('32');
    const customTokenInput = settingsDialog.querySelector<HTMLInputElement>('#finder-token-custom_demo_token')!;
    customTokenInput.value = 'tok-custom-1';
    customTokenInput.dispatchEvent(new Event('input'));
    button(settingsDialog, '刷新数据源').click(); await flush();
    expect(backend.fetcher.mock.calls.some(([p, i]) => p === '/api/v1/finder/sources/reload' && i?.method === 'POST')).toBe(true);
    const modelInput = settingsDialog.querySelector<HTMLInputElement>('#finder-model')!;
    modelInput.value = 'demo-chat-2';
    modelInput.dispatchEvent(new Event('input'));
    button(settingsDialog, '保存设置').click(); await flush();
    expect(savedConfigBody).toMatchObject({ llm_model: 'demo-chat-2', max_tool_steps: 32, tokens: { custom_demo_token: 'tok-custom-1' } });
    expect('api_key' in (savedConfigBody ?? {})).toBe(false);

    // 打开「权重库」弹层：展示配额、孤立下载缓存清理、最近安装记录与一键清理已安装原件。
    iconButton(finderStage, '打开权重库').click(); await flush();
    const stagingDialog = document.body.querySelector('[role="dialog"][aria-label="权重库"]')!;
    expect(stagingDialog.textContent).toContain('示例清亮音色');
    expect(stagingDialog.textContent).toContain('未清理下载缓存');
    expect(stagingDialog.textContent).toContain('最近安装记录');
    expect(stagingDialog.textContent).toContain('重型音色');
    expect(stagingDialog.textContent).toContain('设备内存紧张或适配超时');
    button(stagingDialog, '清理下载缓存').click(); await flush();
    expect(cleanupOrphansCalled).toBe(true);
    button(stagingDialog, '清理已安装原件（1）').click(); await flush();
    expect(backend.fetcher.mock.calls.some(([p, i]) => p === '/api/v1/finder/staging/demo-item-1' && i?.method === 'DELETE')).toBe(true);
    iconButton(stagingDialog, '关闭弹层').click(); await nextTick();
  });

  it('AI 检索流渲染候选卡、合规停服确认、三级提案与编译完成后的切换/校准闭环', async () => {
    const backend = mockBackend();
    const original = backend.fetcher.getMockImplementation()!;
    const encoder = new TextEncoder();
    backend.fetcher.mockImplementation(async (path, init = {}) => {
      const method = init.method ?? 'GET';
      if (path === '/api/v1/finder/config') {
        return jsonResponse({
          enabled: true,
          llm_base_url: 'https://api.example.com/v1',
          llm_model: 'demo-chat',
          api_key_configured: true,
          api_key_hint: 'sk-...ok',
          enabled_sources: ['demo-hub'],
          token_slots: {},
        });
      }
      if (path === '/api/v1/finder/staging') {
        return jsonResponse({ items: [], used_bytes: 0, max_bytes: 1024 * 1024 * 1024, download: null });
      }
      if (path === '/api/v1/finder/chat' && method === 'POST') {
        const sse = [
          'event: session\ndata: {"session_id":"sess-live"}\n\n',
          'event: status_hint\ndata: {"text":"正在公开社区检索合适音色…"}\n\n',
          'event: text_delta\ndata: {"delta":"为你找到以下高匹配候选音色："}\n\n',
          'event: cards\ndata: {"cards":[{"candidate_id":"cand-demo","title":"示例女声 A","summary":"自然清亮声线","source_name":"公开社区","license":"Apache-2.0","size_bytes":48000000,"page_url":"https://example.com/demo"}]}\n\n',
          'event: action_proposal\ndata: {"proposal_id":"prop-del","action_type":"delete_staging","summary":"清理 1 份过期原始权重","items":[{"id":"old-1","label":"旧原件"}]}\n\n',
          'event: done\ndata: {"session_id":"sess-live","summary":"已完成检索 · 1 步"}\n\n',
        ].join('');
        const stream = new ReadableStream<Uint8Array>({
          start(controller) {
            controller.enqueue(encoder.encode(sse));
            controller.close();
          },
        });
        return new Response(stream, { status: 200, headers: { 'Content-Type': 'text/event-stream' } });
      }
      if (path === '/api/v1/finder/staging/download' && method === 'POST') {
        return jsonResponse({ item_id: 'demo-item-new', download_id: 'dl-new', state: 'downloading' });
      }
      if (path === '/api/v1/finder/proposals/prop-del/confirm' && method === 'POST') {
        return jsonResponse({ proposal_id: 'prop-del', status: 'confirmed', message: '已完成清理' });
      }
      return original(path, init);
    });

    const root = mount(); await flush();
    openModelsPage(root, 'AI 找音色'); await flush();
    const finderStage = root.querySelector('[aria-label="AI 找音色主交互区"]')!;

    // 点击灵感胶囊发起检索。
    button(finderStage, '温柔清亮女声').click(); await flush();
    expect(finderStage.textContent).toContain('为你找到以下高匹配候选音色：');
    expect(finderStage.textContent).toContain('示例女声 A');
    expect(finderStage.textContent).toContain('已完成检索 · 1 步');

    // 点击候选卡「下载并安装」→ 合规确认勾选前禁用，勾选后触发下载。
    button(finderStage, '下载并安装').click(); await nextTick();
    const confirmModal = document.body.querySelector('[role="dialog"][aria-label="确认下载与安装"]')!;
    const submitBtn = button(confirmModal, '确认下载并安装');
    expect(submitBtn.disabled).toBe(true);
    const checkbox = confirmModal.querySelector<HTMLInputElement>('input[type="checkbox"]')!;
    checkbox.checked = true;
    checkbox.dispatchEvent(new Event('change')); await nextTick();
    expect(submitBtn.disabled).toBe(false);
    submitBtn.click(); await flush();
    expect(backend.fetcher.mock.calls.some(([p, i]) => p === '/api/v1/finder/staging/download' && i?.method === 'POST')).toBe(true);

    // 确认三级提案卡片。
    button(finderStage, '确认执行').click(); await flush();
    expect(backend.fetcher.mock.calls.some(([p, i]) => p === '/api/v1/finder/proposals/prop-del/confirm' && i?.method === 'POST')).toBe(true);
    expect(finderStage.textContent).toContain('已确认执行');

    // 模拟 daemon 编译完成推送：内嵌进度条展示一键切换与「去 5 s 试音校准」，点击后切模并回到控制台。
    const statusStream = sources.find(item => item.url.endsWith('/events/status'))!;
    const completedSnap = statusFixture();
    completedSnap.model_import = modelImportFixture({
      state: 'completed',
      job_id: 'imp-done',
      model_id: 'model-b',
      display_name: '晴空男声',
      percent: 100,
    });
    statusStream.dispatchEvent(new MessageEvent('status', { data: JSON.stringify(completedSnap) }));
    await flush();
    expect(finderStage.textContent).toContain('立即切换此音色');
    expect(finderStage.textContent).toContain('去 5 s 试音校准');

    button(finderStage, '去 5 s 试音校准').click(); await flush();
    expect(root.querySelector('aside.right-sidebar')).not.toBeNull();
    expect(backend.fetcher.mock.calls.some(([p, i]) => p === '/api/v1/model' && i?.method === 'PUT' && String(i.body).includes('model-b'))).toBe(true);
  });

  it('确认 install_models 提案传入 session_id、保持对话与抽屉可用、不误调 models/reload，编译完成后刷新权重库', async () => {
    const backend = mockBackend();
    const original = backend.fetcher.getMockImplementation()!;
    const encoder = new TextEncoder();
    let confirmCalls = 0;
    let confirmBody: Record<string, unknown> | null = null;
    backend.fetcher.mockImplementation(async (path, init = {}) => {
      const method = init.method ?? 'GET';
      if (path === '/api/v1/finder/config') {
        return jsonResponse({
          enabled: true,
          llm_base_url: 'https://api.example.com/v1',
          llm_model: 'demo-chat',
          api_key_configured: true,
          api_key_hint: 'sk-...ok',
          llm_ready: true,
          max_tool_steps: 0,
          enabled_sources: ['demo-hub'],
          token_slots: {},
        });
      }
      if (path === '/api/v1/finder/staging') {
        return jsonResponse({
          items: [{ item_id: 'stg-1', model_id: 'demo-voice', display_name: '示例权重', total_bytes: 1024, preflight: 'ok', preflight_ok: true, installed: false }],
          used_bytes: 1024,
          max_bytes: 1024 * 1024 * 1024,
          download: null,
        });
      }
      if (path === '/api/v1/finder/chat' && method === 'POST') {
        const sse = [
          'id: 1\nevent: session\ndata: {"session_id":"sess-inst","title":"安装示例"}\n\n',
          'id: 2\nevent: action_proposal\ndata: {"proposal_id":"prop-inst","action_type":"install_models","item_ids":["stg-1"],"summary":"安装示例权重到本机音色库","requires_stop_services":true,"status":"pending","items":[{"id":"stg-1","label":"示例权重"}]}\n\n',
          'id: 3\nevent: done\ndata: {"session_id":"sess-inst","message":"请确认安装操作。"}\n\n',
        ].join('');
        const stream = new ReadableStream<Uint8Array>({
          start(controller) {
            controller.enqueue(encoder.encode(sse));
            controller.close();
          },
        });
        return new Response(stream, { status: 200, headers: { 'Content-Type': 'text/event-stream' } });
      }
      if (path === '/api/v1/finder/proposals/prop-inst/confirm' && method === 'POST') {
        confirmCalls += 1;
        confirmBody = JSON.parse(String(init.body ?? '{}')) as Record<string, unknown>;
        return jsonResponse({
          proposal_id: 'prop-inst',
          action_type: 'install_models',
          status: 'confirmed',
          session_id: 'sess-inst',
          job_id: 'imp-prop-1',
          batch_id: null,
        });
      }
      if (path === '/api/v1/finder/sessions/sess-inst') {
        return jsonResponse({ session_id: 'sess-inst', title: '安装示例', running: false, messages: [] });
      }
      return original(path, init);
    });

    const root = mount(); await flush();
    openModelsPage(root, 'AI 找音色'); await flush();
    const finderStage = root.querySelector('[aria-label="AI 找音色主交互区"]')!;

    button(finderStage, '温柔清亮女声').click(); await flush();
    expect(finderStage.textContent).toContain('安装示例权重到本机音色库');

    // 勾选合规与停服确认后清空调用记录，点击「确认执行」。
    const proposalBox = finderStage.querySelector('[aria-label="操作确认卡片"]')!;
    const check = proposalBox.querySelector<HTMLInputElement>('input[type="checkbox"]')!;
    check.checked = true;
    check.dispatchEvent(new Event('change')); await nextTick();

    backend.fetcher.mockClear();
    button(proposalBox, '确认执行').click(); await flush();
    expect(confirmCalls).toBe(1);
    expect(confirmBody).toMatchObject({ session_id: 'sess-inst', confirm_stop_services: true, confirm_compliance: true });
    // 显示非告警提示，且输入框保持可输入状态（编译期间仍可继续对话检索）。
    expect(finderStage.textContent).toContain('当前有模型正在编译安装，仍可继续对话检索');
    expect(finderStage.querySelector<HTMLTextAreaElement>('#finder-chat-input')?.disabled).toBe(false);
    // 绝不向处于编译锁中的 daemon 发 models/reload。
    expect(backend.fetcher.mock.calls.some(([p]) => p === '/api/v1/models/reload')).toBe(false);

    // 模拟 SSE 推送编译运行中 -> 编译完成：完成后自动刷新权重库与模型列表。
    const statusStream = sources.find(item => item.url.endsWith('/events/status'))!;
    const runningSnap = statusFixture();
    runningSnap.model_import = modelImportFixture({ state: 'running', job_id: 'imp-prop-1', model_id: 'demo-voice', stage: 'compiling_realtime', percent: 50 });
    statusStream.dispatchEvent(new MessageEvent('status', { data: JSON.stringify(runningSnap) }));
    await flush();
    expect(finderStage.querySelector<HTMLTextAreaElement>('#finder-chat-input')?.disabled).toBe(false);

    const doneSnap = statusFixture();
    doneSnap.model_import = modelImportFixture({ state: 'completed', job_id: 'imp-prop-1', model_id: 'demo-voice', percent: 100 });
    statusStream.dispatchEvent(new MessageEvent('status', { data: JSON.stringify(doneSnap) }));
    await flush();
    expect(backend.fetcher.mock.calls.some(([p]) => p === '/api/v1/finder/staging')).toBe(true);
  });

  it('AI 就绪态要求三项俱全，导入期间对话保活仅冻结下载/并发安装，503 暴露清洗后错误', async () => {
    const backend = mockBackend();
    const original = backend.fetcher.getMockImplementation()!;
    let configMode: 'partial' | 'importing' | 'unavailable' = 'partial';
    backend.fetcher.mockImplementation(async (path, init = {}) => {
      if (path === '/api/v1/finder/config') {
        if (configMode === 'unavailable') return errorResponse('UpstreamUnavailable', 'connect /run/mozart/finder.sock failed', 503);
        if (configMode === 'importing') {
          return jsonResponse({
            enabled: true,
            llm_base_url: 'https://api.example.com/v1',
            llm_model: 'demo-chat',
            api_key_configured: true,
            api_key_hint: 'sk-...ok',
            llm_ready: true,
            max_tool_steps: 0,
            enabled_sources: ['modelscope'],
            token_slots: {},
          });
        }
        return jsonResponse({
          enabled: true,
          llm_base_url: 'https://api.example.com/v1',
          llm_model: '',
          api_key_configured: true,
          api_key_hint: 'sk-...only',
          llm_ready: false,
          max_tool_steps: 0,
          enabled_sources: [],
          token_slots: {},
        });
      }
      if (path === '/api/v1/finder/staging') {
        if (configMode === 'unavailable') return errorResponse('UpstreamUnavailable', 'connect /run/mozart/finder.sock failed', 503);
        return jsonResponse({
          items: [{ item_id: 'stg-x', display_name: '待装音色', total_bytes: 1024, preflight: 'ok', preflight_ok: true, installed: false }],
          used_bytes: 1024,
          max_bytes: 1024 * 1024,
          import_active: configMode === 'importing',
          download: null,
        });
      }
      if (path === '/api/v1/finder/sessions') {
        return jsonResponse({ sessions: [], active_session_id: null });
      }
      return original(path, init);
    });

    // 1. 有 api_key 但缺 llm_model（llm_ready=false）：显示「待配置接口」而非「AI 已就绪」。
    const root1 = mount(); await flush();
    openModelsPage(root1, 'AI 找音色'); await flush();
    const stage1 = root1.querySelector('[aria-label="AI 找音色主交互区"]')!;
    expect(stage1.textContent).toContain('待配置接口');
    expect(stage1.textContent).not.toContain('AI 已就绪');
    expect(stage1.textContent).toContain('去配置');

    // 2. 模型编译安装期间：展示温和提示、无红色报错框、对话输入框与权重库抽屉保持可用，仅禁用并发安装按钮。
    window.history.replaceState(null, '', window.location.pathname + window.location.search);
    configMode = 'importing';
    backend.snapshot.model_import = modelImportFixture({ state: 'running', job_id: 'imp-live', model_id: 'm1', stage: 'compiling_realtime', percent: 40 });
    const root2 = mount(); await flush();
    openModelsPage(root2, 'AI 找音色'); await flush();
    const stage2 = root2.querySelector('[aria-label="AI 找音色主交互区"]')!;
    expect(stage2.textContent).toContain('当前有模型正在编译安装，仍可继续对话检索');
    expect(stage2.querySelector('.alert-box-error')).toBeNull();
    expect(stage2.querySelector<HTMLTextAreaElement>('#finder-chat-input')?.disabled).toBe(false);
    iconButton(stage2, '打开权重库').click(); await flush();
    const stagingDialog = document.body.querySelector('[role="dialog"][aria-label="权重库"]')!;
    expect(button(stagingDialog, '安装为模型').disabled).toBe(true);
    iconButton(stagingDialog, '关闭弹层').click(); await nextTick();

    // 3. 503 UpstreamUnavailable：展示脱敏后的友好错误横幅，不泄露 socket 路径。
    window.history.replaceState(null, '', window.location.pathname + window.location.search);
    backend.snapshot.model_import = modelImportFixture({ state: 'idle' });
    configMode = 'unavailable';
    const root3 = mount(); await flush();
    openModelsPage(root3, 'AI 找音色'); await flush();
    const stage3 = root3.querySelector('[aria-label="AI 找音色主交互区"]')!;
    const errBox = stage3.querySelector('.alert-box-error');
    expect(errBox).not.toBeNull();
    expect(errBox?.textContent).toContain('暂时无法连接检索服务');
    expect(errBox?.textContent).not.toMatch(/finder\.sock|\/run\//);
  });

  it('AI 找音色卡片点击下载并安装时传递 session_id 并自动承接后端下载续流与安装完成续写', async () => {
    const backend = mockBackend();
    const original = backend.fetcher.getMockImplementation()!;
    const encoder = new TextEncoder();
    let downloadBody: Record<string, unknown> | null = null;
    const chatBodies: Array<Record<string, unknown>> = [];
    const streamPaths: string[] = [];
    let stagingPhase: 'idle' | 'downloading' | 'handoff' | 'installed' = 'idle';

    backend.fetcher.mockImplementation(async (path, init = {}) => {
      const method = (init.method ?? 'GET').toUpperCase();
      if (path === '/api/v1/finder/config') {
        return jsonResponse({
          enabled: true,
          llm_base_url: 'https://api.example.com/v1',
          llm_model: 'demo-chat',
          api_key_configured: true,
          api_key_hint: 'sk-...ok',
          llm_ready: true,
          max_tool_steps: 0,
          enabled_sources: ['modelscope'],
          token_slots: {},
        });
      }
      if (path === '/api/v1/finder/sessions') {
        return jsonResponse({ sessions: [], active_session_id: null });
      }
      if (path === '/api/v1/finder/staging') {
        return jsonResponse({
          items: stagingPhase === 'handoff' || stagingPhase === 'installed'
            ? [{ item_id: 'stg-auto-1', model_id: 'clear-voice', display_name: '清亮女声', total_bytes: 2048, preflight: 'ok', preflight_ok: true, installed: stagingPhase === 'installed' }]
            : [],
          used_bytes: stagingPhase === 'idle' ? 0 : 2048,
          max_bytes: 1024 * 1024 * 1024,
          download: stagingPhase === 'downloading'
            ? {
                active: true,
                download_id: 'dl-1',
                candidate_id: 'cand-auto-1',
                title: '清亮女声',
                downloaded_bytes: 1024,
                total_bytes: 2048,
                percent: 50,
                stage: 'downloading',
                session_id: 'sess-auto',
              }
            : stagingPhase === 'handoff' || stagingPhase === 'installed'
              ? {
                  active: false,
                  download_id: 'dl-1',
                  candidate_id: 'cand-auto-1',
                  item_id: 'stg-auto-1',
                  title: '清亮女声',
                  downloaded_bytes: 2048,
                  total_bytes: 2048,
                  percent: 100,
                  stage: 'installing',
                  session_id: 'sess-auto',
                  handoff_started: true,
                  handoff_run_id: 'run-dl-handoff',
                }
              : null,
        });
      }
      if (path === '/api/v1/finder/chat' && method === 'POST') {
        const body = JSON.parse(String(init.body ?? '{}')) as Record<string, unknown>;
        chatBodies.push(body);
        const sse = [
          'id: 1\nevent: session\ndata: {"session_id":"sess-auto","title":"找清亮女声"}\n\n',
          'id: 2\nevent: cards\ndata: {"cards":[{"candidate_id":"cand-auto-1","title":"清亮女声","source_name":"ModelScope","license":"MIT","size_bytes":2048,"summary":"公开测试音色"}]}\n\n',
          'id: 3\nevent: done\ndata: {"session_id":"sess-auto","message":"为你找到一款公开音色。"}\n\n',
        ].join('');
        return new Response(new ReadableStream<Uint8Array>({
          start(controller) { controller.enqueue(encoder.encode(sse)); controller.close(); },
        }), { status: 200, headers: { 'Content-Type': 'text/event-stream' } });
      }
      if (path === '/api/v1/finder/staging/download' && method === 'POST') {
        downloadBody = JSON.parse(String(init.body ?? '{}')) as Record<string, unknown>;
        stagingPhase = 'downloading';
        return jsonResponse({ download_id: 'dl-1', candidate_id: 'cand-auto-1', session_id: 'sess-auto', state: 'downloading' });
      }
      if (path === '/api/v1/finder/sessions/sess-auto/stream?after=0') {
        streamPaths.push(path);
        const sse = [
          'id: 1\nevent: status_hint\ndata: {"text":"正在补配角色头像并整理条目…"}\n\n',
          'id: 2\nevent: text_delta\ndata: {"delta":"已校验兼容并补好头像，后端已自动衔接停服安装。"}\n\n',
          'id: 3\nevent: done\ndata: {"session_id":"sess-auto"}\n\n',
        ].join('');
        return new Response(new ReadableStream<Uint8Array>({
          start(controller) { controller.enqueue(encoder.encode(sse)); controller.close(); },
        }), { status: 200, headers: { 'Content-Type': 'text/event-stream' } });
      }
      if (path === '/api/v1/finder/sessions/sess-auto') {
        return jsonResponse({
          session_id: 'sess-auto',
          title: '找清亮女声',
          running: false,
          messages: [
            { id: 'u1', role: 'user', text: '帮我找一个温柔清亮的女声音色', cards: [], proposals: [] },
            { id: 'a1', role: 'assistant', text: '为你找到一款公开音色。', cards: [], proposals: [] },
            { id: 'u2', role: 'user', text: '下载并安装：清亮女声', cards: [], proposals: [] },
            { id: 'a2', role: 'assistant', text: '已校验兼容并补好头像，后端已自动衔接停服安装。', cards: [], proposals: [] },
            { id: 'a3', role: 'assistant', text: '清亮女声已安装完成并载入设备，可直接切换试音。', status: 'completed', cards: [], proposals: [] },
          ],
        });
      }
      return original(path, init);
    });

    const root = mount(); await flush();
    openModelsPage(root, 'AI 找音色'); await flush();
    const finderStage = root.querySelector('[aria-label="AI 找音色主交互区"]')!;

    button(finderStage, '温柔清亮女声').click(); await flush();
    button(finderStage, '下载并安装').click(); await flush();

    const modal = document.body.querySelector('[aria-label="确认下载与安装"]')!;
    const check = modal.querySelector<HTMLInputElement>('input[type="checkbox"]')!;
    check.checked = true;
    check.dispatchEvent(new Event('change')); await nextTick();
    button(modal, '确认下载并安装').click(); await flush();

    expect(downloadBody).toMatchObject({
      candidate_id: 'cand-auto-1',
      session_id: 'sess-auto',
      auto_install: true,
      confirm_stop_services: true,
      handoff_to_agent: true,
      confirm_compliance: true,
    });
    const dock = finderStage.querySelector('.finder-dock')!;
    expect(dock.textContent).toContain('正在从公开社区下载权重');
    expect(dock.textContent).toContain('50%');

    // 下载完成（handoff_started: true）-> 直接挂载后端续写流，绝不由前端重复发 POST /chat。
    stagingPhase = 'handoff';
    await vi.advanceTimersByTimeAsync(1300); await flush();
    expect(chatBodies).toHaveLength(1);
    expect(streamPaths).toEqual(['/api/v1/finder/sessions/sess-auto/stream?after=0']);
    expect(finderStage.querySelector('.finder-body')?.textContent).toContain('已校验兼容并补好头像');

    // 本机适配完成 -> 同步后端收尾回复，并挂出一键切换与校准按钮。
    stagingPhase = 'installed';
    backend.modelList.push(modelFixture({ id: 'clear-voice', loaded: false, meta: { display_name: '清亮女声', tags: [], note: null, voice_hint: 'female', source: null, avatar_version: null } }));
    const statusStream = sources.find(item => item.url.endsWith('/events/status'))!;
    const doneSnap = statusFixture();
    doneSnap.model_import = modelImportFixture({ state: 'completed', job_id: 'imp-auto-1', model_id: 'clear-voice', display_name: '清亮女声', percent: 100 });
    statusStream.dispatchEvent(new MessageEvent('status', { data: JSON.stringify(doneSnap) }));
    await flush();
    expect(finderStage.querySelector('.finder-body')?.textContent).toContain('清亮女声已安装完成并载入设备');
    expect(finderStage.querySelector('.finder-body')?.textContent).toContain('立即切换此音色');
  });

  it('切换分页与返回控制台绝不中断进行中的 SSE 流、不调用 /cancel 且完整保留对话与安全 Markdown', async () => {
    const backend = mockBackend();
    const original = backend.fetcher.getMockImplementation()!;
    const encoder = new TextEncoder();
    let streamController!: ReadableStreamDefaultController<Uint8Array>;
    let aborted = false;
    let cancelCalled = false;

    backend.fetcher.mockImplementation(async (path, init = {}) => {
      const method = (init.method ?? 'GET').toUpperCase();
      if (path === '/api/v1/finder/config') {
        return jsonResponse({ enabled: true, llm_base_url: 'https://api.example.com/v1', llm_model: 'demo', api_key_configured: true, llm_ready: true, max_tool_steps: 0, enabled_sources: [], token_slots: {} });
      }
      if (path === '/api/v1/finder/staging') {
        return jsonResponse({ items: [], used_bytes: 0, max_bytes: 1024 * 1024, download: null });
      }
      if (path === '/api/v1/finder/sessions') {
        return jsonResponse({ sessions: [], active_session_id: null });
      }
      if (path === '/api/v1/finder/chat' && method === 'POST') {
        init.signal?.addEventListener('abort', () => { aborted = true; });
        const stream = new ReadableStream<Uint8Array>({
          start(controller) {
            streamController = controller;
            controller.enqueue(encoder.encode('id: 1\nevent: session\ndata: {"session_id":"sess-persist"}\n\n'));
            controller.enqueue(encoder.encode('id: 2\nevent: text_delta\ndata: {"delta":"前半段 **加粗** "}\n\n'));
          },
        });
        return new Response(stream, { status: 200, headers: { 'Content-Type': 'text/event-stream' } });
      }
      if (path.endsWith('/cancel') && method === 'POST') {
        cancelCalled = true;
        return jsonResponse({ cancelled: true });
      }
      return original(path, init);
    });

    const root = mount(); await flush();
    openModelsPage(root, 'AI 找音色'); await flush();
    const stage1 = root.querySelector('[aria-label="AI 找音色主交互区"]')!;
    button(stage1, '温柔清亮女声').click(); await flush();
    expect(stage1.textContent).toContain('前半段 加粗');

    // 切换到「角色切换」分页，再返回控制台主页。
    root.querySelector<HTMLButtonElement>('#tab-models-switch')!.click(); await nextTick();
    expect(root.querySelector('[aria-label="AI 找音色主交互区"]')).toBeNull();
    expect(aborted).toBe(false);
    expect(cancelCalled).toBe(false);

    button(root, '返回控制台').click(); await nextTick();
    expect(root.querySelector('aside.right-sidebar')).not.toBeNull();
    expect(aborted).toBe(false);

    // 在页面切走期间，后端继续推送 Markdown 内容、危险脚本标签与完成事件。
    streamController.enqueue(encoder.encode('id: 3\nevent: text_delta\ndata: {"delta":"与 [安全链接](https://www.modelscope.cn/demo) <script>alert(1)</script>"}\n\n'));
    streamController.enqueue(encoder.encode('id: 4\nevent: done\ndata: {"session_id":"sess-persist"}\n\n'));
    streamController.close();
    await flush();

    // 切回「AI 找音色」：完整保留整段对话，安全渲染 Markdown 且转义脚本标签。
    openModelsPage(root, 'AI 找音色'); await flush();
    const stage2 = root.querySelector('[aria-label="AI 找音色主交互区"]')!;
    expect(stage2.querySelector('.finder-assistant-md strong')?.textContent).toBe('加粗');
    const link = stage2.querySelector<HTMLAnchorElement>('.finder-assistant-md a.finder-md-link');
    expect(link?.getAttribute('href')).toBe('https://www.modelscope.cn/demo');
    expect(stage2.querySelector('.finder-assistant-md script')).toBeNull();
    expect(stage2.textContent).toContain('<script>alert(1)</script>');
    expect(aborted).toBe(false);
    expect(cancelCalled).toBe(false);
  });

  it('导入完成后若模型列表尚未包含新模型则短退避重试刷新，且切回角色切换页自动补刷', async () => {
    const backend = mockBackend();
    const original = backend.fetcher.getMockImplementation()!;
    let modelsFetchesAfterComplete = 0;
    let importCompleted = false;

    backend.fetcher.mockImplementation(async (path, init = {}) => {
      if (path === '/api/v1/models') {
        if (importCompleted) {
          modelsFetchesAfterComplete += 1;
          if (modelsFetchesAfterComplete === 2) {
            backend.modelList.push(modelFixture({
              id: 'fresh-voice',
              loaded: false,
              meta: { display_name: '刚装好角色', tags: [], note: null, voice_hint: 'female', source: null, avatar_version: null },
            }));
          }
        }
        return jsonResponse({ models: [...backend.modelList] });
      }
      return original(path, init);
    });

    const root = mount(); await flush();
    openModelsPage(root, '导入'); await flush();

    const statusStream = sources.find(item => item.url.endsWith('/events/status'))!;
    const runningSnap = statusFixture();
    runningSnap.model_import = modelImportFixture({ state: 'running', job_id: 'imp-retry', model_id: 'fresh-voice', display_name: '刚装好角色', percent: 80 });
    statusStream.dispatchEvent(new MessageEvent('status', { data: JSON.stringify(runningSnap) }));
    await flush();

    // 推送导入完成：首次 /api/v1/models 尚未出现 fresh-voice，1 s 后退避重试拉到新模型。
    importCompleted = true;
    const doneSnap = statusFixture();
    doneSnap.model_import = modelImportFixture({ state: 'completed', job_id: 'imp-retry', model_id: 'fresh-voice', display_name: '刚装好角色', percent: 100 });
    statusStream.dispatchEvent(new MessageEvent('status', { data: JSON.stringify(doneSnap) }));
    await flush();
    expect(modelsFetchesAfterComplete).toBe(1);

    await vi.advanceTimersByTimeAsync(1000);
    await flush();
    expect(modelsFetchesAfterComplete).toBe(2);

    // 切到「角色切换」分页：刚完成导入自动再触发一次刷新并立即可见「刚装好角色」。
    const countBeforeSwitch = modelsFetchesAfterComplete;
    root.querySelector<HTMLButtonElement>('#tab-models-switch')!.click();
    await flush();
    expect(modelsFetchesAfterComplete).toBe(countBeforeSwitch + 1);
    expect(root.textContent).toContain('刚装好角色');
  });

  it('AI 找音色复用全局 Toast、M3 进度条并精简非告警胶囊，且导入期间不重复弹出全局导入 Toast', async () => {
    const backend = mockBackend();
    backend.snapshot.model_import = modelImportFixture({
      state: 'running', job_id: 'imp-finder', model_id: 'voice-x', display_name: '测试音色', stage: 'compiling_realtime', percent: 60,
    });
    const original = backend.fetcher.getMockImplementation()!;
    backend.fetcher.mockImplementation(async (path, init = {}) => {
      if (path === '/api/v1/finder/config' && (init.method ?? 'GET') === 'GET') {
        return jsonResponse({
          enabled: true, llm_base_url: 'https://api.example.com/v1', llm_model: 'demo-chat',
          api_key_configured: true, api_key_hint: 'sk-...ok', enabled_sources: ['demo-hub'], token_slots: {},
        });
      }
      if (path === '/api/v1/finder/config' && init.method === 'PUT') {
        return jsonResponse({
          enabled: true, llm_base_url: 'https://api.example.com/v1', llm_model: 'demo-chat',
          api_key_configured: true, api_key_hint: 'sk-...ok', enabled_sources: ['demo-hub'], token_slots: {},
        });
      }
      if (path === '/api/v1/finder/staging') {
        return jsonResponse({ items: [], used_bytes: 0, max_bytes: 1024 * 1024, download: null });
      }
      if (path === '/api/v1/finder/sources') {
        return jsonResponse({ sources: [{ name: 'demo-hub', display_name: '公开社区', enabled: true, asset_kinds: ['pth'] }] });
      }
      return original(path, init);
    });

    const root = mount(); await flush();
    // 控制台主页显示全局过程 Toast，切到 AI 找音色页后由内嵌停靠进度条承接，不重复弹全局导入 Toast。
    expect(toastStack()?.querySelector('.toast-progress')).not.toBeNull();
    openModelsPage(root, 'AI 找音色');
    await vi.advanceTimersByTimeAsync(300); await flush();
    expect(toastStack()?.querySelector('.toast-progress')).toBeNull();

    const finderStage = root.querySelector('.finder-stage')!;
    const ribbon = finderStage.querySelector('.finder-ribbon')!;
    expect(ribbon.querySelector('[role="progressbar"]')?.getAttribute('aria-valuenow')).toBe('60');
    expect(ribbon.querySelectorAll('.chip')).toHaveLength(0);

    // 切入 cancelling 态时展示明确取消文案与不确定进度条（不依赖已移除的 status chip）。
    const statusStream = sources.find(item => item.url.endsWith('/events/status'))!;
    const cancellingSnap = statusFixture();
    cancellingSnap.model_import = modelImportFixture({
      state: 'cancelling', job_id: 'imp-finder', model_id: 'voice-x', display_name: '测试音色', stage: 'compiling_realtime', percent: 60,
    });
    statusStream.dispatchEvent(new MessageEvent('status', { data: JSON.stringify(cancellingSnap) }));
    await flush();
    expect(ribbon.textContent).toContain('正在取消安装');
    expect(ribbon.querySelector('.m3-progress-indeterminate')).not.toBeNull();

    // 结束导入后保存设置：提示统一通过全局 Toast 弹出，不在 finder-dock 内嵌绿色横幅。
    const idleSnap = statusFixture();
    idleSnap.model_import = modelImportFixture({ state: 'idle' });
    statusStream.dispatchEvent(new MessageEvent('status', { data: JSON.stringify(idleSnap) }));
    await flush();

    iconButton(finderStage, '打开找音色设置').click(); await flush();
    const settingsDialog = document.body.querySelector('[role="dialog"][aria-label="AI 找音色设置"]')!;
    expect(settingsDialog.querySelectorAll('.chip')).toHaveLength(0);
    button(settingsDialog, '保存设置').click(); await flush();
    expect(toastStack()?.textContent).toContain('AI 找音色设置已保存。');
  });

  it('AI 找音色仅在对话/整理过程中启用雾色动态背景，并清晰展示整理中、失败重试与空正文失败轮次', async () => {
    const backend = mockBackend();
    const original = backend.fetcher.getMockImplementation()!;
    const encoder = new TextEncoder();
    let streamController!: ReadableStreamDefaultController<Uint8Array>;
    let downloadPhase: 'none' | 'curating' | 'failed' = 'none';
    const chatMessages: string[] = [];

    backend.fetcher.mockImplementation(async (path, init = {}) => {
      const method = (init.method ?? 'GET').toUpperCase();
      if (path === '/api/v1/finder/config') {
        return jsonResponse({
          enabled: true,
          llm_base_url: 'https://api.example.com/v1',
          llm_model: 'demo-chat',
          api_key_configured: true,
          api_key_hint: 'sk-...ok',
          llm_ready: true,
          max_tool_steps: 0,
          enabled_sources: ['modelscope'],
          token_slots: {},
        });
      }
      if (path === '/api/v1/finder/sessions') {
        return jsonResponse({
          active_session_id: 'sess-fail-turn',
          sessions: [{ session_id: 'sess-fail-turn', title: '失败恢复示例', message_count: 2, running: false }],
        });
      }
      if (path === '/api/v1/finder/sessions/sess-fail-turn') {
        return jsonResponse({
          session_id: 'sess-fail-turn',
          title: '失败恢复示例',
          running: false,
          messages: [
            { id: 'u1', role: 'user', text: '帮我整理刚下载的文件', cards: [], proposals: [] },
            { id: 'a1', role: 'assistant', text: '', status: 'failed', error: 'LLM completion timed out', cards: [], proposals: [] },
          ],
        });
      }
      if (path === '/api/v1/finder/staging') {
        return jsonResponse({
          items: [],
          used_bytes: 0,
          max_bytes: 1024 * 1024,
          download: downloadPhase === 'none'
            ? null
            : {
                active: false,
                download_id: 'dl-mist',
                candidate_id: 'cand-mist',
                title: '示例音色包',
                downloaded_bytes: 4096,
                total_bytes: 4096,
                percent: 100,
                stage: 'downloaded',
                downloaded_files: ['downloads/cand-mist/model.pth'],
                handoff_started: true,
                handoff_run_id: 'run-mist',
                handoff_status: downloadPhase === 'curating' ? 'running' : 'failed',
                handoff_error: downloadPhase === 'failed' ? '401 unauthorized api_key' : null,
              },
        });
      }
      if (path === '/api/v1/finder/chat' && method === 'POST') {
        const body = JSON.parse(String(init.body ?? '{}')) as { message?: string };
        chatMessages.push(body.message ?? '');
        const stream = new ReadableStream<Uint8Array>({
          start(controller) {
            streamController = controller;
            controller.enqueue(encoder.encode('id: 1\nevent: session\ndata: {"session_id":"sess-fail-turn"}\n\n'));
          },
        });
        return new Response(stream, { status: 200, headers: { 'Content-Type': 'text/event-stream' } });
      }
      return original(path, init);
    });

    const root = mount(); await flush();
    openModelsPage(root, 'AI 找音色'); await flush();
    const stage = root.querySelector<HTMLElement>('.finder-stage')!;

    // 1. 空闲态无 .is-conversing；正文为空但 status=failed 的历史助手轮次仍可见紧凑错误提示。
    expect(stage.classList.contains('is-conversing')).toBe(false);
    const turnErr = stage.querySelector('.finder-turn-error');
    expect(turnErr).not.toBeNull();
    expect(turnErr?.textContent).toContain('大模型响应超时');

    // 2. 下载完成且 handoff_status=running：dock 显示整理中不确定进度条，舞台激活 .is-conversing。
    downloadPhase = 'curating';
    iconButton(stage, '打开权重库').click(); await flush();
    iconButton(document.body.querySelector('[role="dialog"][aria-label="权重库"]')!, '关闭弹层').click(); await nextTick();
    expect(stage.classList.contains('is-conversing')).toBe(true);
    const curatingRibbon = stage.querySelector('[aria-label="权重检查与整理进度"]');
    expect(curatingRibbon?.textContent).toContain('正在检查兼容性并整理：示例音色包');
    expect(curatingRibbon?.querySelector('.m3-progress-indeterminate')).not.toBeNull();

    // 3. handoff_status=failed 且有未整理文件：退出 .is-conversing，dock 显示失败原因与「重新检查并整理」按钮。
    downloadPhase = 'failed';
    await vi.advanceTimersByTimeAsync(1300); await flush();
    expect(stage.classList.contains('is-conversing')).toBe(false);
    const failRibbon = stage.querySelector('[aria-label="权重整理未完成"]')!;
    expect(failRibbon.textContent).toContain('「示例音色包」已下载完成，但自动检查与整理未能完成');
    expect(failRibbon.textContent).toContain('大模型接口鉴权失败');

    // 4. 点击「重新检查并整理」触发对话流：流式过程中激活 .is-conversing，结束后淡出。
    downloadPhase = 'none';
    button(failRibbon, '重新检查并整理').click(); await flush();
    expect(chatMessages).toHaveLength(1);
    expect(chatMessages[0]).toContain('示例音色包');
    expect(chatMessages[0]).toContain('downloads/cand-mist/model.pth');
    expect(stage.classList.contains('is-conversing')).toBe(true);

    streamController.enqueue(encoder.encode('id: 2\nevent: text_delta\ndata: {"delta":"已完成重新整理。"}\n\n'));
    streamController.enqueue(encoder.encode('id: 3\nevent: done\ndata: {"session_id":"sess-fail-turn"}\n\n'));
    streamController.close();
    await flush();
    expect(stage.classList.contains('is-conversing')).toBe(false);
  });

  it('文件转换队列按最新提交/完成倒序展示，最新转换结果排在最上方', async () => {
    const backend = mockBackend();
    const original = backend.fetcher.getMockImplementation()!;
    let currentJobs: FileJob[] = [
      jobFixture({
        job_id: 'job-1',
        name: 'first.wav',
        state: 'completed',
        result_ready: true,
        created_unix_ms: 1000,
        progress: { stage: 'publish', percent: 100, blocks_done: 1, blocks_total: 1 },
      }),
      jobFixture({
        job_id: 'job-2',
        name: 'second.wav',
        state: 'completed',
        result_ready: true,
        created_unix_ms: 2000,
        progress: { stage: 'publish', percent: 100, blocks_done: 1, blocks_total: 1 },
      }),
      jobFixture({
        job_id: 'job-3',
        name: 'latest.wav',
        state: 'completed',
        result_ready: true,
        created_unix_ms: 3000,
        progress: { stage: 'publish', percent: 100, blocks_done: 1, blocks_total: 1 },
      }),
    ];
    backend.fetcher.mockImplementation((path, init) => {
      if (path === '/api/v1/files' && (init?.method ?? 'GET') === 'GET') {
        return Promise.resolve(jsonResponse({ jobs: currentJobs, paused: false }));
      }
      return original(path, init);
    });

    const root = mount(); await flush();
    const filesCard = section(root, '文件转换');
    const names = () => [...filesCard.querySelectorAll('ul > li .text-sm.font-bold')].map(el => el.textContent?.trim());
    expect(names()).toEqual(['latest.wav', 'second.wav', 'first.wav']);

    // 追加新任务并刷新后，最新任务显示在最上方，旧任务下移。
    currentJobs = [
      ...currentJobs,
      jobFixture({
        job_id: 'job-4',
        name: 'brand-new.wav',
        state: 'processing',
        created_unix_ms: 4000,
        progress: { stage: 'infer', percent: 35, blocks_done: 1, blocks_total: 4 },
      }),
    ];
    iconButton(filesCard, '刷新').click(); await flush();
    expect(names()).toEqual(['brand-new.wav', 'latest.wav', 'second.wav', 'first.wav']);
  });

  it('文件转换过程中置灰冲突控制按钮、保留队列与路由预约入口，并在转换结束后自动刷新队列恢复可用', async () => {
    const backend = mockBackend(true, [
      modelFixture({ id: 'model-a', loaded: true }),
      modelFixture({ id: 'model-b', loaded: false }),
      modelFixture({ id: 'model-c', loaded: false }),
    ]);
    backend.markPresetDirty();
    const original = backend.fetcher.getMockImplementation()!;
    let currentJobs: FileJob[] = [
      jobFixture({
        job_id: 'job-done',
        name: 'done.wav',
        model_id: 'model-a',
        state: 'completed',
        result_ready: true,
        progress: { stage: 'publish', percent: 100, blocks_done: 1, blocks_total: 1 },
      }),
      jobFixture({
        job_id: 'job-active',
        name: 'converting.wav',
        model_id: 'model-b',
        state: 'processing',
        progress: { stage: 'infer', percent: 45, blocks_done: 2, blocks_total: 4 },
      }),
    ];
    backend.snapshot.arbiter = { gpu: { owner: 'file' }, file_return_pending: false };
    backend.snapshot.rvc!.stream_kind = 'file';
    backend.fetcher.mockImplementation((path, init) => {
      if (path === '/api/v1/files' && (init?.method ?? 'GET') === 'GET') {
        return Promise.resolve(jsonResponse({ jobs: currentJobs, paused: false }));
      }
      if (path === '/api/v1/finder/config') return Promise.resolve(jsonResponse({ enabled: true, llm_base_url: 'https://api.example.com/v1', llm_model: 'gpt-4o-mini', api_key_configured: true, enabled_sources: [] }));
      if (path === '/api/v1/finder/sources') return Promise.resolve(jsonResponse({ sources: [] }));
      if (path === '/api/v1/finder/staging') {
        return Promise.resolve(jsonResponse({
          items: [{ item_id: 'stg-1', display_name: '待装音色', total_bytes: 1024, preflight: 'ok', preflight_ok: true, installed: false }],
          used_bytes: 1024,
          max_bytes: 102400,
          import_active: false,
          download: null,
        }));
      }
      if (path === '/api/v1/finder/sessions') return Promise.resolve(jsonResponse({ sessions: [], active_session_id: null }));
      if (path.startsWith('/api/v1/models/import/history')) return Promise.resolve(jsonResponse({ records: [] }));
      return original(path, init);
    });

    const root = mount(); await flush();

    // 1. 顶部「停止系统」、头像快速切换、变声参数与校准、服务重启均已置灰禁用。
    expect(button(root, '停止系统').disabled).toBe(true);
    expect(avatarTrigger(root).disabled).toBe(true);
    const paramsCard = section(root, '变声参数');
    expect(button(paramsCard, '一键试音校准').disabled).toBe(true);
    expect(manualOption(paramsCard, 'auto').disabled).toBe(true);
    expect(manualOption(paramsCard, 'manual').disabled).toBe(true);
    expect(paramsCard.querySelector<HTMLInputElement>('#param-pitch_shift')!.disabled).toBe(true);
    expect(iconButton(paramsCard, '保存为 default 预设').disabled).toBe(true);
    expect(iconButton(paramsCard, '恢复 default 预设').disabled).toBe(true);
    const systemCard = section(root, '服务');
    expect(iconButton(systemCard, '重启 rvc').disabled).toBe(true);
    expect(iconButton(systemCard, '重启 pre').disabled).toBe(true);

    // 2. 路由切换（等待槽）与文件队列自身操作（暂停、取消、上传、下载）保持可用。
    expect(routeButtons(root).every(btn => !btn.disabled)).toBe(true);
    const filesCard = section(root, '文件转换');
    expect(filesCard.querySelector<HTMLInputElement>('input[type="file"]')!.disabled).toBe(false);
    expect(iconButton(filesCard, '暂停队列').disabled).toBe(false);
    expect(iconButton(filesCard, '取消 converting.wav').disabled).toBe(false);
    expect(iconButton(filesCard, '下载').disabled).toBe(false);

    // 3. 模型管理页：切换置灰，正被文件任务引用的 model-b 不可删除，空闲的 model-c 仍可删除；导入页表单禁用。
    openModelsPage(root, '切换 / 管理'); await flush();
    expect(iconButton(root, '切换模型 model-b').disabled).toBe(true);
    expect(iconButton(root, '删除 model-b').disabled).toBe(true);
    expect(iconButton(root, '删除 model-c').disabled).toBe(false);

    button(root, '导入与管理').click(); await nextTick();
    expect(root.textContent).toContain('当前有文件转换任务正在运行，完成后才可暂停服务并导入模型。');
    expect(root.querySelector<HTMLInputElement>('input[aria-label="主模型文件"]')!.disabled).toBe(true);
    expect(button(root, '开始导入').disabled).toBe(true);

    // 4. AI 找音色页：对话输入框保持可用，但「安装为模型」按钮置灰。
    button(root, 'AI 找音色').click(); await flush();
    expect(root.querySelector<HTMLTextAreaElement>('#finder-chat-input')!.disabled).toBe(false);
    iconButton(root, '打开权重库').click(); await flush();
    const stagingDialog = document.body.querySelector<HTMLElement>('[role="dialog"][aria-label="权重库"]')!;
    expect(button(stagingDialog, '安装为模型').disabled).toBe(true);
    iconButton(stagingDialog, '关闭弹层').click(); await nextTick();

    button(root, '返回控制台').click(); await nextTick();

    // 5. 状态 SSE 推送 GPU 租约释放：自动刷新 /files，冲突按钮立即恢复可用。
    currentJobs = [
      currentJobs[0],
      {
        ...currentJobs[1],
        state: 'completed',
        result_ready: true,
        progress: { stage: 'publish', percent: 100, blocks_done: 4, blocks_total: 4 },
      },
    ];
    backend.snapshot.arbiter = { gpu: { owner: null }, file_return_pending: false };
    backend.snapshot.rvc!.stream_kind = null;
    backend.fetcher.mockClear();
    sources.find(item => item.url.endsWith('/events/status'))!.dispatchEvent(
      new MessageEvent('status', { data: JSON.stringify(backend.snapshot) }),
    );
    await flush();

    expect(backend.fetcher.mock.calls.some(([path]) => path === '/api/v1/files')).toBe(true);
    expect(button(root, '停止系统').disabled).toBe(false);
    expect(avatarTrigger(root).disabled).toBe(false);
    expect(button(section(root, '变声参数'), '一键试音校准').disabled).toBe(false);
    expect(iconButton(section(root, '服务'), '重启 rvc').disabled).toBe(false);
    openModelsPage(root, '切换 / 管理'); await flush();
    expect(iconButton(root, '切换模型 model-b').disabled).toBe(false);
    expect(iconButton(root, '删除 model-b').disabled).toBe(false);
  });
});
