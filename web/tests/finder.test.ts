import { computed, nextTick, ref } from 'vue';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import type { ModelEntry, ModelImportStatus } from '../src/contracts';
import { sanitizeFinderError, sanitizeFinderHint } from '../src/models';
import { FINDER_SESSION_STORAGE_KEY, useFinder, type FinderStore } from '../src/useFinder';
import { errorResponse, jsonResponse, modelFixture, modelImportFixture } from './fixtures';

const activeStores: FinderStore[] = [];

function createTestStore(overrides: {
  models?: ModelEntry[];
  modelImport?: ModelImportStatus | null;
} = {}) {
  const models = ref<ModelEntry[]>(overrides.models ?? [modelFixture({ id: 'model-a', loaded: true })]);
  const activeModelId = computed(() => models.value.find(item => item.loaded)?.id ?? '');
  const modelImport = ref<ModelImportStatus | null>(overrides.modelImport ?? modelImportFixture());
  const modelImportActive = computed(() => modelImport.value?.state === 'running' || modelImport.value?.state === 'cancelling');
  const notices: string[] = [];
  const refreshModels = vi.fn(async () => {});

  const store = useFinder({
    models,
    activeModelId,
    modelImport: computed(() => modelImport.value),
    modelImportActive,
    notify: message => notices.push(message),
    refreshModels,
  });
  activeStores.push(store);
  return { store, models, modelImport, notices, refreshModels };
}

function sseResponse(events: string[]) {
  const encoder = new TextEncoder();
  const body = new ReadableStream<Uint8Array>({
    start(controller) {
      for (const chunk of events) controller.enqueue(encoder.encode(chunk));
      controller.close();
    },
  });
  return new Response(body, { status: 200, headers: { 'Content-Type': 'text/event-stream; charset=utf-8' } });
}

async function flush() {
  for (let i = 0; i < 40; i++) await Promise.resolve();
  await nextTick();
}

beforeEach(() => {
  vi.useFakeTimers();
  localStorage.clear();
  sessionStorage.clear();
});

afterEach(() => {
  for (const store of activeStores.splice(0)) store.dispose();
  vi.unstubAllGlobals();
  vi.useRealTimers();
});

