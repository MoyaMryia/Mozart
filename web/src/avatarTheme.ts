export interface HslColor {
  h: number;
  s: number;
  l: number;
}

export type ThemeMode = 'light' | 'dark';

export const AVATAR_THEME_TOKEN_KEYS = [
  '--bg',
  '--state-ok',
  '--ok-bg',
  '--ok-text',
  '--progress-track',
  '--card-top',
  '--card-bottom',
  '--card-mobile-bottom',
  '--snackbar-action',
  '--snackbar-bar',
  '--voice-mist-a',
  '--voice-mist-b',
  '--voice-mist-c',
  '--finder-glow-a',
  '--finder-glow-b',
  '--finder-glass-border',
  '--finder-glass-hover-border',
  '--finder-shimmer-base',
  '--finder-shimmer-highlight',
  '--finder-cta-from',
  '--finder-cta-mid',
  '--finder-cta-to',
  '--finder-cta-shadow',
  '--finder-mist-a',
  '--finder-mist-b',
  '--finder-mist-c',
  '--finder-mist-d',
] as const;

const HUE_BIN_COUNT = 36;
const SAMPLE_SIZE = 32;

const LIGHT_SURFACE_RGB: readonly [number, number, number] = [1, 1, 1];
const DARK_PANEL_RGB: readonly [number, number, number] = [22 / 255, 28 / 255, 23 / 255];
const LIGHT_SNACKBAR_BG_RGB: readonly [number, number, number] = [26 / 255, 36 / 255, 32 / 255];
const DARK_SNACKBAR_BG_RGB: readonly [number, number, number] = [230 / 255, 239 / 255, 234 / 255];
const DARK_CTA_TEXT_RGB: readonly [number, number, number] = [4 / 255, 26 / 255, 18 / 255];

const avatarHslCache = new Map<string, HslColor | null>();
const avatarInFlight = new Map<string, Promise<HslColor | null>>();

function clamp(value: number, min: number, max: number): number {
  if (!Number.isFinite(value)) return min;
  return Math.min(max, Math.max(min, value));
}

function normalizeHue(hue: number): number {
  if (!Number.isFinite(hue)) return 0;
  return ((hue % 360) + 360) % 360;
}

function rgbToHsl(r: number, g: number, b: number): HslColor {
  const rn = r / 255;
  const gn = g / 255;
  const bn = b / 255;
  const max = Math.max(rn, gn, bn);
  const min = Math.min(rn, gn, bn);
  const l = (max + min) / 2;
  const delta = max - min;

  if (delta === 0) {
    return { h: 0, s: 0, l };
  }

  const s = l > 0.5 ? delta / (2 - max - min) : delta / (max + min);
  let hueSector: number;
  if (max === rn) {
    hueSector = (gn - bn) / delta + (gn < bn ? 6 : 0);
  } else if (max === gn) {
    hueSector = (bn - rn) / delta + 2;
  } else {
    hueSector = (rn - gn) / delta + 4;
  }
  return { h: normalizeHue(hueSector * 60), s, l };
}

function hslToSrgb(h: number, sPct: number, lPct: number): [number, number, number] {
  const s = clamp(sPct, 0, 100) / 100;
  const l = clamp(lPct, 0, 100) / 100;
  const hue = normalizeHue(h);
  const c = (1 - Math.abs(2 * l - 1)) * s;
  const x = c * (1 - Math.abs(((hue / 60) % 2) - 1));
  const m = l - c / 2;

  let r = 0;
  let g = 0;
  let b = 0;
  if (hue < 60) [r, g, b] = [c, x, 0];
  else if (hue < 120) [r, g, b] = [x, c, 0];
  else if (hue < 180) [r, g, b] = [0, c, x];
  else if (hue < 240) [r, g, b] = [0, x, c];
  else if (hue < 300) [r, g, b] = [x, 0, c];
  else [r, g, b] = [c, 0, x];

  return [r + m, g + m, b + m];
}

