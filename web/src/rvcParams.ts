export type RvcParamKey = 'pitch_shift' | 'index_rate' | 'protect' | 'rms_mix_rate';

export type PitchShortcut = -12 | 0 | 12;

export const PITCH_SHORTCUTS: readonly PitchShortcut[] = [-12, 0, 12];

export interface RvcParamField {
  key: RvcParamKey;
  label: string;
  min: number;
  max: number;
  step: number;
  shortcuts?: readonly number[];
  clampUi: (uiValue: number) => number;
  toUi: (backendValue: number) => number;
  toBackend: (uiValue: number) => number;
  toBackendString: (uiValue: number) => string;
  format: (uiValue: number) => string;
  ariaValueText: (uiValue: number) => string;
}

export function clamp(value: number, min: number, max: number): number {
  if (!Number.isFinite(value)) return min;
  return Math.min(max, Math.max(min, value));
}

function normalizeZero(value: number): number {
  return value === 0 ? 0 : value;
}

function formatPitch(uiValue: number): string {
  const normalized = normalizeZero(Math.round(clamp(Number.isFinite(uiValue) ? uiValue : 0, -12, 12)));
  return `${normalized > 0 ? '+' : ''}${normalized} 半音`;
}

function formatPercent(uiValue: number): string {
  const normalized = normalizeZero(Math.round(clamp(uiValue, 0, 100)));
  return `${normalized}%`;
}

export const RVC_PARAM_FIELDS: readonly RvcParamField[] = [
  {
    key: 'pitch_shift',
    label: '音高偏移',
    min: -12,
    max: 12,
    step: 1,
    shortcuts: PITCH_SHORTCUTS,
    clampUi(uiValue: number): number {
      return normalizeZero(Math.round(clamp(Number.isFinite(uiValue) ? uiValue : 0, -12, 12)));
    },
    toUi(backendValue: number): number {
      return normalizeZero(Math.round(clamp(Number.isFinite(backendValue) ? backendValue : 0, -12, 12)));
    },
    toBackend(uiValue: number): number {
      return this.clampUi(uiValue);
    },
    toBackendString(uiValue: number): string {
      return String(this.toBackend(uiValue));
    },
    format: formatPitch,
    ariaValueText: formatPitch,
  },
  {
    key: 'index_rate',
    label: '音色索引混合',
    min: 0,
    max: 100,
    step: 1,
    clampUi(uiValue: number): number {
      return normalizeZero(Math.round(clamp(uiValue, 0, 100)));
    },
    toUi(backendValue: number): number {
      return normalizeZero(Math.round(clamp(backendValue, 0, 1) * 100));
    },
    toBackend(uiValue: number): number {
      return normalizeZero(Number((clamp(uiValue, 0, 100) / 100).toFixed(2)));
    },
    toBackendString(uiValue: number): string {
      return String(this.toBackend(uiValue));
    },
    format: formatPercent,
    ariaValueText: formatPercent,
  },
  {
    key: 'protect',
    label: '清辅音保护',
    min: 0,
    max: 100,
    step: 1,
    clampUi(uiValue: number): number {
      return normalizeZero(Math.round(clamp(uiValue, 0, 100)));
    },
    toUi(backendValue: number): number {
      return normalizeZero(Math.round((1 - clamp(backendValue, 0, 0.5) / 0.5) * 100));
    },
    toBackend(uiValue: number): number {
      return normalizeZero(Number((0.5 * (1 - clamp(uiValue, 0, 100) / 100)).toFixed(3)));
    },
    toBackendString(uiValue: number): string {
      return String(this.toBackend(uiValue));
    },
    format: formatPercent,
    ariaValueText: formatPercent,
  },
  {
    key: 'rms_mix_rate',
    label: '原声响度跟随',
    min: 0,
    max: 100,
    step: 1,
    clampUi(uiValue: number): number {
      return normalizeZero(Math.round(clamp(uiValue, 0, 100)));
    },
    toUi(backendValue: number): number {
      return normalizeZero(Math.round((1 - clamp(backendValue, 0, 1)) * 100));
    },
    toBackend(uiValue: number): number {
      return normalizeZero(Number((1 - clamp(uiValue, 0, 100) / 100).toFixed(2)));
    },
    toBackendString(uiValue: number): string {
      return String(this.toBackend(uiValue));
    },
    format: formatPercent,
    ariaValueText: formatPercent,
  },
];