describe('useFinder 共享状态与跨端口续流', () => {
  it('首次进入自动恢复进行中会话并按 last_event_seq 挂载 /sessions/{id}/stream，显式停止才调 /cancel', async () => {
    let streamController!: ReadableStreamDefaultController<Uint8Array>;
    const encoder = new TextEncoder();
    const cancelCalls: string[] = [];
    const streamUrls: string[] = [];

    const fetcher = vi.fn(async (path: string, init: RequestInit = {}) => {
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
          enabled_sources: ['modelscope'],
          token_slots: {},
        });
      }
      if (path === '/api/v1/finder/staging') {
        return jsonResponse({ items: [], used_bytes: 0, max_bytes: 1024 * 1024, orphan_download_bytes: 0, import_active: false, download: null });
      }
      if (path === '/api/v1/finder/sessions') {
        return jsonResponse({
          active_session_id: 'sess-running',
          sessions: [
            { session_id: 'sess-running', title: '找温柔女声', message_count: 2, running: true, last_run_status: 'running', updated_at: '2026-12-08' },
          ],
        });
      }
      if (path === '/api/v1/finder/sessions/sess-running' && method === 'GET') {
        return jsonResponse({
          session_id: 'sess-running',
          title: '找温柔女声',
          running: true,
          active_run_id: 'run-42',
          last_event_seq: 3,
          messages: [
            { id: 'm1', role: 'user', text: '找温柔女声', cards: [], proposals: [] },
            {
              id: 'm2',
              role: 'assistant',
              text: '已搜索部分结果：',
              status: 'running',
              status_hints: ['正在 ModelScope 搜索…'],
              cards: [],
              proposals: [],
            },
          ],
        });
      }
      if (path.startsWith('/api/v1/finder/sessions/sess-running/stream')) {
        streamUrls.push(path);
        const stream = new ReadableStream<Uint8Array>({
          start(controller) {
            streamController = controller;
          },
        });
        return new Response(stream, { status: 200, headers: { 'Content-Type': 'text/event-stream' } });
      }
      if (path === '/api/v1/finder/sessions/sess-running/cancel' && method === 'POST') {
        cancelCalls.push(path);
        return jsonResponse({ cancelled: true });
      }
      return jsonResponse({});
    });
    vi.stubGlobal('fetch', fetcher);

    const { store } = createTestStore();
    store.activate();
    await flush();

    // 自动挂载到 ?after=3，恢复已落盘的 hints 和部分正文。
    expect(streamUrls).toEqual(['/api/v1/finder/sessions/sess-running/stream?after=3']);
    expect(store.sessionId.value).toBe('sess-running');
    expect(store.streaming.value).toBe(true);
    expect(store.messages.value[1].hints).toEqual(['正在 ModelScope 搜索…']);
    expect(store.messages.value[1].text).toBe('已搜索部分结果：');
    expect(localStorage.getItem(FINDER_SESSION_STORAGE_KEY)).toBe('sess-running');

    // 推送后续增量事件并推进 seq。
    streamController.enqueue(encoder.encode('id: 4\nevent: text_delta\ndata: {"delta":"推荐示例女声 A。"}\n\n'));
    await flush();
    expect(store.messages.value[1].text).toBe('已搜索部分结果：推荐示例女声 A。');
    expect(store.lastEventSeq.value).toBe(4);

    // 显式点击「停止」：调用后端 /cancel 并结束流。
    await store.stopStreaming();
    expect(cancelCalls).toEqual(['/api/v1/finder/sessions/sess-running/cancel']);
    expect(store.streaming.value).toBe(false);
    expect(store.messages.value[1].status).toBe('cancelled');
  });

  it('dispose 仅关闭本地流读取器，绝不向后端发送 /cancel', async () => {
    const cancelCalls: string[] = [];
    const fetcher = vi.fn(async (path: string, init: RequestInit = {}) => {
      if (path === '/api/v1/finder/config') {
        return jsonResponse({ enabled: true, llm_base_url: 'https://api.example.com/v1', llm_model: 'demo', api_key_configured: true, llm_ready: true, max_tool_steps: 0, enabled_sources: [], token_slots: {} });
      }
      if (path === '/api/v1/finder/staging') {
        return jsonResponse({ items: [], used_bytes: 0, max_bytes: 1024, download: null });
      }
      if (path === '/api/v1/finder/sessions') {
        return jsonResponse({ sessions: [], active_session_id: null });
      }
      if (path === '/api/v1/finder/chat' && init.method === 'POST') {
        const encoder = new TextEncoder();
        const stream = new ReadableStream<Uint8Array>({
          start(controller) {
            controller.enqueue(encoder.encode('id: 1\nevent: session\ndata: {"session_id":"sess-bg"}\n\n'));
          },
        });
        return new Response(stream, { status: 200, headers: { 'Content-Type': 'text/event-stream' } });
      }
      if (path.endsWith('/cancel')) {
        cancelCalls.push(path);
        return jsonResponse({ cancelled: true });
      }
      return jsonResponse({});
    });
    vi.stubGlobal('fetch', fetcher);

    const { store } = createTestStore();
    store.activate();
    await flush();
    void store.sendPrompt('找个动漫女声');
    await flush();
    expect(store.sessionId.value).toBe('sess-bg');
    expect(store.streaming.value).toBe(true);

    store.dispose();
    await flush();
    expect(cancelCalls).toHaveLength(0);
  });

  it('提案确认与拒绝传入 session_id，返回 continuation_started 时立即接流展示 AI 续写', async () => {
    const confirmBodies: unknown[] = [];
    const rejectBodies: unknown[] = [];
    const streamPaths: string[] = [];

    const fetcher = vi.fn(async (path: string, init: RequestInit = {}) => {
      const method = init.method ?? 'GET';
      if (path === '/api/v1/finder/config') {
        return jsonResponse({ enabled: true, llm_base_url: 'https://api.example.com/v1', llm_model: 'demo', api_key_configured: true, llm_ready: true, max_tool_steps: 0, enabled_sources: [], token_slots: {} });
      }
      if (path === '/api/v1/finder/staging') {
        return jsonResponse({ items: [], used_bytes: 0, max_bytes: 1024, download: null });
      }
      if (path === '/api/v1/finder/sessions') {
        return jsonResponse({
          active_session_id: 'sess-prop',
          sessions: [{ session_id: 'sess-prop', title: '提案测试', message_count: 1, running: false }],
        });
      }
      if (path === '/api/v1/finder/sessions/sess-prop') {
        return jsonResponse({
          session_id: 'sess-prop',
          title: '提案测试',
          running: false,
          messages: [
            {
              id: 'm1',
              role: 'assistant',
              text: '请确认清理或安装：',
              cards: [],
              proposals: [
                { proposal_id: 'p-del', action_type: 'delete_staging', summary: '删除旧权重', status: 'pending', items: [], item_ids: ['i-1'] },
                { proposal_id: 'p-rej', action_type: 'delete_staging', summary: '删除另一个权重', status: 'pending', items: [], item_ids: ['i-2'] },
              ],
            },
          ],
        });
      }
      if (path === '/api/v1/finder/proposals/p-del/confirm' && method === 'POST') {
        confirmBodies.push(JSON.parse(String(init.body)));
        return jsonResponse({
          proposal_id: 'p-del',
          status: 'confirmed',
          session_id: 'sess-prop',
          continuation_started: true,
          run_id: 'run-confirm-1',
        });
      }
      if (path === '/api/v1/finder/proposals/p-rej/reject' && method === 'POST') {
        rejectBodies.push(JSON.parse(String(init.body)));
        return jsonResponse({
          proposal_id: 'p-rej',
          status: 'rejected',
          session_id: 'sess-prop',
          continuation_started: true,
          run_id: 'run-reject-1',
        });
      }
      if (path === '/api/v1/finder/sessions/sess-prop/stream?after=0') {
        streamPaths.push(path);
        const msg = streamPaths.length === 1 ? '已清理 1 份原始权重，释放 48 MB。' : '好的，已保留该权重，暂不做删除。';
        return sseResponse([
          `id: 1\nevent: text_delta\ndata: {"delta":"${msg}"}\n\n`,
          'id: 2\nevent: done\ndata: {"session_id":"sess-prop"}\n\n',
        ]);
      }
      return jsonResponse({});
    });
    vi.stubGlobal('fetch', fetcher);

    const { store } = createTestStore();
    store.activate();
    await flush();

    const [pDel, pRej] = store.messages.value[0].proposals;
    await store.confirmProposal(pDel);
    await flush();
    expect(confirmBodies[0]).toMatchObject({ session_id: 'sess-prop' });
    expect(pDel.status).toBe('confirmed');
    expect(store.messages.value.at(-1)?.text).toContain('已清理 1 份原始权重');

    await store.rejectProposal(pRej);
    await flush();
    expect(rejectBodies[0]).toMatchObject({ session_id: 'sess-prop' });
    expect(pRej.status).toBe('rejected');
    expect(store.messages.value.at(-1)?.text).toContain('已保留该权重');
    expect(streamPaths).toHaveLength(2);
  });

  it('下载轮询遇瞬时 503/断网按指数退避重试，并在 handoff_started 后自动接流', async () => {
    let pollAttempt = 0;
    const streamPaths: string[] = [];

    const fetcher = vi.fn(async (path: string, init: RequestInit = {}) => {
      if (path === '/api/v1/finder/config') {
        return jsonResponse({ enabled: true, llm_base_url: 'https://api.example.com/v1', llm_model: 'demo', api_key_configured: true, llm_ready: true, max_tool_steps: 0, enabled_sources: [], token_slots: {} });
      }
      if (path === '/api/v1/finder/sessions') {
        return jsonResponse({ sessions: [], active_session_id: null });
      }
      if (path === '/api/v1/finder/staging') {
        pollAttempt += 1;
        if (pollAttempt === 1) {
          return jsonResponse({
            items: [],
            used_bytes: 0,
            max_bytes: 1024 * 1024,
            download: { active: true, download_id: 'dl-r', candidate_id: 'cand-r', title: '测试女声', downloaded_bytes: 100, total_bytes: 200, percent: 50, stage: 'downloading', session_id: 'sess-dl' },
          });
        }
        if (pollAttempt === 2) {
          return errorResponse('BadGateway', 'temporary upstream error', 502);
        }
        if (pollAttempt === 3) {
          throw new TypeError('transient network blip');
        }
        return jsonResponse({
          items: [],
          used_bytes: 200,
          max_bytes: 1024 * 1024,
          download: {
            active: false,
            download_id: 'dl-r',
            candidate_id: 'cand-r',
            title: '测试女声',
            downloaded_bytes: 200,
            total_bytes: 200,
            percent: 100,
            stage: 'downloaded',
            session_id: 'sess-dl',
            handoff_started: true,
            handoff_run_id: 'run-handoff-1',
          },
        });
      }
      if (path === '/api/v1/finder/sessions/sess-dl/stream?after=0') {
        streamPaths.push(path);
        return sseResponse([
          'id: 1\nevent: text_delta\ndata: {"delta":"下载完成，已核验兼容并整理入库。"}\n\n',
          'id: 2\nevent: done\ndata: {"session_id":"sess-dl"}\n\n',
        ]);
      }
      if (path === '/api/v1/finder/chat' && init.method === 'POST') {
        throw new Error('不应重复由前端发 POST /chat 续写');
      }
      return jsonResponse({});
    });
    vi.stubGlobal('fetch', fetcher);

    const { store } = createTestStore();
    store.activate();
    await flush();
    expect(pollAttempt).toBe(1);
    expect(store.activeDownload.value?.percent).toBe(50);

    // 第 2 次轮询（+1200 ms）遇 502 -> 不停止轮询，按 1200 ms 退避重试。
    await vi.advanceTimersByTimeAsync(1200);
    await flush();
    expect(pollAttempt).toBe(2);
    expect(store.activeDownload.value).not.toBeNull();

    // 第 3 次轮询（+1200 ms）遇网络闪断 -> 退避到 2400 ms 继续重试。
    await vi.advanceTimersByTimeAsync(1200);
    await flush();
    expect(pollAttempt).toBe(3);

    // 第 4 次轮询（+2400 ms）成功收到 handoff_started -> 自动挂载续写流！
    await vi.advanceTimersByTimeAsync(2400);
    await flush();
    expect(pollAttempt).toBeGreaterThanOrEqual(4);
    expect(streamPaths).toEqual(['/api/v1/finder/sessions/sess-dl/stream?after=0']);
    expect(store.messages.value.at(-1)?.text).toContain('下载完成，已核验兼容并整理入库');
  });

  it('错误分类覆盖鉴权、额度、超时、社区不可达、不兼容权重、配额与显存降档', () => {
    expect(sanitizeFinderError('401 Unauthorized invalid api_key')).toContain('鉴权失败');
    expect(sanitizeFinderError('insufficient_quota: exceeded current quota')).toContain('额度不足');
    expect(sanitizeFinderError('LLM completion timed out after 30s')).toContain('大模型响应超时');
    expect(sanitizeFinderError('429 rate limit exceeded on openai completion')).toContain('大模型接口请求过于频繁');
    expect(sanitizeFinderError('429 too many requests from github')).toContain('公开社区访问较频繁');
    expect(sanitizeFinderError('hf-mirror.com connect timed out', 'SourceUnavailable')).toContain('公开社区当前无法连通');
    expect(sanitizeFinderError('connect /run/mozart/finder.sock refused', 'UpstreamUnavailable')).toContain('暂时无法连接检索服务');
    expect(sanitizeFinderError('unsupported RVC version v1')).toContain('RVC v2');
    expect(sanitizeFinderError('staging quota max_staging_bytes exceeded')).toContain('权重库空间已接近上限');
    expect(sanitizeFinderError('resource_or_timeout: out of memory killed')).toContain('轻量档位');
    expect(sanitizeFinderHint('calling ws_update_meta for avatar')).toBe('正在更新音色资料与预览图…');
  });

  it('最大检索步数支持 0=不限制 并拦截越界或非整数值', async () => {
    const savedBodies: Record<string, unknown>[] = [];
    const fetcher = vi.fn(async (path: string, init: RequestInit = {}) => {
      if (path === '/api/v1/finder/config' && init.method === 'PUT') {
        const body = JSON.parse(String(init.body)) as Record<string, unknown>;
        savedBodies.push(body);
        return jsonResponse({
          enabled: true,
          llm_base_url: String(body.llm_base_url ?? ''),
          llm_model: String(body.llm_model ?? ''),
          api_key_configured: true,
          llm_ready: true,
          max_tool_steps: Number(body.max_tool_steps ?? 0),
          enabled_sources: (body.enabled_sources as string[]) ?? [],
          token_slots: {},
        });
      }
      return jsonResponse({});
    });
    vi.stubGlobal('fetch', fetcher);

    const { store } = createTestStore();
    store.settingsBaseUrl.value = 'https://api.example.com/v1';
    store.settingsModel.value = 'demo';
    store.settingsMaxToolSteps.value = 250;
    await store.saveSettings();
    expect(store.overlayError.value).toContain('0～200');
    expect(savedBodies).toHaveLength(0);

    store.settingsMaxToolSteps.value = 0;
    await store.saveSettings();
    expect(store.overlayError.value).toBe('');
    expect(savedBodies[0]).toMatchObject({ max_tool_steps: 0 });
  });

  it('下载后自动整理进行中与失败态暴露 curatingDownload/failedHandoffDownload 并支持一键重试', async () => {
    const chatBodies: Array<Record<string, unknown>> = [];
    let phase: 'curating' | 'failed' | 'completed' = 'curating';

    const fetcher = vi.fn(async (path: string, init: RequestInit = {}) => {
      if (path === '/api/v1/finder/config') {
        return jsonResponse({ enabled: true, llm_base_url: 'https://api.example.com/v1', llm_model: 'demo', api_key_configured: true, llm_ready: true, max_tool_steps: 0, enabled_sources: [], token_slots: {} });
      }
      if (path === '/api/v1/finder/sessions') {
        return jsonResponse({ sessions: [], active_session_id: null });
      }
      if (path === '/api/v1/finder/staging') {
        return jsonResponse({
          items: phase === 'completed'
            ? [{ item_id: 'stg-fixed', display_name: '测试声线', total_bytes: 2048, preflight: 'ok', preflight_ok: true, installed: false }]
            : [],
          used_bytes: 2048,
          max_bytes: 1024 * 1024,
          download: {
            active: false,
            download_id: 'dl-h',
            candidate_id: 'cand-h',
            item_id: phase === 'completed' ? 'stg-fixed' : null,
            title: '测试声线',
            downloaded_bytes: 2048,
            total_bytes: 2048,
            percent: 100,
            stage: 'downloaded',
            downloaded_files: ['downloads/cand-h/voice.pth'],
            handoff_started: true,
            handoff_run_id: 'run-h',
            handoff_status: phase === 'curating' ? 'running' : phase,
            handoff_error: phase === 'failed' ? 'LLM completion timed out' : null,
          },
        });
      }
      if (path === '/api/v1/finder/chat' && init.method === 'POST') {
        chatBodies.push(JSON.parse(String(init.body ?? '{}')) as Record<string, unknown>);
        phase = 'completed';
        return sseResponse([
          'id: 1\nevent: session\ndata: {"session_id":"sess-retry"}\n\n',
          'id: 2\nevent: text_delta\ndata: {"delta":"已重新检查并整理入库。"}\n\n',
          'id: 3\nevent: done\ndata: {"session_id":"sess-retry"}\n\n',
        ]);
      }
      return jsonResponse({});
    });
    vi.stubGlobal('fetch', fetcher);

    const { store } = createTestStore();
    store.activate();
    await flush();
    expect(store.isCuratingHandoff.value).toBe(true);
    expect(store.isConversing.value).toBe(true);
    expect(store.curatingDownload.value?.title).toBe('测试声线');
    expect(store.failedHandoffDownload.value).toBeNull();

    phase = 'failed';
    await store.refreshStaging(false);
    expect(store.isCuratingHandoff.value).toBe(false);
    expect(store.isConversing.value).toBe(false);
    expect(store.failedHandoffDownload.value?.title).toBe('测试声线');
    expect(store.failedHandoffErrorText.value).toContain('大模型响应超时');

    await store.retryFailedHandoff();
    await flush();
    expect(chatBodies).toHaveLength(1);
    expect(String(chatBodies[0].message)).toContain('测试声线');
    expect(String(chatBodies[0].message)).toContain('downloads/cand-h/voice.pth');
    expect(store.failedHandoffDownload.value).toBeNull();
  });
});
