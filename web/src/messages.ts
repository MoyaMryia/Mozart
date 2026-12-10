import type { ApiError } from './api';
import type { Service } from './contracts';
import { sanitizeImportError } from './models';

export const SERVICE_LABELS: Record<Service, string> = {
  enhance: '语音增强服务',
  pre: '音频前处理服务',
  rvc: '变声引擎',
  asr: '语音识别服务',
  tts: '语音合成服务',
  bridge: '翻译播报服务',
  llama: '翻译模型服务',
};

const REASON_REWRITES: ReadonlyArray<readonly [RegExp, string]> = [
  [/^daemon\s*未运行$/i, '后台控制服务未启动'],
  [/^网关超时$/i, '设备响应超时'],
];

/**
 * 将底层接口错误整理为面向用户的清晰中文提示：
 * 去除裸露的英文 ErrorCode 前缀，保留具体业务原因，并在结果未知时明确提示刷新核对。
 */
export function formatApiError(error: Pick<ApiError, 'message' | 'resultUnknown'>, options: { sanitizeImport?: boolean } = {}): string {
  const raw = options.sanitizeImport ? sanitizeImportError(error.message) : error.message;
  let detail = raw.trim();
  for (const [pattern, replacement] of REASON_REWRITES) {
    if (pattern.test(detail)) {
      detail = replacement;
      break;
    }
  }
  if (!detail) {
    detail = '操作未能完成，请稍后重试';
  }
  if (error.resultUnknown) {
    return `${detail}；执行结果未知，请先刷新核对，不要重复提交。`;
  }
  return detail;
}

export function serviceLabel(service: string): string {
  return service in SERVICE_LABELS ? SERVICE_LABELS[service as Service] : service;
}
