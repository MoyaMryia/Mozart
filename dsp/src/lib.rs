//! mozart-dsp：48 kHz 单声道主干增强 + 16 kHz 契约帧打包（SPEC-02）。
//! pre 实时链路与 daemon 离线文件降噪共用本 crate，不做两套实现。
//! 阶段顺序沿用旧 dsp.c `mozart_dsp_enhance`（L104-121）：FL 取单声道（采集侧
//! 已完成）→ 80 Hz 高通 → WOLA 谱降噪 → gate/AGC/limiter → 主干。
//! 禁用降噪时整级跳过：不走旧实现的旁路 WOLA 重建，无切换收敛
//! 期，无发射延迟，置信度恒 0（SPEC-02 已确认差异）。
//!
//! 帧对齐：WOLA 输出与输入索引对齐但发射滞后 64 样本（首块只出 896）。为保持
//! 20 ms 帧节拍，首块缺口补零——语义同旧 dsp.c `mozart_dsp_process` 的
//! wrapper（L219-223）：不足 960 补零打包、跨帧不丢样本。960 样本定块下发射
//! 数恒 ≤ 960（896/960/960…），不会出现旧注释里 period 分块时代的溢出滚动。
//! 整形级作用于发射样本（旧 enhance：stages 在 NS 发射之后、wrapper 补零之前）。
//!
//! 打包（旧 `mozart_dsp_pack_frame` L150-201）：主干 960 帧 → 3:1 FIR → 320，
//! meta 时间轴与主干帧同窗（Task 3 已对齐发射滞后），FIR 历史跨帧连续。
//!
//! 全部缓冲为定长数组：构造后零分配，`process_frame`/`pack_frame`
//! 可在实时线程逐帧调用。

mod decimator;
mod fft;
#[cfg(test)]
mod golden;
mod highpass;
mod noise_suppressor;
mod stages;
mod vad;

use decimator::Decimator;
use highpass::Highpass80;
use mozart_core::{FrameMeta, InputFrame, RawFrame, INPUT_SAMPLES};
use noise_suppressor::NoiseSuppressor;
use stages::{Agc, Gate, Limiter};
use vad::Vad;

/// 主干帧长：48 kHz × 20 ms = 960，唯一定义点在 core。
use mozart_core::RAW_SAMPLES;

/// RMS → 0..255 能量字节（旧 dsp.c `energy_to_db`：-100..0 dB → 0..255，截断）。
fn energy_to_db(rms: f32) -> u8 {
    let db = 20.0 * (rms + 1e-12).log10();
    let v = (db + 100.0) * 2.55;
    v.clamp(0.0, 255.0) as u8
}

fn rms(samples: &[f32]) -> f32 {
    let power: f32 = samples.iter().map(|&sample| sample * sample).sum();
    (power / samples.len() as f32).sqrt()
}

/// 最小可闻门限（-60 dB RMS，单一来源供 `audible()` 与 `InputFrameAnalyzer` 共用）。
const AUDIBLE_FLOOR_RMS: f32 = 1e-3;
/// 自适应底噪信噪比门限（+3.5 dB）。
const NOISE_SNR_RATIO: f32 = 1.5;
/// 自适应底噪上漂上限（-36.5 dB），允许高本底稳态噪声在冷启动与长稳态后收敛。
const NOISE_FLOOR_MAX: f32 = 0.015;
/// 低电平稳态平台上限（-46 dB），低于此值不与 0.006..0.012 轻声语音重叠，可快速收敛。
const LOW_NOISE_PLATEAU_MAX: f32 = 0.005;
/// 底噪下行跟踪步长（信号低于当前底噪时快速收敛）。
const NOISE_ALPHA_DOWN: f32 = 0.15;
/// 底噪在门限内安静帧的缓步跟踪系数。
const NOISE_ALPHA_UP_QUIET: f32 = 0.02;
/// 稳态平台确认后的上漂步长。
const NOISE_ALPHA_UP_DRIFT: f32 = 0.05;
/// 稳态平台判定容差带（相对参考中心的上下限倍率，容纳白噪声帧间涨落）。
const PLATEAU_BAND_LOW: f32 = 0.75;
const PLATEAU_BAND_HIGH: f32 = 1.35;
const PLATEAU_REF_ALPHA: f32 = 0.05;
/// 低电平噪声（<= 0.005）稳态保持帧数（0.5 s）。
const PLATEAU_HOLD_LOW: u32 = 25;
/// 轻声区（0.005..0.015）稳态保持帧数（3.5 s），保护 4 s 连续轻声不被底噪拖熄，同时收敛长时稳态噪。
const PLATEAU_HOLD_HIGH: u32 = 175;

