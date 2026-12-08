import assert from 'node:assert/strict';
import { EventEmitter, once } from 'node:events';
import { mkdtemp, readFile, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { chromium } from 'playwright';
import { preview } from 'vite';
import { statusFixture, healthFixture, jobFixture, subtitleFixture, modelFixture, modelImportFixture, envelope } from './fixtures.ts';

// 仅测试进程提供契约夹具；生产入口没有模拟数据或模拟模式开关。
const root = fileURLToPath(new URL('..', import.meta.url));
const evidence = process.env.MOZART_WEB_EVIDENCE_DIR ?? await mkdtemp(join(tmpdir(), 'mozart-web-browser-'));
const snapshot = statusFixture();
const presetValues = { ...snapshot.rvc_params };
const modelAvatarSha = 'a'.repeat(64);
const modelAvatarPng = Buffer.from('iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==', 'base64');
const modelList = [
  modelFixture({
    id: 'model-a',
    loaded: true,
    meta: { display_name: '星野示例', tags: ['动漫', '48k'], note: '清亮女声示例角色', voice_hint: 'female', source: '测试素材', avatar_version: modelAvatarSha },
  }),
  modelFixture({
    id: 'model-b',
    loaded: false,
    meta: { display_name: '晴空男声', tags: ['旁白', '40k'], note: '沉稳自然男声', voice_hint: 'male', source: '测试素材', avatar_version: null },
    capabilities: { sample_rate: 40000, has_realtime: true, has_file: true, has_sculptor: false },
  }),
  modelFixture({
    id: 'model-c',
    loaded: false,
    meta: { display_name: '晨露童声', tags: ['活泼'], note: '清脆明朗声线', voice_hint: 'child', source: '测试素材', avatar_version: null },
    capabilities: { sample_rate: 48000, has_realtime: true, has_file: true, has_sculptor: true },
  }),
  modelFixture({
    id: 'model-d',
    loaded: false,
    meta: { display_name: '播音中性', tags: ['新闻'], note: '仅离线文件示范', voice_hint: 'neutral', source: '测试素材', avatar_version: null },
    capabilities: { sample_rate: 32000, has_realtime: false, has_file: true, has_sculptor: false },
  }),
];
const writes = [];
let running = true;
let jobs = [];
let queuePaused = false;
let baselineCapture = 'mic-a';
let subtitleReconnectGate;
let calibrateGate;
const statusStreams = new Set();
const subtitleStreams = new Set();
const events = new EventEmitter();
// 新打开的页面只显示打开之后的字幕：回放记录在页面加载前就标记为刚收到。
const live = { received_at: Date.now() / 1000 };
const subtitleHistory = [{ id: 'browser-1:100', record: subtitleFixture({ en: 'Hello', revision: 1, translation_status: 'completed', received_at: live.received_at }) }];
const wav = Buffer.alloc(46);
wav.write('RIFF'); wav.writeUInt32LE(38, 4); wav.write('WAVEfmt ', 8); wav.writeUInt32LE(16, 16);
wav.writeUInt16LE(1, 20); wav.writeUInt16LE(1, 22); wav.writeUInt32LE(48000, 24);
wav.writeUInt32LE(96000, 28); wav.writeUInt16LE(2, 32); wav.writeUInt16LE(16, 34); wav.write('data', 36); wav.writeUInt32LE(2, 40);

const sendEvent = (res, name, data, id) => res.write(`${id ? `id: ${id}\n` : ''}event: ${name}\ndata: ${JSON.stringify(data)}\n\n`);
const broadcastStatus = () => { for (const res of statusStreams) sendEvent(res, 'status', snapshot); };
const response = (res, data, status = 200) => { res.writeHead(status, { 'Content-Type': 'application/json', 'Cache-Control': 'no-store', Date: new Date().toUTCString() }); res.end(JSON.stringify(envelope(data))); };
const failure = (res, code, reason, status) => { res.writeHead(status, { 'Content-Type': 'application/json' }); res.end(JSON.stringify({ status: 'error', code, reason, data: null })); };

async function handleApi(req, res) {
  const url = new URL(req.url, 'http://localhost'); const path = url.pathname.slice('/api/v1'.length);
  const method = req.method;
  if (method === 'GET') {
    if (path === '/health') return response(res, healthFixture);
    if (path === '/status') return running ? response(res, snapshot) : failure(res, 'UpstreamUnavailable', 'daemon 未运行', 503);
    if (path === '/models') return response(res, { models: modelList });
    if (path === '/models/import') return response(res, snapshot.model_import ?? modelImportFixture());
    const avatarMatch = /^\/models\/([^/]+)\/avatar$/.exec(path);
    if (avatarMatch) {
      const id = decodeURIComponent(avatarMatch[1]);
      const target = modelList.find(item => item.id === id);
      if (!target?.meta?.avatar_version) return failure(res, 'NotFound', '头像不存在', 404);
      res.writeHead(200, { 'Content-Type': 'image/png', 'Content-Length': modelAvatarPng.length, 'Cache-Control': 'public, max-age=3600' });
      res.end(modelAvatarPng);
      return;
    }
    const metaMatch = /^\/models\/([^/]+)\/meta$/.exec(path);
    if (metaMatch) {
      const id = decodeURIComponent(metaMatch[1]);
      const target = modelList.find(item => item.id === id);
      if (!target) return failure(res, 'NotFound', '模型不存在', 404);
      const m = target.meta;
      return response(res, {
        model_id: id,
        meta: {
          version: 1,
          display_name: m && m.display_name !== id ? m.display_name : null,
          tags: m?.tags ?? [],
          note: m?.note ?? null,
          voice_hint: m?.voice_hint ?? null,
          source: m?.source ?? null,
          avatar: m?.avatar_version ? { file: 'avatar.png', mime: 'image/png', sha256: m.avatar_version } : null,
          updated_at: '2026-12-04T12:00:00Z',
        },
      });
    }
    if (path === '/preset') return response(res, { model_id: 'model-a', preset: 'default', preset_values: presetValues, live_values: snapshot.rvc_params, dirty: JSON.stringify(presetValues) !== JSON.stringify(snapshot.rvc_params) });
    if (path === '/devices') return response(res, { devices: [{ id: 'mic-a', label: '麦克风 A', kind: 'capture' }, { id: 'mic-b', label: '麦克风 B', kind: 'capture' }, { id: 'speaker-a', label: '扬声器 A', kind: 'playback' }] });
    if (path === '/config') return response(res, { value: url.searchParams.get('key') === 'pre.capture_device' ? baselineCapture : 'speaker-a' });
    if (path === '/files') return response(res, { jobs, paused: queuePaused });
    if (path === '/logs') return response(res, { name: url.searchParams.get('name') ?? 'rvc', tail: '[mock] frame=100\n[mock] frame=200' });
    if (path === '/files/job-new/result') {
      res.writeHead(200, { 'Content-Type': 'audio/wav', 'Content-Disposition': "attachment; filename*=UTF-8''result.wav", 'Content-Length': wav.length }); res.end(wav); return;
    }
    if (path === '/events/status' || path === '/events/subtitles') {
      if (!running && path.endsWith('/status')) return failure(res, 'UpstreamUnavailable', 'daemon 未运行', 503);
      if (path.endsWith('/subtitles') && subtitleReconnectGate) await subtitleReconnectGate;
      res.writeHead(200, { 'Content-Type': 'text/event-stream', 'Cache-Control': 'no-store' });
      res.write(': connected\n\n');
      const streams = path.endsWith('/status') ? statusStreams : subtitleStreams;
      streams.add(res); res.on('close', () => streams.delete(res));
      if (path.endsWith('/status')) sendEvent(res, 'status', snapshot);
      else {
        const cursor = url.searchParams.get('cursor');
        events.emit('subtitle-connection', { cursor });
        if (!cursor) sendEvent(res, 'reset', { generation: 'browser-1' });
        const offset = cursor ? Number(cursor.split(':').at(-1)) : 0;
        for (const item of subtitleHistory) if (Number(item.id.split(':').at(-1)) > offset) sendEvent(res, 'subtitle', item.record, item.id);
      }
      return;
    }
    return failure(res, 'NotFound', `未定义测试端点 ${path}`, 404);
  }
  const chunks = []; for await (const chunk of req) chunks.push(chunk);
  const raw = Buffer.concat(chunks).toString('utf8');
  const body = req.headers['content-type']?.startsWith('application/json') ? JSON.parse(raw) : null;
  writes.push({ path, method, body });
  if (path === '/system/down') {
    running = false;
    for (const stream of statusStreams) { sendEvent(stream, 'error', { status: 'error', code: 'UpstreamUnavailable', reason: 'daemon 未运行', data: null }); stream.end(); }
    return response(res, { state: 'stopped' });
  }
  if (path === '/system/up') { running = true; return response(res, { state: 'running' }); }
  if (path === '/services/pre/restart') { snapshot.pending_restart = []; broadcastStatus(); return response(res, { service: 'pre' }); }
  if (path === '/route') { snapshot.route.desired = body.route; broadcastStatus(); return response(res, { route: body.route }); }
  if (path === '/mode') {
    const phase = body.mode === 'broadcast' ? 'opening_speech' : 'routing';
    snapshot.output_mode = { requested: body.mode, applied: null, phase, last_error: null };
    snapshot.bridge.speech_enabled = body.mode === 'broadcast';
    broadcastStatus();
    return response(res, snapshot.output_mode);
  }
  if (path === '/mute') { snapshot.mute = body.mute; broadcastStatus(); return response(res, { mute: body.mute }); }
  if (path === '/model') {
    const prev = snapshot.rvc.model_id;
    snapshot.rvc.model_id = body.model_id;
    for (const item of modelList) item.loaded = item.id === body.model_id;
    broadcastStatus();
    return response(res, { model_id: body.model_id, previous_model_id: prev });
  }
  if (path === '/models/reload') { return response(res, { count: modelList.length }); }
  const putMeta = /^\/models\/([^/]+)\/meta$/.exec(path);
  if (putMeta && method === 'PUT') {
    const id = decodeURIComponent(putMeta[1]);
    const target = modelList.find(item => item.id === id);
    if (!target) return failure(res, 'NotFound', '模型不存在', 404);
    const prev = target.meta ?? { display_name: id, tags: [], note: null, voice_hint: null, source: null, avatar_version: null };
    target.meta = {
      ...prev,
      display_name: 'display_name' in body ? (body.display_name || id) : prev.display_name,
      tags: 'tags' in body ? (body.tags ?? []) : prev.tags,
      note: 'note' in body ? body.note : prev.note,
      voice_hint: 'voice_hint' in body ? body.voice_hint : prev.voice_hint,
      source: 'source' in body ? body.source : prev.source,
    };
    return response(res, { model_id: id, meta: { version: 1, display_name: target.meta.display_name === id ? null : target.meta.display_name, tags: target.meta.tags, note: target.meta.note, voice_hint: target.meta.voice_hint, source: target.meta.source, avatar: null, updated_at: '2026-12-04T12:01:00Z' } });
  }
  const delModel = /^\/models\/([^/]+)$/.exec(path);
  if (delModel && method === 'DELETE') {
    const id = decodeURIComponent(delModel[1]);
    const idx = modelList.findIndex(item => item.id === id);
    if (idx >= 0) modelList.splice(idx, 1);
    return response(res, { model_id: id, deleted_files: true });
  }
  if (path === '/preset/save') { Object.assign(presetValues, snapshot.rvc_params); return response(res, { model_id: 'model-a', preset: 'default', values: presetValues }); }
  if (path === '/preset/use') { Object.assign(snapshot.rvc_params, presetValues); broadcastStatus(); return response(res, { model_id: 'model-a', preset: 'default', values: presetValues }); }
  if (path === '/rvc/calibrate') {
    if (calibrateGate) await calibrateGate;
    return response(res, {
      pitch_shift: 4,
      index_rate: 0.0,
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
        has_index: false,
      },
    });
  }
  if (path === '/translate') { snapshot.bridge.translate_enabled = body.enabled; broadcastStatus(); return response(res, body); }
  if (path === '/speech') { snapshot.bridge.speech_enabled = body.enabled; broadcastStatus(); return response(res, body); }
  if (path === '/speech/stop') { snapshot.bridge.speech_enabled = false; broadcastStatus(); return response(res, {}); }
  if (path === '/speech/clear') { snapshot.bridge.speech_queue_depth = 0; broadcastStatus(); return response(res, {}); }
  if (path === '/files/pause' || path === '/files/resume') { queuePaused = path.endsWith('/pause'); return response(res, { paused: queuePaused }); }
  if (path === '/files/job-new/cancel') { jobs[0].state = 'cancelled'; return response(res, { job_id: 'job-new', state: 'cancelled' }); }
  if (path === '/files') {
    assert.match(raw, /name="file"/); assert.doesNotMatch(raw, /name="audio_file"/);
    jobs = [jobFixture({ job_id: 'job-new' })]; return response(res, { job_id: 'job-new', state: 'queued', queue_position: 1 }, 202);
  }
  if (path === '/devices/use' && method === 'PUT') {
    const prev = body.kind === 'capture' ? snapshot.pre.capture_device : snapshot.pre.playback_device;
    if (body.kind === 'capture') snapshot.pre.capture_device = body.device;
    else snapshot.pre.playback_device = body.device;
    broadcastStatus();
    return response(res, { kind: body.kind, device: body.device, previous_device: prev });
  }
  if (path === '/config') {
    if (body.key === 'rvc.pitch_shift' && body.value === '-12') return failure(res, 'InvalidArgument', '音高超出范围', 400);
    const restart = body.key.startsWith('pre.');
    if (body.key === 'pre.capture_device') { baselineCapture = body.value; snapshot.pending_restart = ['pre']; }
    if (body.key.startsWith('rvc.') && body.key !== 'rvc.manual_params') snapshot.rvc_params[body.key.slice(4)] = Number(body.value);
    if (body.key === 'rvc.manual_params') snapshot.rvc_manual_params = body.value === 'true';
    broadcastStatus(); return response(res, { ...body, restart_required: restart, affected: restart ? ['pre'] : [] });
  }
  return failure(res, 'Unsupported', `未接入 ${path}`, 501);
}

