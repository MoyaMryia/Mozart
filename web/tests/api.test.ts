import { afterEach, describe, expect, it, vi } from 'vitest';
import { ApiError, client, downloadResult, modelAvatarUrl } from '../src/api';
import { envelopeSchema } from '../src/contracts';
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
});
