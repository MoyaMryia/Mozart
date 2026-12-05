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