const server = await preview({ root, configFile: false, preview: { host: '127.0.0.1', port: 0, strictPort: true }, plugins: [{
  name: 'browser-contract-fixture',
  configurePreviewServer(instance) {
    instance.middlewares.use((req, res, next) => {
      if (!req.url?.startsWith('/api/v1/')) return next();
      handleApi(req, res).catch(error => { res.destroy(error); throw error; });
    });
  },
}] });
const address = server.httpServer.address();
let browser;
const failures = [];
try {
  browser = await chromium.launch({ headless: true, executablePath: process.env.MOZART_WEB_BROWSER_EXECUTABLE || undefined });
  const context = await browser.newContext({ viewport: { width: 1366, height: 900 }, acceptDownloads: true });
  const page = await context.newPage(); page.on('pageerror', error => failures.push(error.message));
  const card = title => page.locator('section').filter({ has: page.getByRole('heading', { name: title, exact: true }) });
  await page.goto(`http://127.0.0.1:${address.port}`);
  await page.getByText('API 在线', { exact: true }).waitFor(); await page.getByText('Hello', { exact: true }).first().waitFor();
  assert.equal(await card('翻译播报').count(), 0);
  assert.equal(await card('播报设置').count(), 0);
  await page.locator('#system-route [data-mode="rvc"]').click();
  await page.locator('.toast-progress').getByText('正在切换至变声 · 切换路由中', { exact: true }).waitFor();
  assert.equal(await page.locator('.toast-progress .m3-progress-indeterminate').count(), 1);
  assert.equal(snapshot.output_mode.requested, 'rvc'); assert.equal(snapshot.output_mode.applied, null);
  assert.equal(writes.filter(item => item.path === '/mode').length, 1);
  assert.equal(await card('播报设置').count(), 0);
  assert.equal(writes.some(item => item.path.startsWith('/preprocessor') || item.path.includes('mode/switch')), false);

  const broadcastMode = page.waitForResponse(res => res.url().endsWith('/api/v1/mode') && res.request().method() === 'PUT');
  await page.locator('#system-route [data-mode="broadcast"]').click();
  await broadcastMode;
  await card('播报设置').waitFor({ state: 'visible' });
  await card('播报设置').getByRole('button', { name: '清除播报队列', exact: true }).click();
  await page.locator('.toast-info').getByText('已清空播报队列', { exact: true }).waitFor();
  assert.equal(writes.some(item => item.path === '/speech/clear'), true);
  assert.equal(snapshot.bridge.speech_enabled, true);
  assert.equal(await card('播报设置').isVisible(), true);

  await card('路由').locator('.translate-toggle').click();
  await card('播报设置').getByText('翻译已关闭，当前不会触发播报。', { exact: true }).waitFor();
  await card('路由').locator('.translate-toggle').click();
  await page.locator('#system-route [data-mode="direct"]').click();
  await card('播报设置').waitFor({ state: 'detached' });

  const autoOption = page.locator('[data-manual-mode="auto"]');
  const manualOption = page.locator('[data-manual-mode="manual"]');
  await autoOption.getByText('自动塑形', { exact: true }).waitFor();
  assert.equal(await autoOption.getAttribute('aria-checked'), 'true');
  assert.equal(await manualOption.getAttribute('aria-checked'), 'false');
  assert.equal(await page.getByLabel('音高偏移', { exact: true }).count(), 0);
  assert.equal(await page.locator('.preset-actions').count(), 0);
  await manualOption.click();
  await page.getByLabel('音高偏移', { exact: true }).waitFor({ state: 'visible' });
  assert.equal(await manualOption.getAttribute('aria-checked'), 'true');
  assert.equal(snapshot.rvc_manual_params, true);
  // 滑块与快捷按钮调节即应用：被拒绝后回到已确认值；有效值写入后出现保存与恢复按钮。
  await card('变声参数').getByRole('button', { name: '-12', exact: true }).click();
  await card('变声参数').getByText('音高超出范围', { exact: true }).waitFor(); assert.equal(snapshot.rvc_params.pitch_shift, 0);
  assert.equal(await page.getByLabel('音高偏移', { exact: true }).inputValue(), '0');
  await page.getByLabel('音高偏移', { exact: true }).fill('3');
  await page.locator('.preset-actions.is-visible').waitFor();
  assert.equal(await page.getByLabel('音高偏移', { exact: true }).inputValue(), '3');
  assert.equal(await page.locator('[data-param-readout="pitch_shift"]').innerText(), '+3 半音');
  assert.equal(snapshot.rvc_params.pitch_shift, 3);
  const protectWrite = page.waitForResponse(res => res.url().endsWith('/api/v1/config') && res.request().method() === 'PUT');
  await page.getByLabel('清辅音保护', { exact: true }).fill('99');
  await page.waitForFunction(() => document.querySelector('[data-param-readout="protect"]')?.textContent?.trim() === '99%');
  await protectWrite;
  assert.equal(snapshot.rvc_params.protect, 0.005);
  await page.getByRole('button', { name: '保存为 default 预设', exact: true }).click();
  await page.waitForFunction(() => !document.querySelector('.preset-actions.is-visible'));
  await page.getByLabel('音高偏移', { exact: true }).fill('4');
  await page.locator('.preset-actions.is-visible').waitFor();
  await page.getByRole('button', { name: '恢复 default 预设', exact: true }).click();
  await page.waitForFunction(() => document.querySelector('#param-pitch_shift')?.value === '3');
  await autoOption.click();
  await page.getByLabel('音高偏移', { exact: true }).waitFor({ state: 'detached' });
  assert.equal(snapshot.rvc_manual_params, false);
  assert.equal(snapshot.rvc_params.pitch_shift, 3);
  assert.equal(await page.locator('.preset-actions').count(), 0);

  // 一键试音校准（manual_params=false 下可见）-> 全卡接管采音倒计时 + 锁控件 -> 精简预览卡 -> 应用推荐参数（5 步串行 PUT，不调 preset/save）。
  const paramsCard = page.locator('section[aria-label="变声参数"]');
  let releaseCalibrate;
  calibrateGate = new Promise(resolve => { releaseCalibrate = resolve; });
  const writesBeforeCalibrate = writes.length;
  await paramsCard.getByRole('button', { name: '一键试音校准', exact: true }).click();
  await paramsCard.locator('.calibrate-takeover').waitFor({ state: 'visible' });
  await paramsCard.getByText('正在采音', { exact: true }).waitFor();
  await paramsCard.getByText('扬声器已静音', { exact: true }).waitFor();
  assert.equal(await page.locator('#system-route [data-mode="rvc"]').isDisabled(), true);
  releaseCalibrate();
  calibrateGate = undefined;

  const previewCard = paramsCard.locator('[aria-label="试音校准推荐结果"]');
  await previewCard.waitFor({ state: 'visible' });
  await previewCard.getByText('+4 半音', { exact: true }).waitFor();
  await previewCard.getByText('34%', { exact: true }).waitFor();
  await previewCard.getByText('75%', { exact: true }).waitFor();
  assert.equal(await previewCard.getByText('查看详细检测数据', { exact: true }).count(), 0);
  await previewCard.getByText('当前模型无有效 .index，已跳过索引与保护搜索，保持默认回退（0% / 34%）。', { exact: true }).waitFor();
  assert.equal(snapshot.rvc_manual_params, false);
  assert.equal(snapshot.rvc_params.pitch_shift, 3);

  await previewCard.getByRole('button', { name: '应用推荐参数', exact: true }).click();
  await page.getByLabel('音高偏移', { exact: true }).waitFor({ state: 'visible' });
  await page.locator('.preset-actions.is-visible').waitFor();
  const calibrateApplyWrites = writes.slice(writesBeforeCalibrate);
  assert.deepEqual(
    calibrateApplyWrites.filter(item => item.path === '/config').map(item => item.body),
    [
      { key: 'rvc.pitch_shift', value: '4' },
      { key: 'rvc.index_rate', value: '0' },
      { key: 'rvc.protect', value: '0.33' },
      { key: 'rvc.rms_mix_rate', value: '0.25' },
      { key: 'rvc.manual_params', value: 'true' },
    ],
  );
  assert.equal(calibrateApplyWrites.some(item => item.path === '/preset/save'), false);
  assert.equal(snapshot.rvc_manual_params, true);
  await autoOption.click();
  await page.getByLabel('音高偏移', { exact: true }).waitFor({ state: 'detached' });
  await page.getByLabel('输入', { exact: true }).selectOption('mic-b'); await card('设备').getByRole('button', { name: '设置输入设备', exact: true }).click();
  await card('设备').getByText('当前仅临时生效', { exact: true }).waitFor();
  assert.equal(writes.some(item => item.path === '/devices/use'), true);
  assert.equal(writes.some(item => item.path === '/services/pre/restart'), false);
  await card('设备').getByRole('button', { name: '设为默认', exact: true }).click();
  await card('设备').getByRole('button', { name: '设为默认', exact: true }).waitFor({ state: 'detached' });
  assert.equal(writes.some(item => item.path === '/services/pre/restart'), true);
  const devicesText = await card('设备').innerText();
  assert.doesNotMatch(devicesText, /REALTIME|实际：|webrtc-aec3|ERLE/);
  const paramsText = await card('变声参数').innerText();
  assert.doesNotMatch(paramsText, /星野示例|未加载|音高提取|L2 已就绪/);
  const systemText = await card('服务').innerText();
  assert.doesNotMatch(systemText, /增强后端|算法延迟|GPU 占用/);

  // 两层页面结构回归：顶栏不新增导航，主页上方角色舞台卡片只展示当前 1 个模型（116px 大头像、无标签徽章）并支持主页「快速切换」弹窗直接换模，且实时字幕完整落在首屏视口内。
  assert.equal(await page.locator('header.app-header [role="tablist"]').count(), 0);
  assert.equal(await page.locator('.workspace > #sec-voice').count(), 1);
  const homeVoiceCard = card('变声音色');
  await homeVoiceCard.getByText('星野示例', { exact: true }).first().waitFor();
  const homeAvatarBox = await homeVoiceCard.locator('.model-avatar.model-avatar-lg').boundingBox();
  assert.ok(homeAvatarBox && Math.round(homeAvatarBox.width) === 116 && Math.round(homeAvatarBox.height) === 116, `主页头像尺寸应为 116px：${JSON.stringify(homeAvatarBox)}`);
  const homeChips = await homeVoiceCard.locator('.chip').allTextContents();
  assert.deepEqual(homeChips.map(text => text.trim()), []);
  // Toast 挂载在 body 顶层且 z-index 高于弹窗遮罩层（60 > 50）。
  const toastLayerCheck = await page.evaluate(() => {
    const stack = document.querySelector('.toast-stack');
    return {
      onBody: stack?.parentElement === document.body,
      zIndex: stack ? Number(getComputedStyle(stack).zIndex) : 0,
    };
  });
  assert.equal(toastLayerCheck.onBody, true, 'ToastStack 应 Teleport 挂载至 document.body');
  assert.ok(toastLayerCheck.zIndex >= 60, `ToastStack z-index 应高于弹窗遮罩层(50)，实际：${toastLayerCheck.zIndex}`);
  const homeCardText = await homeVoiceCard.innerText();
  assert.doesNotMatch(homeCardText, /48k|自动塑形|动漫/);
  assert.equal(await page.locator('[data-model-id]').count(), 0);
  assert.equal(await homeVoiceCard.getByText('晴空男声', { exact: true }).count(), 0);
  const subtitleAboveFold = await page.evaluate(() => {
    const sub = document.querySelector('section[aria-label="实时字幕"]');
    if (!sub) return { ok: false };
    const rect = sub.getBoundingClientRect();
    return { ok: rect.top >= 0 && rect.bottom <= window.innerHeight, top: rect.top, bottom: rect.bottom, vh: window.innerHeight };
  });
  assert.equal(subtitleAboveFold.ok, true, `主页实时字幕被挤出首屏：${JSON.stringify(subtitleAboveFold)}`);
  assert.equal(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth), true);

  // 点击主页角色头像打开「快速切换」弹窗：居中无遮挡，点击角色直接切换并关闭弹窗。
  await homeVoiceCard.locator('.voice-avatar-trigger').click();
  const quickPicker = page.locator('[role="dialog"][aria-label="快速切换角色"]');
  await quickPicker.waitFor({ state: 'visible' });
  assert.equal(await quickPicker.evaluate(el => el.closest('.modal-backdrop')?.parentElement === document.body), true);
  await quickPicker.getByLabel('快速切换模型 model-b', { exact: true }).click();
  await quickPicker.waitFor({ state: 'detached' });
  await homeVoiceCard.getByText('晴空男声', { exact: true }).first().waitFor();
  await homeVoiceCard.locator('.voice-avatar-trigger').click();
  await quickPicker.waitFor({ state: 'visible' });
  await quickPicker.getByLabel('快速切换模型 model-a', { exact: true }).click();
  await quickPicker.waitFor({ state: 'detached' });
  await homeVoiceCard.getByText('星野示例', { exact: true }).first().waitFor();

  // 点击主页「切换 / 管理」进入独立模型整页：右侧栏、字幕、底栏隐藏，卡片在宽屏为 3 列排布；有图角色展示 88px 大头像，无图角色不渲染头像，且卡片不显示标签徽章。
  await homeVoiceCard.getByRole('button', { name: '切换 / 管理', exact: true }).click();
  const modelsPage = card('变声音色与模型管理');
  await modelsPage.waitFor({ state: 'visible' });
  assert.equal(await page.locator('aside.right-sidebar').count(), 0);
  assert.equal(await page.locator('section[aria-label="实时字幕"]').count(), 0);
  assert.equal(await page.locator('nav.mobile-nav').count(), 0);
  assert.equal(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth), true);
  assert.equal(await page.evaluate(() => getComputedStyle(document.querySelector('.model-card-grid')).gridTemplateColumns.split(' ').length), 3);
  const gridAvatarBox = await modelsPage.locator('[data-model-id="model-a"] .model-avatar.model-avatar-md').boundingBox();
  assert.ok(gridAvatarBox && Math.round(gridAvatarBox.width) === 88 && Math.round(gridAvatarBox.height) === 88, `卡片头像尺寸应为 88px：${JSON.stringify(gridAvatarBox)}`);
  assert.equal(await modelsPage.locator('[data-model-id="model-b"] .model-avatar').count(), 0);
  assert.deepEqual((await modelsPage.locator('[data-model-id="model-a"] .chip').allTextContents()).map(t => t.trim()), ['当前']);
  assert.equal(await modelsPage.locator('[data-model-id="model-d"] .chip').count(), 0);
  const gridText = await modelsPage.locator('.model-card-grid').innerText();
  assert.doesNotMatch(gridText, /40k|48k|32k|自动塑形|仅文件|动漫|旁白|活泼|新闻/);
  // 按标签搜索仍生效（如搜「旁白」筛出 model-b）。
  await modelsPage.locator('#model-search').fill('旁白');
  assert.equal(await modelsPage.locator('[data-model-id]').count(), 1);
  assert.equal(await modelsPage.locator('[data-model-id="model-b"]').count(), 1);
  await modelsPage.getByLabel('清空搜索', { exact: true }).click();
  assert.equal(await modelsPage.locator('[data-model-id]').count(), 4);
  await page.screenshot({ path: join(evidence, 'models-desktop.png'), fullPage: true });

  await modelsPage.getByLabel('切换模型 model-b', { exact: true }).click();
  await page.waitForFunction(() => document.querySelector('[data-model-id="model-b"]')?.textContent?.includes('当前使用中'));
  await modelsPage.getByLabel('切换模型 model-a', { exact: true }).click();
  await page.waitForFunction(() => document.querySelector('[data-model-id="model-a"]')?.textContent?.includes('当前使用中'));

  // 返回控制台后再分别从主页「定制训练」「导入」按钮直达对应独立分页。
  await modelsPage.getByRole('button', { name: '返回控制台', exact: true }).click();
  await page.locator('aside.right-sidebar').waitFor({ state: 'visible' });

  const writesBeforeDemo = writes.length;
  await homeVoiceCard.getByRole('button', { name: '定制训练', exact: true }).click();
  await modelsPage.getByText('演示预览 · 私密音色定制流程', { exact: true }).waitFor();
  assert.equal(await page.locator('aside.right-sidebar').count(), 0);
  await modelsPage.getByRole('button', { name: '载入示例干声', exact: true }).click();
  await modelsPage.locator('input[type="checkbox"]').check();
  await modelsPage.getByRole('button', { name: '开始演示定制', exact: true }).click();
  await modelsPage.getByRole('button', { name: '一键快进', exact: true }).click();
  await modelsPage.getByRole('button', { name: '前往导入与管理', exact: true }).click();
  assert.equal(writes.length, writesBeforeDemo);
  await modelsPage.getByRole('button', { name: '开始导入', exact: true }).waitFor();
  const listAvatarBox = await modelsPage.locator('.model-import-manage .model-avatar.model-avatar-sm').first().boundingBox();
  assert.ok(listAvatarBox && Math.round(listAvatarBox.width) === 40 && Math.round(listAvatarBox.height) === 40, `导入管理列表头像尺寸应为 40px：${JSON.stringify(listAvatarBox)}`);
  assert.equal(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth), true);
  const importText = await modelsPage.innerText();
  assert.doesNotMatch(importText, /python|venv|onnx|trtexec|tensorrt|rvc_source|import_model\.py/i);

  // 回归断言：三处模态弹窗通过 Teleport 挂在 body 顶层，在 1366x900 与 960x846 桌面视口均水平居中且主按钮中心/右缘不被遮挡。
  async function assertModalUnobstructed(dialogLabel, primaryButtonText) {
    const dialog = page.locator(`[role="dialog"][aria-label="${dialogLabel}"]`);
    await dialog.waitFor({ state: 'visible' });
    const metrics = await page.evaluate(({ label, btnText }) => {
      const el = document.querySelector(`[role="dialog"][aria-label="${label}"]`);
      const backdrop = el?.closest('.modal-backdrop');
      const btn = [...(el?.querySelectorAll('button') ?? [])].find(item => item.textContent?.trim() === btnText);
      if (!el || !backdrop || !btn) return { found: false };
      const dRect = el.getBoundingClientRect();
      const bRect = btn.getBoundingClientRect();
      const centerHit = document.elementFromPoint(bRect.left + bRect.width / 2, bRect.top + bRect.height / 2);
      const rightEdgeHit = document.elementFromPoint(bRect.right - 2, bRect.top + bRect.height / 2);
      const sidebar = document.querySelector('aside.right-sidebar');
      return {
        found: true,
        mountedToBody: backdrop.parentElement === document.body,
        inViewport: dRect.left >= 0 && dRect.right <= window.innerWidth && dRect.top >= 0 && dRect.bottom <= window.innerHeight,
        centerDelta: Math.abs((dRect.left + dRect.right) / 2 - window.innerWidth / 2),
        centerHitsBtn: centerHit === btn || btn.contains(centerHit),
        rightEdgeHitsBtn: rightEdgeHit === btn || btn.contains(rightEdgeHit),
        centerHitsSidebar: Boolean(sidebar && centerHit && sidebar.contains(centerHit)),
        rightEdgeHitsSidebar: Boolean(sidebar && rightEdgeHit && sidebar.contains(rightEdgeHit)),
      };
    }, { label: dialogLabel, btnText: primaryButtonText });
    assert.equal(metrics.found, true, `未找到弹窗 ${dialogLabel} 或按钮 ${primaryButtonText}`);
    assert.equal(metrics.mountedToBody, true, `${dialogLabel} 必须挂载在 document.body 顶层`);
    assert.equal(metrics.inViewport, true, `${dialogLabel} 超出视口边界`);
    assert.ok(metrics.centerDelta <= 2, `${dialogLabel} 未水平居中（偏差 ${metrics.centerDelta}px）`);
    assert.equal(metrics.centerHitsBtn, true, `${dialogLabel} 主按钮中心未命中自身`);
    assert.equal(metrics.rightEdgeHitsBtn, true, `${dialogLabel} 主按钮右缘被遮挡`);
    assert.equal(metrics.centerHitsSidebar, false, `${dialogLabel} 主按钮中心被 right-sidebar 遮挡`);
    assert.equal(metrics.rightEdgeHitsSidebar, false, `${dialogLabel} 主按钮右缘被 right-sidebar 遮挡`);
  }

  // 1366x900 视口校验停服确认弹窗、编辑资料弹窗与删除确认弹窗。
  await modelsPage.locator('input[aria-label="主模型文件"]').setInputFiles({ name: 'demo-voice.pth', mimeType: 'application/octet-stream', buffer: Buffer.from('weights') });
  await modelsPage.getByRole('button', { name: '开始导入', exact: true }).click();
  await assertModalUnobstructed('确认暂停服务并开始导入', '确认停服并开始导入');
  await page.locator('[role="dialog"][aria-label="确认暂停服务并开始导入"]').getByRole('button', { name: '取消', exact: true }).click();
  assert.equal(await page.locator('.modal-backdrop').count(), 0);

  await modelsPage.getByRole('tab', { name: '角色切换', exact: true }).click();
  await modelsPage.getByLabel('编辑 model-a 资料', { exact: true }).click();
  await assertModalUnobstructed('编辑角色资料', '保存资料');
  await page.locator('[role="dialog"][aria-label="编辑角色资料"]').getByRole('button', { name: '取消', exact: true }).click();
  assert.equal(await page.locator('.modal-backdrop').count(), 0);

  await modelsPage.getByLabel('删除 model-b', { exact: true }).click();
  await assertModalUnobstructed('确认删除空闲模型', '确认删除');
  await page.locator('[role="dialog"][aria-label="确认删除空闲模型"]').getByRole('button', { name: '取消', exact: true }).click();
  assert.equal(await page.locator('.modal-backdrop').count(), 0);

  // 960x846 窄桌面视口复验：整页无横向溢出、3 列排布正常，三处弹窗均居中且主按钮右缘不被遮挡。
  await page.setViewportSize({ width: 960, height: 846 });
  assert.equal(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth), true);
  assert.equal(await page.evaluate(() => getComputedStyle(document.querySelector('.model-card-grid')).gridTemplateColumns.split(' ').length), 3);
  await modelsPage.getByLabel('编辑 model-a 资料', { exact: true }).click();
  await assertModalUnobstructed('编辑角色资料', '保存资料');
  await page.keyboard.press('Escape');
  assert.equal(await page.locator('.modal-backdrop').count(), 0);

  await modelsPage.getByLabel('删除 model-b', { exact: true }).click();
  await assertModalUnobstructed('确认删除空闲模型', '确认删除');
  await page.keyboard.press('Escape');
  assert.equal(await page.locator('.modal-backdrop').count(), 0);

  await modelsPage.getByRole('tab', { name: '导入与管理', exact: true }).click();
  await modelsPage.locator('input[aria-label="主模型文件"]').setInputFiles({ name: 'demo-voice.pth', mimeType: 'application/octet-stream', buffer: Buffer.from('weights') });
  await modelsPage.getByRole('button', { name: '开始导入', exact: true }).click();
  await assertModalUnobstructed('确认暂停服务并开始导入', '确认停服并开始导入');
  await page.keyboard.press('Escape');
  assert.equal(await page.locator('.modal-backdrop').count(), 0);

  // 返回控制台在 960x846 下同样确认主页首屏字幕可见、无横向溢出，再切回 1366x900。
  await modelsPage.getByRole('button', { name: '返回控制台', exact: true }).click();
  await page.locator('aside.right-sidebar').waitFor({ state: 'visible' });
  assert.equal(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth), true);
  assert.equal(await page.evaluate(() => {
    const sub = document.querySelector('section[aria-label="实时字幕"]');
    return Boolean(sub && sub.getBoundingClientRect().top < window.innerHeight);
  }), true);
  await page.setViewportSize({ width: 1366, height: 900 });

  await card('文件转换').locator('input[type=file]').setInputFiles({ name: 'sample.wav', mimeType: 'audio/wav', buffer: wav });
  await page.locator('.toast-info').getByText('已加入转换队列：sample.wav', { exact: true }).waitFor();
  await card('文件转换').getByText('排队中', { exact: true }).waitFor();
  jobs[0] = jobFixture({ job_id: 'job-new', state: 'processing', progress: { stage: 'infer', percent: 40, blocks_done: 2, blocks_total: 5 } });
  snapshot.arbiter = { gpu: { owner: 'file' }, file_return_pending: false };
  broadcastStatus();
  await card('文件转换').getByRole('button', { name: '刷新', exact: true }).click();
  await card('文件转换').getByText('处理中', { exact: true }).waitFor();
  assert.equal(await page.getByRole('button', { name: '停止系统', exact: true }).isDisabled(), true);
  assert.equal(await card('变声参数').getByRole('button', { name: '一键试音校准', exact: true }).isDisabled(), true);
  assert.equal(await card('文件转换').getByRole('button', { name: '取消 sample.wav', exact: true }).isDisabled(), false);

  jobs[0] = jobFixture({ job_id: 'job-new', state: 'completed', result_ready: true, progress: { stage: 'publish', percent: 100, blocks_done: 1, blocks_total: 1 } });
  snapshot.arbiter = { gpu: { owner: null }, file_return_pending: false };
  broadcastStatus();
  const [download] = await Promise.all([page.waitForEvent('download'), card('文件转换').getByRole('button', { name: '下载', exact: true }).click()]);
  assert.equal(download.suggestedFilename(), 'result.wav'); assert.deepEqual(await readFile(await download.path()), wav);
  assert.equal(await page.getByRole('button', { name: '停止系统', exact: true }).isDisabled(), false);

  jobs.push(jobFixture({ job_id: 'job-second', name: 'newer.wav', state: 'completed', result_ready: true, created_unix_ms: 2, progress: { stage: 'publish', percent: 100, blocks_done: 1, blocks_total: 1 } }));
  await card('文件转换').getByRole('button', { name: '刷新', exact: true }).click();
  await card('文件转换').getByText('newer.wav', { exact: true }).waitFor();
  const jobNames = await card('文件转换').locator('ul > li .text-sm.font-bold').allTextContents();
  assert.deepEqual(jobNames.map(text => text.trim()), ['newer.wav', 'sample.wav']);

  subtitleHistory.push({ id: 'browser-1:200', record: subtitleFixture({ revision: 2, en: 'Updated translation', translation_status: 'completed', received_at: live.received_at }) });
  let resumeSubtitles;
  subtitleReconnectGate = new Promise(resolve => { resumeSubtitles = resolve; });
  for (const res of subtitleStreams) { sendEvent(res, 'subtitle', subtitleHistory.at(-1).record, 'browser-1:200'); res.end(); }
  await page.getByText('Updated translation', { exact: true }).first().waitFor();
  assert.equal(await card('SUB').locator('.subtitle-item').count(), 1);
  subtitleHistory.push({ id: 'browser-1:300', record: subtitleFixture({ utterance_id: 'boot-a:2', seq: 2, zh: '断线期间的新句', en: 'Recovered while offline', translation_status: 'completed', received_at: live.received_at }) });
  const reconnected = once(events, 'subtitle-connection', { signal: AbortSignal.timeout(5000) });
  resumeSubtitles(); subtitleReconnectGate = undefined;
  const [resume] = await reconnected; assert.equal(resume.cursor, 'browser-1:200');
  await page.getByText('Recovered while offline', { exact: true }).waitFor();
  await page.waitForFunction(() => document.querySelector('section[aria-label="实时字幕"]')?.getAttribute('data-online') === 'true');
  assert.equal(await page.getByText('推送连接已断开，正在重连', { exact: true }).count(), 0);
  assert.equal(await page.getByText('Updated translation', { exact: true }).count(), 1);
  assert.equal(await card('SUB').locator('.subtitle-item').count(), 2);
  assert.equal(await card('SUB').getByText('Recovered while offline', { exact: true }).count(), 1);
  assert.equal(await card('SUB').getByText('Hello', { exact: true }).count(), 0);
  // 新字幕到达后歌词自动滚到底部。
  assert.equal(await page.evaluate(() => { const box = document.querySelector('.subtitle-scroll'); return box.scrollTop + box.clientHeight >= box.scrollHeight - 1; }), true);
  // INFO 展开后尾随服务日志。
  await page.getByText('INFO', { exact: true }).click();
  await page.getByText('frame=200', { exact: false }).waitFor();
  await page.screenshot({ path: join(evidence, 'desktop.png'), fullPage: true });
  assert.equal(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth), true);
  await page.setViewportSize({ width: 390, height: 844 });
  await page.evaluate(() => window.scrollTo(0, 0));
  const mobileToastAvoidance = await page.evaluate(() => {
    const header = document.querySelector('header.app-header');
    const stack = document.querySelector('.toast-stack');
    if (!header || !stack) return { ok: false };
    const hRect = header.getBoundingClientRect();
    const sRect = stack.getBoundingClientRect();
    return {
      ok: stack.classList.contains('is-below-header') && sRect.top >= hRect.bottom - 4,
      headerBottom: Math.round(hRect.bottom),
      toastTop: Math.round(sRect.top),
    };
  });
  assert.equal(mobileToastAvoidance.ok, true, `移动端顶部 Toast 应避让三行顶栏：${JSON.stringify(mobileToastAvoidance)}`);
  await page.screenshot({ path: join(evidence, 'mobile.png'), fullPage: true });
  assert.equal(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth), true);
  assert.equal(await page.locator('nav.mobile-nav').count(), 1);
  assert.equal(await page.evaluate(() => {
    const sub = document.querySelector('section[aria-label="实时字幕"]');
    return Boolean(sub && sub.getBoundingClientRect().top < window.innerHeight);
  }), true);
  await card('变声音色').getByRole('button', { name: '切换 / 管理', exact: true }).click();
  await card('变声音色与模型管理').waitFor({ state: 'visible' });
  assert.equal(await page.locator('nav.mobile-nav').count(), 0);
  assert.equal(await page.evaluate(() => getComputedStyle(document.querySelector('.model-card-grid')).gridTemplateColumns.split(' ').length), 1);
  assert.equal(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth), true);
  await card('变声音色与模型管理').getByRole('button', { name: '返回控制台', exact: true }).click();
  await page.locator('nav.mobile-nav').waitFor({ state: 'visible' });
  await page.getByRole('button', { name: '切换亮暗主题' }).click(); assert.equal(await page.locator('html').getAttribute('data-theme'), 'dark');
  await page.screenshot({ path: join(evidence, 'mobile-dark.png'), fullPage: true });

  await page.getByRole('button', { name: '停止系统', exact: true }).click();
  await page.locator('[aria-label="系统连接状态"]').getByText('后台控制服务未启动', { exact: true }).waitFor();
  assert.equal(await page.locator('.toast-stack .toast-error').count(), 0);
  assert.equal(await page.getByRole('button', { name: '停止系统', exact: true }).isDisabled(), true);
  await page.getByRole('button', { name: '启动系统', exact: true }).click(); await page.locator('[data-service="pre"][data-state="running"]').waitFor();
  assert.deepEqual(failures, []);
  await writeFile(join(evidence, 'result.json'), JSON.stringify({ mock_api: true, browser: await browser.version(), viewports: ['1366x900', '390x844'], checks: ['route-intent', 'config-rejection', 'draft', 'pending-restart', 'file-queue', 'download-bytes', 'subtitle-reconnect', 'layout', 'theme', 'down-up'], writes, failures }, null, 2));
  console.log(`浏览器契约检查通过；证据：${evidence}`);
} finally {
  await browser?.close();
  for (const res of [...statusStreams, ...subtitleStreams]) res.destroy();
  server.httpServer.closeAllConnections();
  await new Promise((resolve, reject) => server.httpServer.close(error => error ? reject(error) : resolve()));
}