fn audible(rms: f32) -> bool {
    rms > AUDIBLE_FLOOR_RMS
}

/// 统一驱动状态滞回 VAD：有谱置信度时走门限候选，无光谱置信度时退回纯能量活动检测且 `conf` 写 0。
fn resolve_vad(vad: &mut Vad, conf: Option<f32>, is_audible: bool) -> (u8, u8, u8) {
    match conf {
        Some(conf) => {
            let (vad_flag, segment_id) = vad.update(conf, is_audible);
            let conf_byte = (conf * 255.0 + 0.5) as u8;
            (vad_flag, conf_byte, segment_id)
        }
        None => {
            let (vad_flag, segment_id) = vad.update_activity(is_audible);
            (vad_flag, 0, segment_id)
        }
    }
}

/// 契约帧分析器：增强与旁路共用能量型 VAD，时间轴原样保留。
pub struct InputFrameAnalyzer {
    vad: Vad,
    noise_rms: f32,
    steady_ref: f32,
    steady_frames: u32,
}

impl Default for InputFrameAnalyzer {
    fn default() -> Self {
        Self {
            vad: Vad::new(),
            noise_rms: 0.0,
            steady_ref: 0.0,
            steady_frames: 0,
        }
    }
}

impl InputFrameAnalyzer {
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    pub fn analyze(&mut self, frame: &mut InputFrame) {
        let pcm = frame.pcm;
        let frame_rms = rms(&pcm);
        // 先基于上一帧底噪判定当前帧是否活跃，再更新自适应底噪，确保首帧高响度语音直接点亮 vad_flag。
        let threshold = (self.noise_rms * NOISE_SNR_RATIO).max(AUDIBLE_FLOOR_RMS);
        let active = frame_rms > threshold;
        if self.noise_rms == 0.0 {
            self.noise_rms = if frame_rms <= NOISE_FLOOR_MAX {
                frame_rms
            } else {
                AUDIBLE_FLOOR_RMS
            };
        } else if !active {
            self.steady_ref = 0.0;
            self.steady_frames = 0;
            if frame_rms < self.noise_rms {
                self.noise_rms += NOISE_ALPHA_DOWN * (frame_rms - self.noise_rms);
            } else {
                self.noise_rms +=
                    NOISE_ALPHA_UP_QUIET * (frame_rms.min(NOISE_FLOOR_MAX) - self.noise_rms);
            }
        } else if frame_rms <= NOISE_FLOOR_MAX {
            let in_band = self.steady_ref > 0.0
                && frame_rms >= self.steady_ref * PLATEAU_BAND_LOW
                && frame_rms <= self.steady_ref * PLATEAU_BAND_HIGH;
            if in_band {
                self.steady_frames = self.steady_frames.saturating_add(1);
                self.steady_ref += PLATEAU_REF_ALPHA * (frame_rms - self.steady_ref);
            } else {
                self.steady_ref = frame_rms;
                self.steady_frames = 1;
            }
            let hold = if frame_rms <= LOW_NOISE_PLATEAU_MAX {
                PLATEAU_HOLD_LOW
            } else {
                PLATEAU_HOLD_HIGH
            };
            if self.steady_frames >= hold {
                self.noise_rms += NOISE_ALPHA_UP_DRIFT * (frame_rms - self.noise_rms);
            }
        } else {
            self.steady_ref = 0.0;
            self.steady_frames = 0;
        }
        let (vad_flag, conf, segment_id) = resolve_vad(&mut self.vad, None, active);
        frame.meta.energy_db = energy_to_db(frame_rms);
        frame.meta.vad_flag = vad_flag;
        frame.meta.segment_id = segment_id;
        frame.meta.conf = conf;
    }
}

/// 48 kHz WOLA 谱降噪器包装：与主干其余级解耦，供上层按需热插拔调用。
pub struct WolaDenoiser(NoiseSuppressor);

impl Default for WolaDenoiser {
    fn default() -> Self {
        Self::new()
    }
}

impl WolaDenoiser {
    pub fn new() -> Self {
        Self(NoiseSuppressor::new())
    }

    pub fn reset(&mut self) {
        self.0.reset();
    }

    pub fn process(
        &mut self,
        input: &[f32; RAW_SAMPLES],
        out: &mut [f32; RAW_SAMPLES],
    ) -> (usize, Option<f32>) {
        let written = self.0.push(input, out);
        (written, Some(self.0.speech_confidence() as f32))
    }
}