function linearizeChannel(channel: number): number {
  return channel <= 0.03928 ? channel / 12.92 : ((channel + 0.055) / 1.055) ** 2.4;
}

function relativeLuminance([r, g, b]: readonly [number, number, number]): number {
  return 0.2126 * linearizeChannel(r) + 0.7152 * linearizeChannel(g) + 0.0722 * linearizeChannel(b);
}

function contrastRatio(lumA: number, lumB: number): number {
  const lighter = Math.max(lumA, lumB);
  const darker = Math.min(lumA, lumB);
  return (lighter + 0.05) / (darker + 0.05);
}

function compositeOver(
  fg: readonly [number, number, number],
  alpha: number,
  bg: readonly [number, number, number],
): [number, number, number] {
  const inv = 1 - alpha;
  return [
    fg[0] * alpha + bg[0] * inv,
    fg[1] * alpha + bg[1] * inv,
    fg[2] * alpha + bg[2] * inv,
  ];
}

function calibrateDarkOnLight(
  h: number,
  sPct: number,
  startL: number,
  minL: number,
  bgLum: number,
  minRatio: number,
): number {
  let l = startL;
  while (l > minL) {
    const lum = relativeLuminance(hslToSrgb(h, sPct, l));
    if (contrastRatio(lum, bgLum) >= minRatio) return l;
    l -= 1;
  }
  return minL;
}

function calibrateLightOnDark(
  h: number,
  sPct: number,
  startL: number,
  maxL: number,
  bgLum: number,
  minRatio: number,
): number {
  let l = startL;
  while (l < maxL) {
    const lum = relativeLuminance(hslToSrgb(h, sPct, l));
    if (contrastRatio(lum, bgLum) >= minRatio) return l;
    l += 1;
  }
  return maxL;
}

function hslCss(h: number, sPct: number, lPct: number): string {
  return `hsl(${h}, ${sPct}%, ${lPct}%)`;
}

function hslaCss(h: number, sPct: number, lPct: number, alpha: number): string {
  return `hsla(${h}, ${sPct}%, ${lPct}%, ${alpha})`;
}

/**
 * 从 RGBA 像素数组提取最具代表性的鲜活主色（H: 0..360, S/L: 0..1）。
 * 跳过透明、过暗、过亮和灰暗像素，并按 36 个色相桶加权聚合以压制单像素噪点。
 */
export function extractVibrantHslFromRgba(data: Uint8ClampedArray): HslColor | null {
  const weightSum = new Float64Array(HUE_BIN_COUNT);
  const hSum = new Float64Array(HUE_BIN_COUNT);
  const sSum = new Float64Array(HUE_BIN_COUNT);
  const lSum = new Float64Array(HUE_BIN_COUNT);

  for (let i = 0; i + 3 < data.length; i += 4) {
    if (data[i + 3] < 128) continue;
    const { h, s, l } = rgbToHsl(data[i], data[i + 1], data[i + 2]);
    if (l < 0.14 || l > 0.90 || s < 0.18) continue;
    const weight = s * s * (1 - Math.abs(l - 0.52) * 1.35);
    if (weight <= 0) continue;
    const bin = Math.floor(h / 10) % HUE_BIN_COUNT;
    weightSum[bin] += weight;
    hSum[bin] += h * weight;
    sSum[bin] += s * weight;
    lSum[bin] += l * weight;
  }

  let bestBin = -1;
  let bestWeight = 0;
  for (let i = 0; i < HUE_BIN_COUNT; i += 1) {
    if (weightSum[i] > bestWeight) {
      bestWeight = weightSum[i];
      bestBin = i;
    }
  }

  if (bestBin < 0 || bestWeight <= 0) return null;

  return {
    h: normalizeHue(hSum[bestBin] / bestWeight),
    s: clamp(sSum[bestBin] / bestWeight, 0, 1),
    l: clamp(lSum[bestBin] / bestWeight, 0, 1),
  };
}

