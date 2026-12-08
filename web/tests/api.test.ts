import { afterEach, describe, expect, it, vi } from 'vitest';
import { ApiError, client, downloadResult, finderStagingAvatarUrl, modelAvatarUrl, streamFinderChat, streamFinderSession } from '../src/api';
import { envelopeSchema, modelImportStatusSchema, type FinderChatEvent } from '../src/contracts';
import { jsonResponse, errorResponse, modelImportFixture, statusFixture } from './fixtures';

afterEach(() => vi.unstubAllGlobals());
describe('HTTP 契约', () => {
  it('旧路由接口调用 PUT /api/v1/route', async () => {
    const fetcher = vi.fn().mockResolvedValue(jsonResponse({ route: 'rvc' })); vi.stubGlobal('fetch', fetcher);
    await client.route('rvc');
    expect(fetcher).toHaveBeenCalledOnce();
    expect(fetcher.mock.calls[0][0]).toBe('/api/v1/route');
    expect(fetcher.mock.calls[0][1]).toMatchObject({ method: 'PUT', body: '{"route":"rvc"}' });
  });
  it('切换托管输出模式调用 PUT /api/v1/mode 并解析返回快照', async () => {
    const reply = { requested: 'broadcast', applied: null, phase: 'opening_speech', last_error: null };
    const fetcher = vi.fn().mockResolvedValue(jsonResponse(reply)); vi.stubGlobal('fetch', fetcher);
    const result = await client.mode('broadcast');
    expect(fetcher).toHaveBeenCalledOnce();
    expect(fetcher.mock.calls[0][0]).toBe('/api/v1/mode');
    expect(fetcher.mock.calls[0][1]).toMatchObject({ method: 'PUT', body: '{"mode":"broadcast"}' });
    expect(result).toEqual(reply);
  });
  it('清除播报队列调用 POST /api/v1/speech/clear', async () => {
    const fetcher = vi.fn().mockResolvedValue(jsonResponse({})); vi.stubGlobal('fetch', fetcher);
    await client.speechClear();
    expect(fetcher).toHaveBeenCalledOnce();
    expect(fetcher.mock.calls[0][0]).toBe('/api/v1/speech/clear');
    expect(fetcher.mock.calls[0][1]).toMatchObject({ method: 'POST', body: '{}' });
  });
  it('读取四字段信封，保留期望路由和实际路由', async () => {
    const snapshot = statusFixture(); snapshot.route.desired = 'rvc';
    vi.stubGlobal('fetch', vi.fn().mockResolvedValue(jsonResponse(snapshot)));
    const status = await client.status(); expect(status.route).toEqual({ desired: 'rvc', active: 'direct' });
  });
  it('上游拒绝保留 code 与 reason', async () => {
    vi.stubGlobal('fetch', vi.fn().mockResolvedValue(errorResponse('Busy', '队列已满', 409)));
    await expect(client.pause(true)).rejects.toMatchObject({ code: 'Busy', message: '队列已满', httpStatus: 409, resultUnknown: false });
  });
  it('非 JSON 与损坏状态都明确失败', async () => {
    const fetcher = vi.fn().mockResolvedValueOnce(new Response('<html>page</html>', { status: 200 }))
      .mockResolvedValueOnce(jsonResponse({ route: { desired: 'rvc', active: 'pretend' } }));
    vi.stubGlobal('fetch', fetcher);
    await expect(client.status()).rejects.toBeInstanceOf(ApiError);
    await expect(client.status()).rejects.toMatchObject({ code: 'InvalidResponse' });
  });
  it('网络失败的写请求标记未知且绝不重试', async () => {
    const fetcher = vi.fn().mockRejectedValue(new TypeError('connection lost')); vi.stubGlobal('fetch', fetcher);
    await expect(client.up()).rejects.toMatchObject({ resultUnknown: true, code: 'NetworkUnavailable' });
    expect(fetcher).toHaveBeenCalledOnce();
  });
  it('只读查询网络失败不标记写入结果未知', async () => {
    vi.stubGlobal('fetch', vi.fn().mockRejectedValue(new TypeError('lost')));
    await expect(client.status()).rejects.toMatchObject({ resultUnknown: false });
  });
  it('热切声卡调用 PUT /api/v1/devices/use 并校验返回结构与未知结果语义', async () => {
    const reply = { kind: 'capture', device: 'mic-b', previous_device: 'mic-a' };
    const fetcher = vi.fn().mockResolvedValue(jsonResponse(reply));
    vi.stubGlobal('fetch', fetcher);
    const result = await client.useDevice('capture', 'mic-b');
    expect(fetcher).toHaveBeenCalledOnce();
    expect(fetcher.mock.calls[0][0]).toBe('/api/v1/devices/use');
    expect(fetcher.mock.calls[0][1]).toMatchObject({ method: 'PUT', body: '{"kind":"capture","device":"mic-b"}' });
    expect(result).toEqual(reply);

    const fBad = vi.fn().mockResolvedValue(jsonResponse({ kind: 'capture', device: 'mic-b' }));
    vi.stubGlobal('fetch', fBad);
    await expect(client.useDevice('capture', 'mic-b')).rejects.toMatchObject({ code: 'InvalidResponse', resultUnknown: true });

    const fTimeout = vi.fn().mockResolvedValue(errorResponse('GatewayTimeout', '控制请求超时，执行结果未知', 504));
    vi.stubGlobal('fetch', fTimeout);
    await expect(client.useDevice('playback', 'speaker-b')).rejects.toMatchObject({ code: 'GatewayTimeout', resultUnknown: true });
    expect(fTimeout).toHaveBeenCalledOnce();
  });
  it('配置值使用字符串，保留待重启契约', async () => {
    const fetcher = vi.fn().mockResolvedValue(jsonResponse({ key: 'pre.capture_device', value: 'mic-b', restart_required: true, affected: ['pre'] }));
    vi.stubGlobal('fetch', fetcher);
    const result = await client.setConfig('pre.capture_device', 'mic-b');
    expect(result.restart_required).toBe(true);
    expect(JSON.parse(fetcher.mock.calls[0][1].body)).toEqual({ key: 'pre.capture_device', value: 'mic-b' });
  });
  it('上传字段为 file 与可选 model_id，不设置 multipart 边界', async () => {
    const fetcher = vi.fn().mockResolvedValue(jsonResponse({ job_id: 'j', state: 'queued', queue_position: 1 }, 202)); vi.stubGlobal('fetch', fetcher);
    await client.submit(new File(['audio'], 'sample.wav'), 'missing-model');
    const init = fetcher.mock.calls[0][1];
    expect(init.body.get('file').name).toBe('sample.wav'); expect(init.body.get('model_id')).toBe('missing-model');
    expect(init.body.has('audio_file')).toBe(false); expect(init.headers).toBeUndefined();
  });
  it('下载拒绝不能当成 WAV 保存', async () => {
    vi.stubGlobal('fetch', vi.fn().mockResolvedValue(errorResponse('ResultUnavailable', '结果已驱逐', 409)));
    await expect(downloadResult('job-1')).rejects.toMatchObject({ code: 'ResultUnavailable' });
  });
  it('响应信封不能缺少 data', () => {
    expect(envelopeSchema.safeParse({ status: 'ok', code: 'Ok', reason: '' }).success).toBe(false);
  });
  it('配置响应不能缺少 value', async () => {
    vi.stubGlobal('fetch', vi.fn().mockResolvedValue(jsonResponse({})));
    await expect(client.config()).rejects.toMatchObject({ code: 'InvalidResponse' });
  });
  it('HTTP 错误不能包裹成功信封，写入结果仍未知', async () => {
    vi.stubGlobal('fetch', vi.fn().mockResolvedValue(jsonResponse({ state: 'running' }, 503)));
    await expect(client.up()).rejects.toMatchObject({ code: 'InvalidResponse', resultUnknown: true });
  });
  it('读取正文被取消时作为传输错误上报', async () => {
    const response = jsonResponse(statusFixture());
    vi.spyOn(response, 'json').mockRejectedValue(new DOMException('cancelled', 'AbortError'));
    vi.stubGlobal('fetch', vi.fn().mockResolvedValue(response));
    await expect(client.status()).rejects.toMatchObject({ code: 'NetworkUnavailable', resultUnknown: false });
  });
  it('下载正文中断必须明确失败', async () => {
    const body = new ReadableStream({ start(controller) { controller.error(new TypeError('socket closed')); } });
    vi.stubGlobal('fetch', vi.fn().mockResolvedValue(new Response(body, { headers: { 'Content-Type': 'audio/wav' } })));
    await expect(downloadResult('job-1')).rejects.toMatchObject({ code: 'NetworkUnavailable', message: 'WAV 下载传输中断' });
  });
  it('下载按 job_id 编码，不接受任意文件路径', async () => {
    const fetcher = vi.fn().mockResolvedValue(new Response('wave', { headers: { 'Content-Type': 'audio/wav', 'Content-Disposition': "attachment; filename*=UTF-8''%E7%BB%93%E6%9E%9C.wav" } }));
    vi.stubGlobal('fetch', fetcher);
    const result = await downloadResult('id/a'); expect(result.name).toBe('结果.wav');
    expect(fetcher.mock.calls[0][0]).toBe('/api/v1/files/id%2Fa/result');
  });
  it('模型元数据读取与局部更新保留省略与 null 清除语义', async () => {
    const metaReply = {
      model_id: 'frieren-40k',
      meta: { version: 1, display_name: '芙莉莲', tags: ['动漫'], note: null, voice_hint: 'female', source: null, avatar: null, updated_at: '2026-12-04T12:00:00Z' },
    };
    const fetcher = vi.fn()
      .mockResolvedValueOnce(jsonResponse(metaReply))
      .mockResolvedValueOnce(jsonResponse(metaReply));
    vi.stubGlobal('fetch', fetcher);
    const fetched = await client.modelMeta('frieren-40k');
    expect(fetched.meta.display_name).toBe('芙莉莲');
    expect(fetcher.mock.calls[0][0]).toBe('/api/v1/models/frieren-40k/meta');

    await client.setModelMeta('frieren-40k', { display_name: '芙莉莲', note: null, voice_hint: null });
    expect(fetcher.mock.calls[1][0]).toBe('/api/v1/models/frieren-40k/meta');
    expect(fetcher.mock.calls[1][1]).toMatchObject({ method: 'PUT' });
    const sent = JSON.parse(String(fetcher.mock.calls[1][1].body));
    expect(sent).toEqual({ display_name: '芙莉莲', note: null, voice_hint: null });
    expect('tags' in sent).toBe(false);
    expect('source' in sent).toBe(false);
  });
  it('模型头像上传、清除与缓存 URL 严格对齐契约', async () => {
    const sha = 'a'.repeat(64);
    const metaReply = {
      model_id: 'voice/1',
      meta: { version: 1, display_name: null, tags: [], note: null, voice_hint: null, source: null, avatar: { file: 'avatar.png', mime: 'image/png', sha256: sha }, updated_at: null },
    };
    const fetcher = vi.fn()
      .mockResolvedValueOnce(jsonResponse(metaReply))
      .mockResolvedValueOnce(jsonResponse({ ...metaReply, meta: { ...metaReply.meta, avatar: null } }));
    vi.stubGlobal('fetch', fetcher);
    const img = new File(['png'], 'face.png', { type: 'image/png' });
    await client.uploadModelAvatar('voice/1', img);
    expect(fetcher.mock.calls[0][0]).toBe('/api/v1/models/voice%2F1/avatar');
    expect(fetcher.mock.calls[0][1].method).toBe('PUT');
    expect((fetcher.mock.calls[0][1].body as FormData).get('avatar')).toBe(img);
    expect(fetcher.mock.calls[0][1].headers).toBeUndefined();

    await client.clearModelAvatar('voice/1');
    expect(fetcher.mock.calls[1][0]).toBe('/api/v1/models/voice%2F1/avatar');
    expect(fetcher.mock.calls[1][1]).toMatchObject({ method: 'DELETE' });

    expect(modelAvatarUrl('voice/1', sha)).toBe(`/api/v1/models/voice%2F1/avatar?v=${sha}`);
    expect(client.modelAvatarUrl('model-a', 'v1')).toBe('/api/v1/models/model-a/avatar?v=v1');
  });
  it('模型导入状态、提交、取消、删除与重载按契约构造请求', async () => {
    const fetcher = vi.fn()
      .mockResolvedValueOnce(jsonResponse(modelImportFixture({ state: 'running', stage: 'exporting', percent: 35 })))
      .mockResolvedValueOnce(jsonResponse({ job_id: 'imp-1', model_id: 'frieren-40k', state: 'running' }, 202))
      .mockResolvedValueOnce(jsonResponse({ job_id: 'imp-1', state: 'cancelling' }))
      .mockResolvedValueOnce(jsonResponse({ job_id: 'imp-1', state: 'cancelling' }))
      .mockResolvedValueOnce(jsonResponse({ model_id: 'old-voice', deleted_files: true }))
      .mockResolvedValueOnce(jsonResponse({ count: 3 }));
    vi.stubGlobal('fetch', fetcher);

    const status = await client.modelImportStatus();
    expect(status.stage).toBe('exporting');
    expect(fetcher.mock.calls[0][0]).toBe('/api/v1/models/import');

    const pkg = new File(['weights'], 'Frieren_40k.pth');
    const idx = new File(['idx'], 'Frieren_40k.index');
    const avatar = new File(['img'], 'avatar.webp', { type: 'image/webp' });
    const submitted = await client.submitModelImport({
      file: pkg,
      index: idx,
      avatar,
      model_id: 'frieren-40k',
      display_name: '芙莉莲',
      tags: ['动漫', '40k'],
      note: '轻柔女声',
      voice_hint: 'female',
      source: '自备素材',
      confirm_stop_services: true,
    });
    expect(submitted).toEqual({ job_id: 'imp-1', model_id: 'frieren-40k', state: 'running' });
    expect(fetcher.mock.calls[1][0]).toBe('/api/v1/models/import');
    expect(fetcher.mock.calls[1][1].method).toBe('POST');
    const form = fetcher.mock.calls[1][1].body as FormData;
    expect(form.get('file')).toBe(pkg);
    expect(form.get('index')).toBe(idx);
    expect(form.get('avatar')).toBe(avatar);
    expect(form.get('model_id')).toBe('frieren-40k');
    expect(form.get('display_name')).toBe('芙莉莲');
    expect(form.get('tags')).toBe('["动漫","40k"]');
    expect(form.get('note')).toBe('轻柔女声');
    expect(form.get('voice_hint')).toBe('female');
    expect(form.get('source')).toBe('自备素材');
    expect(form.get('confirm_stop_services')).toBe('true');

    await client.cancelModelImport();
    expect(fetcher.mock.calls[2][0]).toBe('/api/v1/models/import/cancel');
    expect(fetcher.mock.calls[2][1]).toMatchObject({ method: 'POST', body: '{}' });

    await client.cancelModelImport('imp-1');
    expect(fetcher.mock.calls[3][1]).toMatchObject({ method: 'POST', body: '{"job_id":"imp-1"}' });

    const removed = await client.removeModel('old-voice');
    expect(removed).toEqual({ model_id: 'old-voice', deleted_files: true });
    expect(fetcher.mock.calls[4][0]).toBe('/api/v1/models/old-voice');
    expect(fetcher.mock.calls[4][1]).toMatchObject({ method: 'DELETE' });

    const reloaded = await client.reloadModels();
    expect(reloaded).toEqual({ count: 3 });
    expect(fetcher.mock.calls[5][0]).toBe('/api/v1/models/reload');
    expect(fetcher.mock.calls[5][1]).toMatchObject({ method: 'POST', body: '{}' });
  });
  it('一键试音校准调用 POST /api/v1/rvc/calibrate 并校验 4 参数与 8 项诊断字段', async () => {
    const calibrateReply = {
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
    };
    const fetcher = vi.fn().mockResolvedValue(jsonResponse(calibrateReply));
    vi.stubGlobal('fetch', fetcher);
    const result = await client.rvcCalibrate();
    expect(fetcher).toHaveBeenCalledOnce();
    expect(fetcher.mock.calls[0][0]).toBe('/api/v1/rvc/calibrate');
    expect(fetcher.mock.calls[0][1]).toMatchObject({ method: 'POST', body: '{}' });
    expect(result).toEqual(calibrateReply);
  });
  it('一键试音校准缺少诊断字段或遇到 504/502/断网时绝不重试并正确标记 resultUnknown', async () => {
    const missingDiag = {
      pitch_shift: 0,
      index_rate: 0.5,
      protect: 0.33,
      rms_mix_rate: 0.25,
      diagnostics: {
        user_median_f0_hz: 185.0,
        target_f0_hz: 228.0,
        voiced_frames: 158,
        voiced_duration_s: 1.58,
        input_peak_dbfs: -2.39,
        noise_floor_dbfs: -49.59,
        snr_db: 26.33,
      },
    };
    const f1 = vi.fn().mockResolvedValue(jsonResponse(missingDiag));
    vi.stubGlobal('fetch', f1);
    await expect(client.rvcCalibrate()).rejects.toMatchObject({ code: 'InvalidResponse', resultUnknown: true });
    expect(f1).toHaveBeenCalledOnce();

    const f2 = vi.fn().mockResolvedValue(errorResponse('InvalidArgument', 'voiced_frames=12 < 50', 400));
    vi.stubGlobal('fetch', f2);
    await expect(client.rvcCalibrate()).rejects.toMatchObject({ code: 'InvalidArgument', httpStatus: 400, resultUnknown: false });

    const f3 = vi.fn().mockResolvedValue(errorResponse('NotReady', 'sculptor.json missing', 409));
    vi.stubGlobal('fetch', f3);
    await expect(client.rvcCalibrate()).rejects.toMatchObject({ code: 'NotReady', httpStatus: 409, resultUnknown: false });

    const f4 = vi.fn().mockResolvedValue(errorResponse('GatewayTimeout', '控制请求超时，执行结果未知', 504));
    vi.stubGlobal('fetch', f4);
    await expect(client.rvcCalibrate()).rejects.toMatchObject({ code: 'GatewayTimeout', httpStatus: 504, resultUnknown: true });
    expect(f4).toHaveBeenCalledOnce();

    const f5 = vi.fn().mockResolvedValue(errorResponse('BadGateway', '控制响应失败', 502));
    vi.stubGlobal('fetch', f5);
    await expect(client.rvcCalibrate()).rejects.toMatchObject({ code: 'BadGateway', httpStatus: 502, resultUnknown: true });
    expect(f5).toHaveBeenCalledOnce();

    const f6 = vi.fn().mockRejectedValue(new TypeError('connection reset'));
    vi.stubGlobal('fetch', f6);
    await expect(client.rvcCalibrate()).rejects.toMatchObject({ code: 'NetworkUnavailable', resultUnknown: true });
    expect(f6).toHaveBeenCalledOnce();
  });

  it('AI 找音色配置、数据源、会话、权重库与提案接口严格对齐契约', async () => {
    const configReply = {
      enabled: true,
      idle_timeout_secs: 300,
      llm_base_url: 'https://api.example.com/v1',
      llm_model: 'demo-chat',
      api_key_configured: true,
      api_key_hint: 'sk-...demo',
      llm_ready: true,
      max_staging_bytes: 2 * 1024 * 1024 * 1024,
      max_tool_steps: 12,
      max_sessions: 20,
      enabled_sources: ['demo-hub'],
      token_slots: { hf_token: { configured: true, hint: 'hf_...1234' } },
      secrets: {
        llm_api_key: { configured: true, hint: 'sk-...demo' },
        source_tokens: { hf_token: { configured: true, hint: 'hf_...1234' } },
      },
    };
    const sourcesReply = {
      sources: [{ name: 'demo-hub', display_name: 'Demo Hub', asset_kinds: ['rvc'], enabled: true, token_slot: 'hf_token', token_configured: true, builtin: true }],
      rejected: [],
    };
    const stagingReply = {
      items: [{ item_id: 'demo-item', model_id: 'demo-voice', display_name: 'Demo Voice', total_bytes: 42000, preflight: 'ok', preflight_ok: true, installed: false }],
      raw_files: [],
      used_bytes: 42000,
      max_bytes: 1024 * 1024 * 1024,
      max_staging_bytes: 1024 * 1024 * 1024,
      free_disk_bytes: 10 * 1024 * 1024 * 1024,
      download: null,
      active_download: { active: false },
    };
    const fetcher = vi.fn()
      .mockResolvedValueOnce(jsonResponse(configReply))
      .mockResolvedValueOnce(jsonResponse(configReply))
      .mockResolvedValueOnce(jsonResponse(sourcesReply))
      .mockResolvedValueOnce(jsonResponse({ reloaded: true, ...sourcesReply }))
      .mockResolvedValueOnce(jsonResponse({ sessions: [{ id: 's/1', session_id: 's/1', title: 'demo', message_count: 2, created_unix_ms: 1000, updated_unix_ms: 2000, updated_at: '2' }] }))
      .mockResolvedValueOnce(jsonResponse({ id: 's/1', session_id: 's/1', title: 'demo', created_unix_ms: 1000, updated_unix_ms: 2000, updated_at: '2', messages: [] }))
      .mockResolvedValueOnce(jsonResponse({ id: 's/1', session_id: 's/1', deleted: true }))
      .mockResolvedValueOnce(jsonResponse(stagingReply))
      .mockResolvedValueOnce(jsonResponse({ download_id: 'dl-1', candidate_id: 'cand-1', item_id: null, state: 'downloading', status: 'downloading', auto_install: true }))
      .mockResolvedValueOnce(jsonResponse({ cancelled: true, download_id: 'dl-1' }))
      .mockResolvedValueOnce(jsonResponse({ item_id: 'demo/item', job_id: 'imp-1', model_id: 'demo-voice', state: 'running' }))
      .mockResolvedValueOnce(jsonResponse({ item_id: 'demo/item', deleted: true, freed_bytes: 42000 }))
      .mockResolvedValueOnce(jsonResponse({ proposal_id: 'prop-1', action_type: 'install_models', status: 'confirmed', job_id: 'imp-1', batch_id: null, result: { job_id: 'imp-1', model_id: 'demo-voice', state: 'running' } }))
      .mockResolvedValueOnce(jsonResponse({ proposal_id: 'prop-2', action_type: 'delete_staging', status: 'rejected' }));
    vi.stubGlobal('fetch', fetcher);

    const cfg = await client.finderConfig();
    expect(cfg.api_key_hint).toBe('sk-...demo');
    expect(cfg.llm_ready).toBe(true);
    expect(fetcher.mock.calls[0][0]).toBe('/api/v1/finder/config');

    await client.setFinderConfig({ llm_model: 'demo-v2', api_key: null, tokens: { hf_token: 'tok-1' } });
    expect(fetcher.mock.calls[1][0]).toBe('/api/v1/finder/config');
    expect(JSON.parse(String(fetcher.mock.calls[1][1].body))).toEqual({
      llm_model: 'demo-v2',
      api_key: null,
      tokens: { hf_token: 'tok-1' },
    });

    expect((await client.finderSources()).sources).toHaveLength(1);
    expect((await client.reloadFinderSources()).sources).toHaveLength(1);
    expect(fetcher.mock.calls[3][0]).toBe('/api/v1/finder/sources/reload');

    expect((await client.finderSessions()).sessions[0].session_id).toBe('s/1');
    await client.finderSession('s/1');
    expect(fetcher.mock.calls[5][0]).toBe('/api/v1/finder/sessions/s%2F1');
    await client.deleteFinderSession('s/1');
    expect(fetcher.mock.calls[6][1]).toMatchObject({ method: 'DELETE' });

    expect((await client.finderStaging()).items[0].item_id).toBe('demo-item');
    await client.finderDownload({ candidate_id: 'cand-1', auto_install: true, confirm_compliance: true });
    expect(fetcher.mock.calls[8][0]).toBe('/api/v1/finder/staging/download');
    await client.finderCancelDownload();
    expect(fetcher.mock.calls[9][0]).toBe('/api/v1/finder/staging/cancel');
    await client.finderInstallStaging('demo/item', { confirm_stop_services: true, tier: 'balanced' });
    expect(fetcher.mock.calls[10][0]).toBe('/api/v1/finder/staging/demo%2Fitem/install');
    await client.finderDeleteStaging('demo/item');
    expect(fetcher.mock.calls[11][0]).toBe('/api/v1/finder/staging/demo%2Fitem');
    await client.finderConfirmProposal('prop-1', { confirm_stop_services: true });
    expect(fetcher.mock.calls[12][0]).toBe('/api/v1/finder/proposals/prop-1/confirm');
    await client.finderRejectProposal('prop-2');
    expect(fetcher.mock.calls[13][0]).toBe('/api/v1/finder/proposals/prop-2/reject');

    expect(finderStagingAvatarUrl('demo/item', 'v2')).toBe('/api/v1/finder/staging/demo%2Fitem/avatar?v=v2');
    expect(client.finderStagingAvatarUrl('demo-item')).toBe('/api/v1/finder/staging/demo-item/avatar');
  });

  it('streamFinderChat 逐块解析全部 7 类 SSE 事件并处理异常信封与取消', async () => {
    const encoder = new TextEncoder();
    const chunks = [
      ': heartbeat\n\n',
      'event: session\r\ndata: {"session_id":"sess-demo"}\r\n\r\n',
      'event: status_hint\ndata: {"text":"正在公开社区检索…"}\n\n',
      'event: text_delta\ndata: {"delta":"找到一个"}\n\n',
      'event: text_delta\ndata: {"delta":"示例音色"}\n\n',
      'event: cards\ndata: {"cards":[{"kind":"remote_candidate","candidate_id":"c-1","title":"Demo Voice","display_name":"Demo Voice","summary":"温柔清亮","installed":false}]}\n\n',
      'event: action_proposal\ndata: {"proposal_id":"p-1","action_type":"install_models","item_ids":["i-1"],"summary":"安装 Demo Voice","requires_stop_services":true,"status":"pending","items":[{"id":"i-1","label":"Demo Voice"}]}\n\n',
      'event: error\ndata: {"code":"RateLimit","reason":"访问较频繁"}\n\n',
      'event: done\ndata: {"session_id":"sess-demo","message":"找到一个示例音色"}\n\n',
    ];
    // 刻意在任意字节位置切分，验证跨块拼接与 CRLF 兼容。
    const full = chunks.join('');
    const parts = [full.slice(0, 47), full.slice(47, 130), full.slice(130, 260), full.slice(260)];
    const stream = new ReadableStream<Uint8Array>({
      start(controller) {
        for (const part of parts) controller.enqueue(encoder.encode(part));
        controller.close();
      },
    });
    const fetcher = vi.fn().mockResolvedValue(new Response(stream, {
      status: 200,
      headers: { 'Content-Type': 'text/event-stream; charset=utf-8' },
    }));
    vi.stubGlobal('fetch', fetcher);

    const received: FinderChatEvent[] = [];
    await streamFinderChat({ message: '找一个柔和女声' }, event => received.push(event));
    expect(fetcher.mock.calls[0][0]).toBe('/api/v1/finder/chat');
    expect(received.map(item => item.type)).toEqual([
      'session',
      'status_hint',
      'text_delta',
      'text_delta',
      'cards',
      'action_proposal',
      'error',
      'done',
    ]);
    expect(received[4].type === 'cards' && received[4].data.cards[0].candidate_id).toBe('c-1');
    expect(received[5].type === 'action_proposal' && received[5].data.proposal_id).toBe('p-1');

    // HTTP 错误 JSON 信封抛出带业务码的 ApiError。
    vi.stubGlobal('fetch', vi.fn().mockResolvedValue(errorResponse('Unsupported', 'weight finder disabled', 501)));
    await expect(streamFinderChat({ message: 'hi' }, () => {})).rejects.toMatchObject({
      code: 'Unsupported',
      httpStatus: 501,
    });

    // AbortError 映射为 Aborted。
    vi.stubGlobal('fetch', vi.fn().mockRejectedValue(new DOMException('aborted', 'AbortError')));
    await expect(streamFinderChat({ message: 'hi' }, () => {})).rejects.toMatchObject({ code: 'Aborted' });
  });

  it('ModelImportStatus 契约保留 failure_class 与批编译进度字段', () => {
    const parsed = modelImportStatusSchema.parse(modelImportFixture({
      state: 'failed',
      failure_class: 'resource_or_timeout',
      batch_id: 'batch-1',
      batch_index: 2,
      batch_total: 3,
      batch_results: [
        { model_id: 'demo-voice-1', display_name: '示例一', state: 'completed', error: null, failure_class: null },
        { model_id: 'demo-voice-2', display_name: '示例二', state: 'failed', error: 'timeout', failure_class: 'resource_or_timeout' },
      ],
    }));
    expect(parsed.failure_class).toBe('resource_or_timeout');
    expect(parsed.batch_total).toBe(3);
    expect(parsed.batch_results[1].failure_class).toBe('resource_or_timeout');
  });

  it('导入历史、会话续流/取消、清理缓存与 session_id 绑定按契约构造请求', async () => {
    const encoder = new TextEncoder();
    const fetcher = vi.fn()
      .mockResolvedValueOnce(jsonResponse({
        records: [{
          job_id: 'imp-h1',
          model_id: 'voice-demo',
          display_name: '示例音色',
          item_id: 'stg-1',
          state: 'completed',
          stage: 'restoring_services',
          started_unix_ms: 1700000000000,
          finished_unix_ms: 1700000060000,
        }],
      }))
      .mockResolvedValueOnce(jsonResponse({ cancelled: true }))
      .mockResolvedValueOnce(jsonResponse({ freed_bytes: 128000, removed_dirs: 2 }))
      .mockResolvedValueOnce(jsonResponse({ proposal_id: 'p-1', status: 'rejected', session_id: 's-1', continuation_started: true, run_id: 'r-1' }))
      .mockResolvedValueOnce(new Response(new ReadableStream<Uint8Array>({
        start(controller) {
          controller.enqueue(encoder.encode('id: 5\nevent: text_delta\ndata: {"delta":"继续回复"}\n\nid: 6\nevent: done\ndata: {"session_id":"s/1"}\n\n'));
          controller.close();
        },
      }), { status: 200, headers: { 'Content-Type': 'text/event-stream' } }));
    vi.stubGlobal('fetch', fetcher);

    const history = await client.modelImportHistory(10);
    expect(fetcher.mock.calls[0][0]).toBe('/api/v1/models/import/history?limit=10');
    expect(history.records[0].job_id).toBe('imp-h1');

    await client.finderCancelSession('s/1');
    expect(fetcher.mock.calls[1][0]).toBe('/api/v1/finder/sessions/s%2F1/cancel');
    expect(fetcher.mock.calls[1][1]).toMatchObject({ method: 'POST', body: '{}' });

    const cleaned = await client.finderCleanupOrphans();
    expect(fetcher.mock.calls[2][0]).toBe('/api/v1/finder/staging/cleanup-orphans');
    expect(cleaned).toEqual({ freed_bytes: 128000, removed_dirs: 2 });

    const rejected = await client.finderRejectProposal('p-1', { session_id: 's-1' });
    expect(fetcher.mock.calls[3][0]).toBe('/api/v1/finder/proposals/p-1/reject');
    expect(JSON.parse(String(fetcher.mock.calls[3][1].body))).toEqual({ session_id: 's-1' });
    expect(rejected.continuation_started).toBe(true);
    expect(rejected.run_id).toBe('r-1');

    const events: FinderChatEvent[] = [];
    await streamFinderSession('s/1', ev => events.push(ev), { after: 4 });
    expect(fetcher.mock.calls[4][0]).toBe('/api/v1/finder/sessions/s%2F1/stream?after=4');
    expect((fetcher.mock.calls[4][1].headers as Record<string, string>)['Last-Event-ID']).toBe('4');
    expect(events).toEqual([
      { type: 'text_delta', data: { delta: '继续回复' }, seq: 5 },
      { type: 'done', data: { session_id: 's/1', summary: null, status_summary: null, message: null }, seq: 6 },
    ]);
  });
});