/// 不绑定具体降噪实现的 48 kHz 主干与 16 kHz 打包管线：
/// 80 Hz 高通 → `post_hp`（AEC）→ 可插拔 48 kHz 降噪回调 → gate/AGC/limiter → 3:1 降采样与 VAD。
pub struct TrunkProcessor {
    hp: Highpass80,
    gate: Gate,
    agc: Agc,
    limiter: Limiter,
    ns_out: [f32; RAW_SAMPLES],
    decimator: Decimator,
    vad: Vad,
    frame_idx: u32,
    dec: [f32; INPUT_SAMPLES],
}

impl TrunkProcessor {
    pub fn new(gate: bool, agc: bool, limiter: bool) -> Self {
        Self {
            hp: Highpass80::new(),
            gate: Gate::new(gate),
            agc: Agc::new(agc),
            limiter: Limiter::new(limiter),
            ns_out: [0.0; RAW_SAMPLES],
            decimator: Decimator::new(),
            vad: Vad::new(),
            frame_idx: 0,
            dec: [0.0; INPUT_SAMPLES],
        }
    }

    pub fn set_shaping(&mut self, gate: bool, agc: bool, limiter: bool) {
        self.gate.set_enabled(gate);
        self.agc.set_enabled(agc);
        self.limiter.set_enabled(limiter);
    }

    /// 就地处理一帧主干（960 样本），由调用方注入可选的 48 kHz 降噪级。
    pub fn process_frame<F, D>(
        &mut self,
        frame: &mut RawFrame,
        mut post_hp: F,
        mut denoise_stage: D,
    ) -> Option<f32>
    where
        F: FnMut(&mut [f32; RAW_SAMPLES]),
        D: FnMut(&[f32; RAW_SAMPLES], &mut [f32; RAW_SAMPLES]) -> (usize, Option<f32>),
    {
        // packed 字段按值整块搬出，不取引用（同 playback.rs 的约定）。
        let mut pcm = frame.pcm;
        self.hp.process(&mut pcm);
        post_hp(&mut pcm);
        let (written, conf) = denoise_stage(&pcm, &mut self.ns_out);
        // 整形级作用于发射样本；禁用级逐位恒等跳过（stages.rs 约定）。
        self.gate.process(&mut self.ns_out[..written]);
        self.agc.process(&mut self.ns_out[..written]);
        self.limiter.process(&mut self.ns_out[..written]);
        // 发射滞后首块缺口补零，保持节拍与输出索引对齐（见模块说明）。
        // written ≤ 960 由定块发射计数保证；越界即 panic，不静默截断。
        self.ns_out[written..].fill(0.0);
        frame.pcm = self.ns_out;
        conf
    }

    /// 打包 16 kHz 契约帧（旧 `mozart_dsp_pack_frame` 等价）。
    /// `conf` 为 `Some` 时驱动谱置信度 VAD，为 `None`（未跑 48 kHz 谱降噪或已关闭）时
    /// 退回主干可闻度能量 VAD 并保持 `meta.conf = 0`。
    pub fn pack_frame(&mut self, trunk: &RawFrame, conf: Option<f32>) -> InputFrame {
        // packed 字段按值整块搬出，不取引用。
        let meta = trunk.meta;
        let trunk_pcm = trunk.pcm;
        self.decimator.process(&trunk_pcm, &mut self.dec);
        for sample in self.dec.iter_mut() {
            *sample = sample.clamp(
                -mozart_core::INPUT_PCM_ABS_MAX,
                mozart_core::INPUT_PCM_ABS_MAX,
            );
        }

        // 能量取降采样并钳位后的契约帧（旧 dsp.c L162-165）。
        let energy_db = energy_to_db(rms(&self.dec));
        // 电平门限：主干 RMS > -60 dB 才可闻（旧 dsp.c L170-174）。
        let is_audible = audible(rms(&trunk_pcm));
        let (vad_flag, conf_byte, segment_id) = resolve_vad(&mut self.vad, conf, is_audible);
        self.frame_idx = self.frame_idx.wrapping_add(1);
        InputFrame {
            meta: FrameMeta {
                pts_ns: meta.pts_ns,
                frame_idx: self.frame_idx,
                vad_flag,
                energy_db,
                conf: conf_byte,
                segment_id,
            },
            pcm: self.dec,
        }
    }
}

/// WOLA + 主干管线便捷门面：供文件离线降噪与黄金对拍复用。
pub struct Dsp {
    denoise: bool,
    wola: WolaDenoiser,
    pipeline: TrunkProcessor,
}