/**
 * 基于角色头像主色派生整页亮/暗主题 CSS 变量表，保持告警与错误语义色不变，
 * 并通过相对亮度校准确保文本与按钮对比度满足 WCAG AA。
 */
export function buildAvatarThemeTokens(hsl: HslColor, mode: ThemeMode): Record<string, string> {
  const h = Math.round(normalizeHue(hsl.h)) % 360;
  const h2 = (h + 32) % 360;
  const h3 = (h + 332) % 360;
  const h4 = (h + 16) % 360;
  const sPct = Math.round(clamp(hsl.s, 0, 1) * 100);
  const lightSurfaceLum = relativeLuminance(LIGHT_SURFACE_RGB);
  const darkPanelLum = relativeLuminance(DARK_PANEL_RGB);

  if (mode === 'light') {
    const bgS = Math.min(sPct, 22);
    const accentS = clamp(Math.round(sPct * 0.92), 48, 78);
    const mistS = clamp(accentS, 56, 84);
    const mistS2 = clamp(accentS, 52, 80);
    const mistS3 = clamp(accentS, 50, 78);
    const okBgS = clamp(Math.min(sPct, 62), 34, 62);
    const okBgLum = relativeLuminance(hslToSrgb(h, okBgS, 95));
    const cardTopS = clamp(Math.min(sPct, 32), 16, 32);
    const cardBottomS = clamp(Math.min(sPct, 28), 14, 28);

    const okTextL = calibrateDarkOnLight(h, accentS, 32, 16, Math.min(lightSurfaceLum, okBgLum), 4.6);
    const stateOkL = calibrateDarkOnLight(h, accentS, 36, 22, lightSurfaceLum, 3.6);
    const stateOk = hslCss(h, accentS, stateOkL);

    const snackbarBgLum = relativeLuminance(LIGHT_SNACKBAR_BG_RGB);
    const snackActionS = clamp(accentS, 58, 82);
    const snackActionL = calibrateLightOnDark(h, snackActionS, 70, 86, snackbarBgLum, 4.6);

    const ctaFromL = calibrateDarkOnLight(h, accentS, 36, 20, lightSurfaceLum, 4.6);
    const ctaMidS = clamp(accentS - 4, 46, 76);
    const ctaMidL = calibrateDarkOnLight(h2, ctaMidS, 36, 20, lightSurfaceLum, 4.6);
    const ctaToL = Math.max(18, ctaFromL - 5);

    return {
      '--bg': hslCss(h, bgS, 97),
      '--state-ok': stateOk,
      '--ok-bg': hslCss(h, okBgS, 95),
      '--ok-text': hslCss(h, accentS, okTextL),
      '--progress-track': `color-mix(in srgb, ${stateOk} 18%, var(--subtle))`,
      '--card-top': hslCss(h, cardTopS, 87),
      '--card-bottom': hslCss(h, cardBottomS, 52),
      '--card-mobile-bottom': hslCss(h, cardBottomS, 66),
      '--snackbar-action': hslCss(h, snackActionS, snackActionL),
      '--snackbar-bar': hslCss(h, snackActionS, 54),
      '--voice-mist-a': hslaCss(h, mistS, 52, 0.14),
      '--voice-mist-b': hslaCss(h2, mistS2, 54, 0.08),
      '--voice-mist-c': hslaCss(h3, mistS3, 56, 0.06),
      '--finder-glow-a': hslaCss(h, mistS, 48, 0.22),
      '--finder-glow-b': hslaCss(h2, mistS2, 50, 0.15),
      '--finder-glass-border': hslaCss(h, accentS, stateOkL, 0.24),
      '--finder-glass-hover-border': hslaCss(h, accentS, stateOkL, 0.48),
      '--finder-shimmer-base': hslaCss(h, accentS, stateOkL, 0.08),
      '--finder-shimmer-highlight': hslaCss(h, mistS, 48, 0.24),
      '--finder-cta-from': hslCss(h, accentS, ctaFromL),
      '--finder-cta-mid': hslCss(h2, ctaMidS, ctaMidL),
      '--finder-cta-to': hslCss(h3, accentS, ctaToL),
      '--finder-cta-shadow': `0 4px 14px ${hslaCss(h, accentS, stateOkL, 0.28)}`,
      '--finder-mist-a': hslaCss(h, mistS, 48, 0.11),
      '--finder-mist-b': hslaCss(h2, mistS2, 50, 0.07),
      '--finder-mist-c': hslaCss(h3, clamp(accentS, 48, 76), 56, 0.05),
      '--finder-mist-d': hslaCss(h4, mistS2, 46, 0.06),
    };
  }

  const darkBgS = Math.min(sPct, 18);
  const darkAccentS = clamp(Math.round(sPct * 0.95), 58, 84);
  const darkMistS = clamp(darkAccentS, 60, 86);
  const darkMistS2 = clamp(darkAccentS, 56, 82);
  const darkMistS3 = clamp(darkAccentS, 54, 80);
  const okBgCompositedLum = relativeLuminance(
    compositeOver(hslToSrgb(h, darkAccentS, 62), 0.14, DARK_PANEL_RGB),
  );
  const okTextDarkL = calibrateLightOnDark(
    h,
    darkAccentS,
    68,
    86,
    Math.max(darkPanelLum, okBgCompositedLum),
    4.6,
  );
  const stateOkDarkL = calibrateLightOnDark(h, darkMistS, 62, 82, darkPanelLum, 4.6);
  const stateOkDark = hslCss(h, darkMistS, stateOkDarkL);

  const darkSnackbarBgLum = relativeLuminance(DARK_SNACKBAR_BG_RGB);
  const lightAccentS = clamp(Math.round(sPct * 0.92), 48, 78);
  const darkSnackActionL = calibrateDarkOnLight(h, lightAccentS, 32, 18, darkSnackbarBgLum, 4.6);
  const darkSnackBarL = calibrateDarkOnLight(h, lightAccentS, 38, 24, darkSnackbarBgLum, 3.6);

  const darkCtaTextLum = relativeLuminance(DARK_CTA_TEXT_RGB);
  const ctaDarkFromL = calibrateLightOnDark(h, darkAccentS, 46, 68, darkCtaTextLum, 4.6);
  const ctaDarkMidS = clamp(darkAccentS - 4, 52, 80);
  const ctaDarkMidL = calibrateLightOnDark(h2, ctaDarkMidS, 48, 70, darkCtaTextLum, 4.6);
  const ctaDarkToL = calibrateLightOnDark(h3, clamp(darkAccentS, 54, 82), 42, 64, darkCtaTextLum, 4.6);

  const cardTopS = clamp(Math.min(sPct, 26), 14, 26);
  const cardBottomS = clamp(Math.min(sPct, 24), 12, 24);

  return {
    '--bg': hslCss(h, darkBgS, 6),
    '--state-ok': stateOkDark,
    '--ok-bg': hslaCss(h, darkAccentS, 62, 0.14),
    '--ok-text': hslCss(h, darkAccentS, okTextDarkL),
    '--progress-track': `color-mix(in srgb, ${stateOkDark} 22%, var(--subtle))`,
    '--card-top': hslCss(h, cardTopS, 23),
    '--card-bottom': hslCss(h, cardBottomS, 5),
    '--card-mobile-bottom': hslCss(h, cardBottomS, 6),
    '--snackbar-action': hslCss(h, lightAccentS, darkSnackActionL),
    '--snackbar-bar': hslCss(h, lightAccentS, darkSnackBarL),
    '--voice-mist-a': hslaCss(h, darkMistS, 58, 0.20),
    '--voice-mist-b': hslaCss(h2, darkMistS2, 56, 0.11),
    '--voice-mist-c': hslaCss(h3, darkMistS3, 60, 0.08),
    '--finder-glow-a': hslaCss(h, darkMistS, 58, 0.24),
    '--finder-glow-b': hslaCss(h2, darkMistS2, 56, 0.16),
    '--finder-glass-border': hslaCss(h, darkMistS, 58, 0.24),
    '--finder-glass-hover-border': hslaCss(h, darkMistS, 58, 0.52),
    '--finder-shimmer-base': hslaCss(h, darkMistS, 58, 0.10),
    '--finder-shimmer-highlight': hslaCss(h, darkMistS, 58, 0.28),
    '--finder-cta-from': hslCss(h, darkAccentS, ctaDarkFromL),
    '--finder-cta-mid': hslCss(h2, ctaDarkMidS, ctaDarkMidL),
    '--finder-cta-to': hslCss(h3, clamp(darkAccentS, 54, 82), ctaDarkToL),
    '--finder-cta-shadow': `0 4px 18px ${hslaCss(h, darkMistS, 50, 0.28)}`,
    '--finder-mist-a': hslaCss(h, darkMistS, 58, 0.16),
    '--finder-mist-b': hslaCss(h2, darkMistS2, 58, 0.10),
    '--finder-mist-c': hslaCss(h3, darkMistS3, 62, 0.07),
    '--finder-mist-d': hslaCss(h4, darkMistS2, 56, 0.08),
  };
}