export const RVC_PARAM_MAP: Record<RvcParamKey, RvcParamField> = {
  pitch_shift: RVC_PARAM_FIELDS[0],
  index_rate: RVC_PARAM_FIELDS[1],
  protect: RVC_PARAM_FIELDS[2],
  rms_mix_rate: RVC_PARAM_FIELDS[3],
};

export function getRvcParamField(key: RvcParamKey): RvcParamField {
  return RVC_PARAM_MAP[key];
}

export function sliderPercent(field: RvcParamField, uiValue: number): number {
  const span = field.max - field.min;
  if (span <= 0) return 0;
  return clamp(((field.clampUi(uiValue) - field.min) / span) * 100, 0, 100);
}

/**
 * 将后端试音校准错误翻译为面向用户的清晰中文原因与操作建议，
 * 屏蔽英文错误码与帧数/dBFS/clip_ratio 等内部调试参数。
 */
export function formatCalibrateError(code: string, rawReason: string, resultUnknown = false): string {
  if (resultUnknown) {
    return '试音校准超时或连接中断，执行结果未知。请先刷新状态核对后再操作，不要重复点击。';
  }
  const msg = rawReason.trim();
  const lower = msg.toLowerCase();

  if (lower.includes('insufficient voiced speech')) {
    const secMatch = msg.match(/\/\s*([0-9]+(?:\.[0-9]+)?)\s*s/i);
    const detected = secMatch ? `（仅检测到约 ${Number(secMatch[1]).toFixed(1)} 秒）` : '';
    return `有效人声不足${detected}：请靠近麦克风，在 5 秒内连续自然说几句话或唱几句后重试。`;
  }
  if (lower.includes('silent or too quiet') || lower.includes('audio buffer is empty')) {
    return '几乎没有收到声音：麦克风音量过小或处于静音状态。请检查麦克风并适当调高增益后重试。';
  }
  if (lower.includes('clipping')) {
    return '收音出现爆音失真：麦克风输入音量过大。请稍微远离麦克风，或在「麦克风调校」里调低增益后重试。';
  }
  if (lower.includes('low snr')) {
    return '环境噪声偏大：背景噪音盖过了人声，无法准确评估。请靠近麦克风、开启降噪或在更安静的环境下重试。';
  }
  if (lower.includes('insufficient dry audio frames') || lower.includes('capture')) {
    return '未能收到完整的麦克风音频：采集超时，请检查麦克风设备是否正常工作后重试。';
  }
  if (lower.includes('sculptor.json missing') || lower.includes('sculptor.json 缺失')) {
    return '当前模型缺少目标音高配置（sculptor.json），暂不支持自动试音校准，请先手动调节参数。';
  }
  if (lower.includes('sculptor.json malformed') || lower.includes('sculptor.json')) {
    return '当前模型的音高配置（sculptor.json）格式有误，暂不支持自动试音校准，请先手动调节参数。';
  }
  if (code === 'NotLoaded' || lower.includes('no model loaded')) {
    return '尚未加载变声模型，请先选择一个模型后再开始试音校准。';
  }
  if (lower.includes('business services are stopped')) {
    return '音频服务当前已停止，请先启动服务后再进行试音校准。';
  }
  if (lower.includes('no synthesis engine')) {
    return '当前模型缺少可用的合成引擎，无法进行试音校准。';
  }
  if (code === 'Busy' || lower.includes('busy') || lower.includes('shutting down') || lower.includes('active')) {
    return '当前有其他音频任务或模式切换正在进行，请稍候完成后再试音校准。';
  }
  if (code === 'UpstreamUnavailable' || lower.includes('unavailable') || lower.includes('unreachable')) {
    return '音频服务暂时不可用，请确认服务已就绪后重试。';
  }
  if (lower.includes('not a multiple of') || lower.includes('non-finite') || lower.includes('outside')) {
    return '采集到的音频格式异常，请重新点击试音校准。';
  }
  if (code === 'InferenceFailed' || lower.includes('feature extraction failed') || lower.includes('calibration failed')) {
    return '试音分析过程发生异常，请稍后重试。';
  }
  return msg ? `试音校准未完成：${msg}` : '试音校准未能完成，请稍后重试。';
}