impl Dsp {
    /// 级开关沿用旧 `mozart_dsp_config_t`；整形级默认关（旧 main.c L411）。
    pub fn new(denoise: bool, gate: bool, agc: bool, limiter: bool) -> Self {
        Self {
            denoise,
            wola: WolaDenoiser::new(),
            pipeline: TrunkProcessor::new(gate, agc, limiter),
        }
    }

    /// 运行时级开关（SPEC-02 SetDsp）。gate/agc/limiter 直接切换；
    /// denoise 重新启用时重置 WOLA 流式状态，禁用整级跳过。
    pub fn set_switches(&mut self, denoise: bool, gate: bool, agc: bool, limiter: bool) {
        if denoise && !self.denoise {
            self.wola.reset();
        }
        self.denoise = denoise;
        self.pipeline.set_shaping(gate, agc, limiter);
    }

    /// 采集源热切换时重置 WOLA 降噪状态；禁用时无操作。
    pub fn reset_denoise(&mut self) {
        if self.denoise {
            self.wola.reset();
        }
    }

    /// 就地处理一帧主干（960 样本），启用降噪时返回 `Some(conf)`，禁用时返回 `None`。
    pub fn process_frame(&mut self, frame: &mut RawFrame) -> Option<f32> {
        self.process_frame_with_hook(frame, |_| {})
    }

    /// 就地处理一帧主干（960 样本），并在 80 Hz 高通之后调用 `post_hp` 钩子。
    pub fn process_frame_with_hook<F: FnMut(&mut [f32; RAW_SAMPLES])>(
        &mut self,
        frame: &mut RawFrame,
        post_hp: F,
    ) -> Option<f32> {
        let denoise_enabled = self.denoise;
        let wola = &mut self.wola;
        self.pipeline.process_frame(frame, post_hp, |input, out| {
            if denoise_enabled {
                wola.process(input, out)
            } else {
                *out = *input;
                (RAW_SAMPLES, None)
            }
        })
    }