/**
 * 加载同源头像图片并在 32×32 离屏画布采样提取鲜活主色；按 URL 缓存结果。
 * 在无 Image / Canvas 2D 或图片加载失败的环境中静默回退为 null。
 */
export function extractAvatarVibrantHsl(url: string): Promise<HslColor | null> {
  if (!url || typeof document === 'undefined' || typeof Image === 'undefined') {
    return Promise.resolve(null);
  }
  if (avatarHslCache.has(url)) {
    return Promise.resolve(avatarHslCache.get(url) ?? null);
  }
  const existing = avatarInFlight.get(url);
  if (existing) return existing;

  const task = new Promise<HslColor | null>(resolve => {
    try {
      const img = new Image();
      img.decoding = 'async';
      img.onload = () => {
        try {
          const canvas = document.createElement('canvas');
          canvas.width = SAMPLE_SIZE;
          canvas.height = SAMPLE_SIZE;
          const ctx = canvas.getContext?.('2d', { willReadFrequently: true });
          if (!ctx) {
            resolve(null);
            return;
          }
          ctx.drawImage(img, 0, 0, SAMPLE_SIZE, SAMPLE_SIZE);
          const { data } = ctx.getImageData(0, 0, SAMPLE_SIZE, SAMPLE_SIZE);
          const hsl = extractVibrantHslFromRgba(data);
          avatarHslCache.set(url, hsl);
          resolve(hsl);
        } catch {
          resolve(null);
        }
      };
      img.onerror = () => {
        resolve(null);
      };
      img.src = url;
    } catch {
      resolve(null);
    }
  }).finally(() => {
    avatarInFlight.delete(url);
  });

  avatarInFlight.set(url, task);
  return task;
}

export function clearAvatarTheme(root: HTMLElement): void {
  for (const key of AVATAR_THEME_TOKEN_KEYS) {
    root.style.removeProperty(key);
  }
}

export function applyAvatarTheme(root: HTMLElement, hsl: HslColor | null, mode: ThemeMode): void {
  if (!hsl) {
    clearAvatarTheme(root);
    return;
  }
  const tokens = buildAvatarThemeTokens(hsl, mode);
  for (const [key, value] of Object.entries(tokens)) {
    root.style.setProperty(key, value);
  }
}

export function clearAvatarThemeCache(): void {
  avatarHslCache.clear();
  avatarInFlight.clear();
}
