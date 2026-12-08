import { describe, expect, it } from 'vitest';
import {
  AVATAR_THEME_TOKEN_KEYS,
  applyAvatarTheme,
  buildAvatarThemeTokens,
  clearAvatarTheme,
  extractVibrantHslFromRgba,
  type ThemeMode,
} from '../src/avatarTheme';

function makeRgba(pixels: ReadonlyArray<readonly [number, number, number, number]>): Uint8ClampedArray {
  const out = new Uint8ClampedArray(pixels.length * 4);
  pixels.forEach(([r, g, b, a], index) => {
    out[index * 4] = r;
    out[index * 4 + 1] = g;
    out[index * 4 + 2] = b;
    out[index * 4 + 3] = a;
  });
  return out;
}

function parseHslLightness(value: string): number {
  const match = /hsl\(\s*\d+\s*,\s*\d+%\s*,\s*(\d+)%\s*\)/.exec(value);
  if (!match) throw new Error(`不是有效 hsl() 值：${value}`);
  return Number(match[1]);
}

describe('头像主色提取与动态主题派生', () => {
  it('跳过透明、黑白与灰暗像素并压制单像素噪点，稳定选中主导鲜活色相', () => {
    const pixels: Array<readonly [number, number, number, number]> = [];
    // 大面积背景：透明、纯白、纯黑、中性灰
    for (let i = 0; i < 30; i += 1) pixels.push([255, 255, 255, 255]);
    for (let i = 0; i < 30; i += 1) pixels.push([12, 12, 12, 255]);
    for (let i = 0; i < 30; i += 1) pixels.push([128, 128, 128, 255]);
    for (let i = 0; i < 20; i += 1) pixels.push([255, 0, 0, 50]); // alpha < 128
    // 1 像素红色噪点
    pixels.push([255, 32, 32, 255]);
    // 12 像素主导天蓝色（hue ≈ 205°）
    for (let i = 0; i < 12; i += 1) pixels.push([38, 166, 240, 255]);

    const extracted = extractVibrantHslFromRgba(makeRgba(pixels));
    expect(extracted).not.toBeNull();
    expect(extracted!.h).toBeGreaterThanOrEqual(195);
    expect(extracted!.h).toBeLessThanOrEqual(215);
    expect(extracted!.s).toBeGreaterThan(0.6);
  });

  it('纯灰阶、纯黑白或全透明图像回退为 null', () => {
    const monochrome = makeRgba([
      [0, 0, 0, 255],
      [255, 255, 255, 255],
      [120, 120, 120, 255],
      [210, 214, 212, 255],
      [255, 80, 160, 0],
    ]);
    expect(extractVibrantHslFromRgba(monochrome)).toBeNull();
    expect(extractVibrantHslFromRgba(new Uint8ClampedArray(0))).toBeNull();
  });

  it('亮/暗模式均输出完整 27 项令牌、保留语义告警色并满足亮暗亮度校准边界', () => {
    const sampleHues = [0, 55, 140, 200, 240, 315];
    for (const mode of ['light', 'dark'] as const satisfies readonly ThemeMode[]) {
      for (const h of sampleHues) {
        const tokens = buildAvatarThemeTokens({ h, s: 0.85, l: 0.54 }, mode);
        expect(Object.keys(tokens).sort()).toEqual([...AVATAR_THEME_TOKEN_KEYS].sort());
        expect('--state-err' in tokens).toBe(false);
        expect('--state-warn' in tokens).toBe(false);

        const okTextL = parseHslLightness(tokens['--ok-text']);
        const bgL = parseHslLightness(tokens['--bg']);
        if (mode === 'light') {
          expect(okTextL).toBeLessThanOrEqual(32);
          expect(bgL).toBeGreaterThanOrEqual(96);
          expect(tokens['--voice-mist-a']).toContain(', 0.14)');
          expect(tokens['--finder-mist-a']).toContain(', 0.11)');
        } else {
          expect(okTextL).toBeGreaterThanOrEqual(68);
          expect(bgL).toBeLessThanOrEqual(7);
          expect(tokens['--voice-mist-a']).toContain(', 0.2)');
          expect(tokens['--finder-mist-a']).toContain(', 0.16)');
        }
      }
    }
  });

  it('applyAvatarTheme 与 clearAvatarTheme 完整写入并干净卸载全部托管 CSS 变量', () => {
    const el = document.createElement('div');
    applyAvatarTheme(el, { h: 280, s: 0.72, l: 0.55 }, 'dark');
    for (const key of AVATAR_THEME_TOKEN_KEYS) {
      expect(el.style.getPropertyValue(key)).not.toBe('');
    }

    applyAvatarTheme(el, null, 'dark');
    for (const key of AVATAR_THEME_TOKEN_KEYS) {
      expect(el.style.getPropertyValue(key)).toBe('');
    }

    applyAvatarTheme(el, { h: 15, s: 0.8, l: 0.5 }, 'light');
    expect(el.style.getPropertyValue('--bg')).not.toBe('');
    clearAvatarTheme(el);
    for (const key of AVATAR_THEME_TOKEN_KEYS) {
      expect(el.style.getPropertyValue(key)).toBe('');
    }
  });
});