    pub fn pack_frame(&mut self, trunk: &RawFrame, conf: Option<f32>) -> InputFrame {
        self.pipeline.pack_frame(trunk, conf)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_frame(seed: u32) -> RawFrame {
        let mut frame = RawFrame {
            meta: FrameMeta {
                pts_ns: 0,
                frame_idx: 0,
                vad_flag: 0,
                energy_db: 0,
                conf: 0,
                segment_id: 0,
            },
            pcm: [0.0; RAW_SAMPLES],
        };
        let mut x = seed | 1;
        let mut pcm = [0.0f32; RAW_SAMPLES];
        for v in pcm.iter_mut() {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            *v = (x >> 9) as f32 / 8388608.0 - 1.0;
        }
        frame.pcm = pcm;
        frame
    }

    #[test]
    fn disabled_denoise_is_pure_highpass_with_zero_delay() {
        // 禁用即跳过：输出 = 高通输出（无 WOLA 发射延迟带来的补零），置信度恒 0
        let mut input = test_frame(0x4D5A5254);
        let mut expected = input;
        let mut expected_pcm = expected.pcm;
        Highpass80::new().process(&mut expected_pcm);
        expected.pcm = expected_pcm;

        let mut dsp = Dsp::new(false, false, false, false);
        let conf = dsp.process_frame(&mut input);
        assert_eq!(conf, None, "禁用降噪时应返回 None（无谱置信度）");
        let packed = dsp.pack_frame(&input, conf);
        assert_eq!(packed.meta.conf, 0, "禁用降噪时 conf 字节必须恒 0");
        assert_eq!(packed.meta.vad_flag, 1, "禁用降噪时主干可闻应由能量 VAD 点亮 vad_flag");
        let (actual, expected) = (input.pcm, expected.pcm);
        assert_eq!(actual, expected, "禁用降噪时必须整级跳过");
        // 对照：启用时首块尾部有 64 个补零样本（发射滞后），两者流不同
        let mut enabled = test_frame(0x4D5A5254);
        let mut dsp_on = Dsp::new(true, false, false, false);
        dsp_on.process_frame(&mut enabled);
        let enabled = enabled.pcm;
        assert_eq!(enabled[896..], [0.0; 64], "启用时首块尾部应为补零");
        assert_ne!(enabled[..896], expected[..896]);
    }

    #[test]
    fn set_switches_denoise_toggle_resets_wola_state() {
        // 运行中切换 denoise（SPEC-02 SetDsp）：禁用整级跳过（输出 = 高通，
        // 置信度恒 0）；重新启用重置 WOLA 状态，首块重新攒初始化帧。
        let mut dsp = Dsp::new(true, false, false, false);
        let mut hp = Highpass80::new();
        // 暖机：NS 就绪并发射满帧；参考高通与 dsp 内部高通吃同样的输入。
        for i in 0..8u32 {
            let mut frame = test_frame(0x4D5A5254u32.wrapping_add(i));
            let mut reference = frame.pcm;
            hp.process(&mut reference);
            dsp.process_frame(&mut frame);
        }
        // 禁用：输出与参考高通逐位一致，置信度恒 0。
        dsp.set_switches(false, false, false, false);
        let mut frame = test_frame(100);
        let mut expected = frame.pcm;
        hp.process(&mut expected);
        let conf = dsp.process_frame(&mut frame);
        assert_eq!(conf, None, "禁用降噪后置信度必须为 None");
        // packed 字段按值整块搬出比较，不取引用。
        let actual = frame.pcm;
        assert_eq!(actual, expected, "禁用后必须与高通输出逐位一致");
        // 重新启用：WOLA 状态重置，首块发射 896、尾部 64 补零（同启动首块）；
        // 不重置则 NS 就绪立即发射满 960，此断言失败。
        dsp.set_switches(true, false, false, false);
        let mut frame = test_frame(101);
        let mut reference = frame.pcm;
        hp.process(&mut reference);
        let conf = dsp.process_frame(&mut frame).expect("重新启用后应返回谱置信度");
        assert!((0.0..=1.0).contains(&conf));
        let pcm = frame.pcm;
        assert_eq!(
            pcm[896..],
            [0.0; 64],
            "重新启用首块必须重新攒初始化帧（WOLA 状态已重置）"
        );
    }

    #[test]
    fn set_switches_shaping_stages_toggle_at_runtime() {
        // 各整形级：启用时输出与对照不同；禁用后与从未启用的对照实例
        // 逐位一致（同输入序列、同高通历史），证明开关运行时生效。
        for stage in 0..3u8 {
            let (gate, agc, limiter) = (stage == 0, stage == 1, stage == 2);
            // 信号幅度按级选取：AGC 只放大用弱信号；limiter 上限 -1 dB，
            // 高通去直流后峰值仍需超上限；gate 用满幅噪声开门。
            let amplitude = if agc {
                0.05
            } else if limiter {
                2.0
            } else {
                1.0
            };
            let mut dsp = Dsp::new(false, gate, agc, limiter);
            let mut reference = Dsp::new(false, false, false, false);
            let mut differs = false;
            for i in 0..8u32 {
                let mut a = test_frame(0x4D5A5254u32.wrapping_add(i));
                // packed 字段按值整块搬出改写，不取引用。
                let mut pcm = a.pcm;
                for v in pcm.iter_mut() {
                    *v *= amplitude;
                }
                a.pcm = pcm;
                let mut b = a;
                dsp.process_frame(&mut a);
                reference.process_frame(&mut b);
                let (pa, pb) = (a.pcm, b.pcm);
                differs |= pa != pb;
            }
            assert!(differs, "级 {stage}：启用必须改变输出");
            dsp.set_switches(false, false, false, false);
            let mut a = test_frame(999);
            let mut pcm = a.pcm;
            for v in pcm.iter_mut() {
                *v *= amplitude;
            }
            a.pcm = pcm;
            let mut b = a;
            dsp.process_frame(&mut a);
            reference.process_frame(&mut b);
            let (pa, pb) = (a.pcm, b.pcm);
            assert_eq!(pa, pb, "级 {stage}：禁用后必须与从未启用实例逐位一致");
        }
    }

    #[test]
    fn enabled_denoise_emits_full_frames_after_first() {
        let mut dsp = Dsp::new(true, false, false, false);
        // 首块消耗掉发射滞后（尾部补零）；其后每块 960 进 960 出，无补零缺口
        let mut first = test_frame(0x4D5A5254);
        assert!(dsp.process_frame(&mut first).is_some());
        for block in 1..4 {
            let mut frame = test_frame(0x4D5A5254u32.wrapping_add(block));
            let conf = dsp.process_frame(&mut frame).expect("启用后返回谱置信度");
            assert!((0.0..=1.0).contains(&conf), "置信度范围 0..1");
            let pcm = frame.pcm;
            assert!(
                pcm[896..].iter().any(|v| *v != 0.0),
                "块 {block}：噪声输入下帧尾不得是整段补零"
            );
        }
    }

    #[test]
    fn limiter_applies_to_emitted_part_and_zero_fill_stays() {
        // 整形级在 NS 发射之后、wrapper 补零之前（旧 enhance 次序）：
        // 首帧发射 896 样本被限幅，尾部 64 样本保持补零零值。
        let mut input = test_frame(0x4D5A5254);
        // packed 字段按值整块搬出改写，不取引用。
        let mut pcm = input.pcm;
        for (i, slot) in pcm.iter_mut().enumerate() {
            // 满幅两倍正弦：过高通与降噪后仍超 -1 dB 上限。
            *slot = 2.0 * (2.0 * std::f32::consts::PI * 440.0 * i as f32 / 48000.0).sin();
        }
        input.pcm = pcm;
        let mut dsp = Dsp::new(true, false, false, true);
        dsp.process_frame(&mut input);
        let pcm = input.pcm;
        let ceiling = 10.0f32.powf(-1.0 / 20.0);
        let peak = pcm[..896].iter().fold(0.0f32, |acc, &v| acc.max(v.abs()));
        assert!(
            peak <= ceiling * 1.001,
            "发射段峰值 {peak} 必须钳到上限 {ceiling}"
        );
        assert!(peak > ceiling * 0.9, "发射段必须实际被限幅到峰值附近");
        assert_eq!(pcm[896..], [0.0; 64], "补零段不得被整形级改写");
    }

    #[test]
    fn pack_frame_clamps_and_fills_meta() {
        let mut dsp = Dsp::new(true, false, false, false);
        // 直接驱动 pack：满幅直流主干，降采样输出越界被钳到 1.0。
        // 高通不参与（pack 输入即主干帧），直流直流增益恒为有限正值。
        let mut trunk = test_frame(1);
        trunk.pcm = [100.0; RAW_SAMPLES];
        trunk.meta.pts_ns = 0x1234_5678_9ABC_DEF0;
        // 第一帧：FIR 历史暖机，输出为部分和，未全部钳位。
        let first = dsp.pack_frame(&trunk, Some(0.0));
        let (meta, pcm) = (first.meta, first.pcm);
        let FrameMeta {
            pts_ns,
            frame_idx,
            vad_flag,
            conf,
            segment_id,
            ..
        } = meta;
        assert_eq!(pts_ns, 0x1234_5678_9ABC_DEF0, "pts 取采集时间戳");
        assert_eq!(frame_idx, 1, "打包序号从 1 起（旧 ++frame_idx）");
        assert_eq!(conf, 0);
        assert_eq!(vad_flag, 0, "conf=0 不构成候选");
        assert_eq!(segment_id, 0);
        assert!(
            pcm.iter().all(|&v| (-1.0..=1.0).contains(&v)),
            "降采样输出必须钳位到 ±1"
        );

        // 第二帧：历史已暖，全部输出钳到 1.0 → RMS=1 → 能量字节 255。
        let frame = dsp.pack_frame(&trunk, Some(0.5019608));
        let (meta, pcm) = (frame.meta, frame.pcm);
        let FrameMeta {
            frame_idx,
            energy_db,
            conf,
            vad_flag,
            segment_id,
            ..
        } = meta;
        assert_eq!(frame_idx, 2, "打包序号单调推进");
        assert_eq!(conf, 128, "0.5019608×255+0.5 截断为 128");
        assert_eq!(energy_db, 255, "满幅 RMS 的能量字节为 255");
        assert!(
            pcm.iter().all(|&v| v == 1.0),
            "暖机后 100×直流增益恒钳到 1.0"
        );
        // conf ≥ 候选门限且主干可闻 → vad_flag 由候选点亮（滞回未完成）。
        assert_eq!(vad_flag, 1, "conf ≥ 0.5 且可闻必须点亮候选");
        assert_eq!(segment_id, 0, "未滞回进入前分段号保持 0");
    }

    #[test]
    fn silence_energy_byte_is_zero() {
        let mut dsp = Dsp::new(true, false, false, false);
        let mut trunk = test_frame(7);
        trunk.pcm = [0.0; RAW_SAMPLES];
        let frame = dsp.pack_frame(&trunk, Some(0.0));
        let (meta, pcm) = (frame.meta, frame.pcm);
        assert_eq!(meta.energy_db, 0, "静音帧能量字节为 0（-100 dB 以下截断）");
        assert!(pcm.iter().all(|&v| v == 0.0));
    }

    #[test]
    fn post_hp_hook_runs_after_highpass_and_before_denoise() {
        let mut input = test_frame(0x12345678);
        let mut expected_hp = input.pcm;
        Highpass80::new().process(&mut expected_hp);

        let mut seen = [0.0f32; RAW_SAMPLES];
        let mut dsp = Dsp::new(true, false, false, false);
        dsp.process_frame_with_hook(&mut input, |pcm| {
            seen = *pcm;
            pcm.fill(0.0);
        });
        assert_eq!(seen, expected_hp, "钩子输入必须是 80 Hz 高通后的主干");
        let after = input.pcm;
        assert!(
            after.iter().all(|&v| v == 0.0),
            "钩子清零后，下游降噪只应看到全零"
        );
    }

    fn analyzer_frame(amp: f32) -> InputFrame {
        InputFrame {
            meta: FrameMeta {
                pts_ns: 0,
                frame_idx: 0,
                vad_flag: 0,
                energy_db: 0,
                conf: 0,
                segment_id: 0,
            },
            pcm: [amp; INPUT_SAMPLES],
        }
    }

    #[test]
    fn input_frame_analyzer_adapts_stationary_noise_and_detects_speech() {
        let mut analyzer = InputFrameAnalyzer::default();
        // -48 dB 稳态底噪（<= NOISE_FLOOR_MAX=0.005）：首帧学习底噪后，后续帧被自适应门限压住，segment_id 保持 0。
        for i in 0..50 {
            let mut f = analyzer_frame(0.004);
            analyzer.analyze(&mut f);
            let meta = f.meta;
            assert_eq!(meta.segment_id, 0, "第 {i} 帧稳态噪声不应激活分段");
            if i >= 1 {
                assert_eq!(meta.vad_flag, 0, "第 {i} 帧稳态噪声不应触发 vad_flag");
            }
        }
        // 随后进入 -25 dB 语音（持续 >= 3 帧触发 ENTER_FRAMES）：vad_flag=1 且 segment_id=1。
        let mut last_seg = 0;
        for _ in 0..10 {
            let mut f = analyzer_frame(0.056);
            analyzer.analyze(&mut f);
            let meta = f.meta;
            assert_eq!(meta.vad_flag, 1);
            last_seg = meta.segment_id;
        }
        assert_eq!(last_seg, 1);
    }

    #[test]
    fn input_frame_analyzer_adapts_when_noise_floor_steps_up() {
        let mut analyzer = InputFrameAnalyzer::default();
        for _ in 0..20 {
            let mut f = analyzer_frame(0.003);
            analyzer.analyze(&mut f);
        }
        // 环境底噪在非语音门限内小幅抬升（0.003 -> 0.004 < 0.003 * 1.5）：仍保持 vad_flag=0 且平滑收敛，随后语音仍能检出。
        let mut last_vad = 1;
        for _ in 0..200 {
            let mut f = analyzer_frame(0.004);
            analyzer.analyze(&mut f);
            last_vad = f.meta.vad_flag;
        }
        assert_eq!(last_vad, 0, "门限内抬升后的底噪收敛后应保持 vad_flag=0");
        let mut f = analyzer_frame(0.056);
        analyzer.analyze(&mut f);
        assert_eq!({ f.meta.vad_flag }, 1);
    }

    #[test]
    fn input_frame_analyzer_first_loud_frame_sets_vad_flag() {
        let mut analyzer = InputFrameAnalyzer::default();
        let mut f = analyzer_frame(0.1);
        analyzer.analyze(&mut f);
        assert_eq!({ f.meta.vad_flag }, 1);
    }

    #[test]
    fn input_frame_analyzer_low_level_speech_keeps_vad_flag_active() {
        for speech_amp in [0.006f32, 0.008, 0.010, 0.012] {
            let mut analyzer = InputFrameAnalyzer::default();
            for _ in 0..20 {
                let mut f = analyzer_frame(0.003);
                analyzer.analyze(&mut f);
            }
            // 低电平语音（0.006..0.012 RMS）不得在活跃帧把 noise_rms 拖高而翻转成 vad_flag=0。
            for i in 0..200 {
                let mut f = analyzer_frame(speech_amp);
                analyzer.analyze(&mut f);
                assert_eq!(
                    { f.meta.vad_flag },
                    1,
                    "低电平语音 {speech_amp} 第 {i} 帧应持续保持 vad_flag=1"
                );
            }
        }
    }

    #[test]
    fn input_frame_analyzer_frame0_loud_or_click_does_not_lock_out_quiet_speech() {
        for first_amp in [0.05f32, 0.9f32] {
            let mut analyzer = InputFrameAnalyzer::default();
            let mut first = analyzer_frame(first_amp);
            analyzer.analyze(&mut first);
            assert_eq!({ first.meta.vad_flag }, 1, "首帧 {first_amp} 必须点亮 vad_flag");

            // 紧随其后（0 帧静音）出现 -32 dB（0.025）轻声语音，必须持续保持 vad_flag=1。
            for i in 0..60 {
                let mut f = analyzer_frame(0.025);
                analyzer.analyze(&mut f);
                assert_eq!(
                    { f.meta.vad_flag },
                    1,
                    "首帧 {first_amp} 后第 {i} 帧 0.025 轻声语音不得被底噪锁死"
                );
            }
        }
    }

    #[test]
    fn input_frame_analyzer_sustained_speech_does_not_lock_out_quiet_speech() {
        for loud_amp in [0.05f32, 0.10f32] {
            let mut analyzer = InputFrameAnalyzer::default();
            for _ in 0..20 {
                let mut f = analyzer_frame(0.003);
                analyzer.analyze(&mut f);
            }
            // 连续 300 帧（6 s）较响语音后，0 帧停顿直接转入 -32 dB（0.025）与 0.008 轻声语音。
            for _ in 0..300 {
                let mut f = analyzer_frame(loud_amp);
                analyzer.analyze(&mut f);
                assert_eq!({ f.meta.vad_flag }, 1);
            }
            for i in 0..60 {
                let mut f = analyzer_frame(0.008);
                analyzer.analyze(&mut f);
                assert_eq!(
                    { f.meta.vad_flag },
                    1,
                    "6 s {loud_amp} 语音后第 {i} 帧 0.008 轻声语音不得被底噪上漂锁死"
                );
            }
        }
    }

    #[test]
    fn input_frame_analyzer_cold_high_stationary_noise_settles_immediately() {
        for noise_amp in [0.0051f32, 0.0075, 0.010] {
            let mut analyzer = InputFrameAnalyzer::default();
            for i in 0..500 {
                let mut f = analyzer_frame(noise_amp);
                analyzer.analyze(&mut f);
                let meta = f.meta;
                assert_eq!(meta.segment_id, 0, "冷启动高稳态底噪 {noise_amp} 第 {i} 帧不应分段");
                if i >= 1 {
                    assert_eq!(
                        meta.vad_flag, 0,
                        "冷启动高稳态底噪 {noise_amp} 第 {i} 帧应保持 vad_flag=0"
                    );
                }
            }
        }
    }

    #[test]
    fn input_frame_analyzer_low_noise_step_up_settles_to_silence() {
        let mut analyzer = InputFrameAnalyzer::default();
        for _ in 0..50 {
            let mut f = analyzer_frame(0.002);
            analyzer.analyze(&mut f);
        }
        let mut last_vad = 1;
        for _ in 0..100 {
            let mut f = analyzer_frame(0.0035);
            analyzer.analyze(&mut f);
            last_vad = f.meta.vad_flag;
        }
        assert_eq!(last_vad, 0, "0.002 -> 0.0035 低电平台阶跃应收敛为 vad_flag=0");
        let mut f = analyzer_frame(0.056);
        analyzer.analyze(&mut f);
        assert_eq!({ f.meta.vad_flag }, 1, "收敛后真实语音仍应触发 vad_flag=1");
    }

    #[test]
    fn input_frame_analyzer_speech_first_cold_start_settles_on_subsequent_noise() {
        let mut analyzer = InputFrameAnalyzer::default();
        for _ in 0..50 {
            let mut f = analyzer_frame(0.02);
            analyzer.analyze(&mut f);
            assert_eq!({ f.meta.vad_flag }, 1);
        }
        let mut last_vad = 1;
        for _ in 0..120 {
            let mut f = analyzer_frame(0.003);
            analyzer.analyze(&mut f);
            last_vad = f.meta.vad_flag;
        }
        assert_eq!(last_vad, 0, "0.02 语音冷启动后落入 0.003 稳态底噪应收敛为 vad_flag=0");
    }

    #[test]
    fn input_frame_analyzer_step_up_42db_settles_to_silence() {
        let mut analyzer = InputFrameAnalyzer::default();
        for _ in 0..20 {
            let mut f = analyzer_frame(0.001);
            analyzer.analyze(&mut f);
        }
        let mut last_vad = 1;
        for _ in 0..300 {
            let mut f = analyzer_frame(0.0079);
            analyzer.analyze(&mut f);
            last_vad = f.meta.vad_flag;
        }
        assert_eq!(last_vad, 0, "-60 dB 阶跃到 -42 dB（0.0079）稳态平台后应回落为 vad_flag=0");
    }
}
