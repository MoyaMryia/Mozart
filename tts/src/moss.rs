//! MOSS-TTS-Nano ONNX 合成后端（SPEC-05 步骤 7）。
//!
//! 纯 Rust：分词用 `sentencepiece-rs`（与 Python sentencepiece 逐 id 对拍通过），
//! 推理用 `ort`（load-dynamic），编排四张运行期图 + 启动一次性编码图：
//! - `codec_encode.onnx`（配置了 `reference_wav` 时在启动阶段跑一次并立即释放）：参考 WAV → 音频 prompt 码；
//! - `prefill.onnx`：文本 + 参考音色 → 全局 hidden + 初始 KV；
//! - `local_fixed_sampled_frame.onnx`：融合采样 → 帧 token（[1, n_vq]）；
//! - `decode.onnx`：逐帧全局步进（compact `prefix-plus-current-v1` 协议）；
//! - `codec_decode_step.onnx`：因果滑窗解码（默认 5 帧 `[1, 16, 5] → [1, 2, 19200]`，兼容旧 1 帧图）→ 下混 48 kHz 单声道。
//!
//! `provider = "cuda"` 走 `moss_cuda::CudaCore`（设备常驻紧凑 KV + `IoBinding` + 可选 CUDA Graph）；
//! `provider = "cpu"` 走 `CpuCore`（支持 FP16/FP32 KV）。协议基线见
//! `reports/cosyvoice-onnx-probe-20261129`（第十二~十六轮）。

use std::cell::RefCell;
use std::collections::VecDeque;
use std::path::{Path, PathBuf};

use half::f16;
use mozart_core::OUTPUT_SAMPLE_RATE;
use ort::session::builder::GraphOptimizationLevel;
use ort::session::Session;
use ort::tensor::TensorElementType;
use ort::value::{Tensor, ValueType};
use sentencepiece_rs::SentencePieceProcessor;

use crate::ffi::Synthesizer;
use crate::moss_cuda::{open_cuda_codec_session, CudaCore};
use crate::state::Abort;
use crate::synth::ReferenceAudio;

/// 每帧音频样本数（12.5 Hz → 80 ms @ 48 kHz）。
const CODEC_FRAME_SAMPLES: usize = 3_840;
/// 因果滑窗解码边界交叉淡变长度（4 ms @ 48 kHz），与 `R = 1` 协同消除 80 ms 帧边界跳变。
const CODEC_XFADE_SAMPLES: usize = 192;
/// 单块最大生成帧数（12.5 帧/秒 → 19.2 s，与 `moss_cuda_pipeline.py` 的 240 帧上限对齐）。
pub(crate) const MAX_FRAMES: usize = 240;
/// 单块文本 token 上限（对齐上游 `split_voice_clone_text(max_tokens=75)`，避免无参考音频时塞入过长正文触及 240 帧截断）。
const MAX_TEXT_TOKENS_PER_CHUNK: usize = 75;
/// 参考音色 prompt 行数上限（8 s @ 12.5 Hz，与 `prepare_audio.py` 对齐）。
const PROMPT_ROWS: usize = 100;
/// compact 协议在 `decode.onnx` metadata 中的约定标识。
const COMPACT_KV_PROTOCOL: &str = "prefix-plus-current-v1";
/// 采样随机数生成器状态初值（xorshift64*，逐帧推进）。
const SAMPLE_SEED: u64 = 0x9E37_79B9_7F4A_7C15;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum KvDtype {
    F16,
    F32,
}

impl KvDtype {
    pub(crate) fn byte_size(self) -> usize {
        match self {
            Self::F16 => 2,
            Self::F32 => 4,
        }
    }
}

pub(crate) struct KvSpec {
    pub(crate) layers: usize,
    pub(crate) heads: usize,
    pub(crate) head_dim: usize,
    pub(crate) capacity: usize,
    pub(crate) prefill_seq: usize,
    pub(crate) dtype: KvDtype,
}

pub(crate) struct Meta {
    pub(crate) n_vq: usize,
    pub(crate) row_width: usize,
    pub(crate) hidden_size: usize,
    pub(crate) audio_start: i32,
    pub(crate) audio_end: i32,
    pub(crate) audio_pad: i32,
    pub(crate) audio_user_slot: i32,
    pub(crate) audio_assistant_slot: i32,
    pub(crate) audio_codebook_size: usize,
    pub(crate) user_prefix: Vec<i32>,
    pub(crate) after_reference: Vec<i32>,
    pub(crate) assistant_prefix: Vec<i32>,
}

pub struct MossTts {
    state: RefCell<State>,
}

enum Core {
    Cuda(Box<CudaCore>),
    Cpu(Box<CpuCore>),
}

impl Core {
    fn prefill_seq(&self) -> usize {
        match self {
            Self::Cuda(c) => c.prefill_seq(),
            Self::Cpu(c) => c.spec.prefill_seq,
        }
    }

    fn generate_chunk(
        &mut self,
        rows: &[Vec<i32>],
        abort: &Abort<'_>,
        next_u: &mut dyn FnMut() -> f32,
        on_frame: &mut dyn FnMut(&[i32]) -> Result<bool, String>,
    ) -> Result<bool, String> {
        match self {
            Self::Cuda(c) => c.generate_chunk(rows, abort, next_u, on_frame),
            Self::Cpu(c) => c.generate_chunk(rows, abort, next_u, on_frame),
        }
    }
}

struct State {
    core: Core,
    codec_step: Session,
    codec_window: usize,
    tokenizer: SentencePieceProcessor,
    meta: Meta,
    /// 参考音色语音 token（`n_vq` 的整数倍，最多 `PROMPT_ROWS` 帧；空表示无参考音色）。
    reference_codes: Vec<i32>,
    /// 采样随机数状态（xorshift64*）。
    rng: u64,
}

enum CpuKvPast {
    F32(Vec<Vec<f32>>),
    F16(Vec<Vec<f16>>),
}

struct CpuCore {
    prefill: Session,
    decode: Session,
    frame: Session,
    spec: KvSpec,
    row_width: usize,
    hidden_size: usize,
    n_vq: usize,
    codebook_size: usize,
    audio_pad: i32,
    audio_assistant_slot: i32,
    past: CpuKvPast,
}

impl CpuCore {
    fn load(dir: &Path, meta: &Meta, threads: u32) -> Result<Self, String> {
        let prefill = open_cpu_session(&dir.join("prefill.onnx"), threads)?;
        let decode = open_cpu_session(&dir.join("decode.onnx"), threads)?;
        let frame = open_cpu_session(&dir.join("local_fixed_sampled_frame.onnx"), threads)?;
        verify_compact_kv_metadata(&decode)?;
        let spec = inspect_kv_spec(&prefill, &decode, meta)?;
        let elem = spec.heads * spec.head_dim;
        let lanes = spec.layers * 2;
        let past = match spec.dtype {
            KvDtype::F32 => CpuKvPast::F32(vec![vec![0.0f32; spec.capacity * elem]; lanes]),
            KvDtype::F16 => CpuKvPast::F16(vec![vec![f16::ZERO; spec.capacity * elem]; lanes]),
        };
        Ok(Self {
            prefill,
            decode,
            frame,
            spec,
            row_width: meta.row_width,
            hidden_size: meta.hidden_size,
            n_vq: meta.n_vq,
            codebook_size: meta.audio_codebook_size,
            audio_pad: meta.audio_pad,
            audio_assistant_slot: meta.audio_assistant_slot,
            past,
        })
    }

    fn generate_chunk(
        &mut self,
        rows: &[Vec<i32>],
        abort: &Abort<'_>,
        next_u: &mut dyn FnMut() -> f32,
        on_frame: &mut dyn FnMut(&[i32]) -> Result<bool, String>,
    ) -> Result<bool, String> {
        let valid = rows.len();
        debug_assert!((1..=self.spec.prefill_seq).contains(&valid) && valid < self.spec.capacity);
        let max_frames = MAX_FRAMES.min(self.spec.capacity - valid);

        // 与 moss_cuda_pipeline.py 对齐：未使用尾行置 0，由 attention_mask=0 屏蔽。
        let mut flat = vec![0i32; self.spec.prefill_seq * self.row_width];
        for (r, row) in rows.iter().enumerate() {
            flat[r * self.row_width..(r + 1) * self.row_width].copy_from_slice(row);
        }
        let mut mask_values = vec![0i32; self.spec.prefill_seq];
        mask_values[..valid].fill(1);

        let input_ids = Tensor::from_array(([1usize, self.spec.prefill_seq, self.row_width], flat))
            .map_err(|err| format!("input_ids 张量：{err}"))?;
        let mask = Tensor::from_array(([1usize, self.spec.prefill_seq], mask_values))
            .map_err(|err| format!("attention_mask 张量：{err}"))?;

        let elem = self.spec.heads * self.spec.head_dim;
        let cap = self.spec.capacity;
        let lanes = self.spec.layers * 2;
        let mut global_hidden: Vec<f32> = {
            let outputs = self
                .prefill
                .run(ort::inputs!["input_ids" => input_ids, "attention_mask" => mask])
                .map_err(|err| format!("prefill：{err}"))?;
            let (_, hidden) = outputs[0]
                .try_extract_tensor::<f32>()
                .map_err(|err| format!("prefill hidden：{err}"))?;
            let last_row = valid - 1;
            let hidden_vec =
                hidden[last_row * self.hidden_size..(last_row + 1) * self.hidden_size].to_vec();
            for lane in 0..lanes {
                let out_idx = 1 + lane;
                match &mut self.past {
                    CpuKvPast::F32(bufs) => {
                        let (shape, data) = outputs[out_idx]
                            .try_extract_tensor::<f32>()
                            .map_err(|err| format!("prefill KV lane {lane}：{err}"))?;
                        let frames = (shape[1] as usize).min(cap);
                        bufs[lane].fill(0.0);
                        bufs[lane][..frames * elem].copy_from_slice(&data[..frames * elem]);
                    }
                    CpuKvPast::F16(bufs) => {
                        let (shape, data) = outputs[out_idx]
                            .try_extract_tensor::<f16>()
                            .map_err(|err| format!("prefill KV lane {lane}：{err}"))?;
                        let frames = (shape[1] as usize).min(cap);
                        bufs[lane].fill(f16::ZERO);
                        bufs[lane][..frames * elem].copy_from_slice(&data[..frames * elem]);
                    }
                }
            }
            hidden_vec
        };

        let mut rep_mask = vec![0i32; self.n_vq * self.codebook_size];
        let past_names: Vec<String> = (0..lanes)
            .map(|lane| {
                let kind = if lane % 2 == 0 { "key" } else { "value" };
                format!("past_{kind}_{}", lane / 2)
            })
            .collect();

        for step in 0..max_frames {
            if abort.aborted() {
                return Ok(false);
            }
            let (cont, frame_tokens) = self.sample_frame(&global_hidden, &rep_mask, next_u)?;
            if !cont {
                break;
            }
            if !on_frame(&frame_tokens)? {
                return Ok(false);
            }
            for (ch, &tok) in frame_tokens.iter().enumerate() {
                if tok >= 0 && (tok as usize) < self.codebook_size {
                    rep_mask[ch * self.codebook_size + tok as usize] = 1;
                }
            }
            if step + 1 == max_frames {
                break;
            }
            global_hidden = self.step_decode(&frame_tokens, valid + step, &past_names)?;
        }
        Ok(true)
    }

    fn sample_frame(
        &mut self,
        global_hidden: &[f32],
        rep_mask: &[i32],
        next_u: &mut dyn FnMut() -> f32,
    ) -> Result<(bool, Vec<i32>), String> {
        let hidden_t = Tensor::from_array(([1usize, self.hidden_size], global_hidden.to_vec()))
            .map_err(|err| format!("frame hidden：{err}"))?;
        let mask_t =
            Tensor::from_array(([1usize, self.n_vq, self.codebook_size], rep_mask.to_vec()))
                .map_err(|err| format!("frame mask：{err}"))?;
        let asst_u = Tensor::from_array(([1usize], vec![next_u()]))
            .map_err(|err| format!("assistant_random_u：{err}"))?;
        let audio_vals: Vec<f32> = (0..self.n_vq).map(|_| next_u()).collect();
        let audio_u = Tensor::from_array(([1usize, self.n_vq], audio_vals))
            .map_err(|err| format!("audio_random_u：{err}"))?;
        let outputs = self
            .frame
            .run(ort::inputs![
                "global_hidden" => hidden_t,
                "repetition_seen_mask" => mask_t,
                "assistant_random_u" => asst_u,
                "audio_random_u" => audio_u,
            ])
            .map_err(|err| format!("frame：{err}"))?;
        let (_, cont) = outputs[0]
            .try_extract_tensor::<i32>()
            .map_err(|err| format!("should_continue：{err}"))?;
        if cont.first().copied().unwrap_or(0) == 0 {
            return Ok((false, Vec::new()));
        }
        let (_, tokens) = outputs[1]
            .try_extract_tensor::<i32>()
            .map_err(|err| format!("frame_token_ids：{err}"))?;
        Ok((true, tokens[..self.n_vq].to_vec()))
    }

    fn step_decode(
        &mut self,
        frame_tokens: &[i32],
        valid_pos: usize,
        past_names: &[String],
    ) -> Result<Vec<f32>, String> {
        let mut row = vec![self.audio_pad; self.row_width];
        row[0] = self.audio_assistant_slot;
        row[1..1 + self.n_vq].copy_from_slice(frame_tokens);
        let input_ids = Tensor::from_array(([1usize, 1usize, self.row_width], row))
            .map_err(|err| format!("decode ids：{err}"))?;
        let valid_t = Tensor::from_array(([1usize], vec![valid_pos as i32]))
            .map_err(|err| format!("decode valid：{err}"))?;

        let cap = self.spec.capacity;
        let heads = self.spec.heads;
        let head_dim = self.spec.head_dim;
        let elem = heads * head_dim;
        debug_assert!(valid_pos < cap);

        let mut feeds: Vec<(std::borrow::Cow<'_, str>, ort::session::SessionInputValue<'_>)> =
            Vec::with_capacity(2 + past_names.len());
        feeds.push(("input_ids".into(), input_ids.into()));
        feeds.push(("past_valid_lengths".into(), valid_t.into()));

        match &self.past {
            CpuKvPast::F32(bufs) => {
                for (name, buf) in past_names.iter().zip(bufs.iter()) {
                    let t = Tensor::from_array(([1usize, cap, heads, head_dim], buf.clone()))
                        .map_err(|err| format!("past {name}：{err}"))?;
                    feeds.push((name.as_str().into(), t.into()));
                }
            }
            CpuKvPast::F16(bufs) => {
                for (name, buf) in past_names.iter().zip(bufs.iter()) {
                    let t = Tensor::from_array(([1usize, cap, heads, head_dim], buf.clone()))
                        .map_err(|err| format!("past {name}：{err}"))?;
                    feeds.push((name.as_str().into(), t.into()));
                }
            }
        }

        let outputs = self
            .decode
            .run(feeds)
            .map_err(|err| format!("decode：{err}"))?;
        let (_, hidden) = outputs[0]
            .try_extract_tensor::<f32>()
            .map_err(|err| format!("decode hidden：{err}"))?;
        let next_hidden = hidden[..self.hidden_size].to_vec();

        match &mut self.past {
            CpuKvPast::F32(bufs) => {
                for (lane, target) in bufs.iter_mut().enumerate() {
                    let (_, present) = outputs[1 + lane]
                        .try_extract_tensor::<f32>()
                        .map_err(|err| format!("present lane {lane}：{err}"))?;
                    target[valid_pos * elem..(valid_pos + 1) * elem]
                        .copy_from_slice(&present[cap * elem..(cap + 1) * elem]);
                }
            }
            CpuKvPast::F16(bufs) => {
                for (lane, target) in bufs.iter_mut().enumerate() {
                    let (_, present) = outputs[1 + lane]
                        .try_extract_tensor::<f16>()
                        .map_err(|err| format!("present lane {lane}：{err}"))?;
                    target[valid_pos * elem..(valid_pos + 1) * elem]
                        .copy_from_slice(&present[cap * elem..(cap + 1) * elem]);
                }
            }
        }
        Ok(next_hidden)
    }
}

fn open_cpu_session(path: &Path, threads: u32) -> Result<Session, String> {
    // 入口 Config::load 已校验 tts.threads >= 1。
    Session::builder()
        .and_then(|b| b.with_optimization_level(GraphOptimizationLevel::Level3))
        .and_then(|b| b.with_intra_threads(threads as usize))
        .and_then(|b| b.commit_from_file(path.display().to_string()))
        .map_err(|err| format!("加载 {}：{err}", path.display()))
}

/// 校验 `decode.onnx` 声明了 compact `prefix-plus-current-v1` KV 协议，拒绝不兼容的滑动窗旧图。
pub(crate) fn verify_compact_kv_metadata(decode: &Session) -> Result<(), String> {
    let proto = decode
        .metadata()
        .map_err(|err| format!("读取 decode.onnx 元数据：{err}"))?
        .custom("moss_probe_kv")
        .map_err(|err| format!("查询 moss_probe_kv：{err}"))?;
    if proto.as_deref() != Some(COMPACT_KV_PROTOCOL) {
        return Err(format!(
            "decode.onnx 缺少或不支持 compact KV 协议标记（期望 moss_probe_kv={COMPACT_KV_PROTOCOL}，实际 {:?}）",
            proto
        ));
    }
    Ok(())
}

/// 直接从已加载 ONNX 图签名提取并交叉校验 prefill/decode 的 KV 形状与数据类型（单一真相来源）。
pub(crate) fn inspect_kv_spec(
    prefill: &Session,
    decode: &Session,
    meta: &Meta,
) -> Result<KvSpec, String> {
    let prefill_seq = prefill
        .inputs
        .iter()
        .find(|i| i.name == "input_ids")
        .and_then(|i| match &i.input_type {
            ValueType::Tensor { shape, .. }
                if shape.len() == 3 && shape[1] > 0 && shape[2] as usize == meta.row_width =>
            {
                Some(shape[1] as usize)
            }
            _ => None,
        })
        .ok_or_else(|| "prefill.onnx 的 input_ids 形状与 meta.row_width 不匹配".to_string())?;

    let layers = decode
        .inputs
        .iter()
        .filter(|i| i.name.starts_with("past_key_"))
        .count();
    if layers == 0 {
        return Err("decode.onnx 缺少 past_key_* 输入".to_string());
    }

    let key0 = decode
        .inputs
        .iter()
        .find(|i| i.name == "past_key_0")
        .ok_or_else(|| "decode.onnx 缺少 past_key_0 输入".to_string())?;
    let (dtype, capacity, heads, head_dim) = match &key0.input_type {
        ValueType::Tensor { ty, shape, .. }
            if shape.len() == 4 && shape[1] > 0 && shape[2] > 0 && shape[3] > 0 =>
        {
            let kv_dtype = match ty {
                TensorElementType::Float16 => KvDtype::F16,
                TensorElementType::Float32 => KvDtype::F32,
                other => return Err(format!("不支持的 KV 数据类型：{other:?}")),
            };
            (
                kv_dtype,
                shape[1] as usize,
                shape[2] as usize,
                shape[3] as usize,
            )
        }
        other => return Err(format!("decode.onnx past_key_0 形状非法：{other:?}")),
    };

    if prefill_seq >= capacity {
        return Err(format!(
            "prefill 长度 {prefill_seq} 必须小于 KV 容量 {capacity} 以预留生成帧空间"
        ));
    }

    // 交叉校验 prefill 与 decode 的输出层数、形状与 KV 精度一致，防止混放 FP32/FP16 图。
    let expected_ty = match dtype {
        KvDtype::F16 => TensorElementType::Float16,
        KvDtype::F32 => TensorElementType::Float32,
    };
    let pre_kv_outs = prefill
        .outputs
        .iter()
        .filter(|o| o.name.starts_with("present_key_"))
        .count();
    if pre_kv_outs != layers {
        return Err(format!(
            "prefill.onnx present_key 层数 {pre_kv_outs} 与 decode.onnx ({layers}) 不一致"
        ));
    }
    let check_kv_out = |sess: &Session, label: &str, expected_frames: usize| -> Result<(), String> {
        let out = sess
            .outputs
            .iter()
            .find(|o| o.name == "present_key_0")
            .ok_or_else(|| format!("{label} 缺少 present_key_0 输出"))?;
        match &out.output_type {
            ValueType::Tensor { ty, shape, .. }
                if *ty == expected_ty
                    && shape.len() == 4
                    && shape[1] as usize == expected_frames
                    && shape[2] as usize == heads
                    && shape[3] as usize == head_dim =>
            {
                Ok(())
            }
            other => Err(format!(
                "{label} present_key_0 类型或形状与 decode 不匹配：{other:?}"
            )),
        }
    };
    check_kv_out(prefill, "prefill.onnx", prefill_seq)?;
    check_kv_out(decode, "decode.onnx", capacity + 1)?;

    Ok(KvSpec {
        layers,
        heads,
        head_dim,
        capacity,
        prefill_seq,
        dtype,
    })
}

/// 线性重采样单声道参考 WAV 到目标采样率，并截断到 `max_samples` 上限。
/// 调用方保证 `samples` 非空且 `src_rate / dst_rate / max_samples` 均为正数。
fn resample_linear_mono(
    samples: &[f32],
    src_rate: u32,
    dst_rate: u32,
    max_samples: usize,
) -> Vec<f32> {
    if src_rate == dst_rate {
        return samples[..samples.len().min(max_samples)].to_vec();
    }
    let ratio = dst_rate as f64 / src_rate as f64;
    let out_len = ((samples.len() as f64 * ratio).round() as usize).clamp(1, max_samples);
    let mut out = Vec::with_capacity(out_len);
    for i in 0..out_len {
        let pos = i as f64 / ratio;
        let idx = (pos.floor() as usize).min(samples.len() - 1);
        let frac = (pos - idx as f64) as f32;
        let next = samples[(idx + 1).min(samples.len() - 1)];
        out.push(samples[idx] + (next - samples[idx]) * frac);
    }
    out
}

/// 启动时一次性加载 `codec_encode.onnx`（CPU）将参考 WAV 编为音色 token，完成后立即释放会话不占运行内存。
/// 配置了参考 WAV 但缺失 `codec_encode.onnx` 时显式报错退出，不静默降级为无参考音色。
fn encode_reference_wav(
    dir: &Path,
    reference: &ReferenceAudio,
    n_vq: usize,
    threads: u32,
) -> Result<Vec<i32>, String> {
    let enc_path = dir.join("codec_encode.onnx");
    if !enc_path.exists() {
        return Err(format!(
            "已配置 reference_wav 但缺少参考编码图 {}",
            enc_path.display()
        ));
    }
    let max_samples = PROMPT_ROWS * CODEC_FRAME_SAMPLES;
    let mono = resample_linear_mono(
        &reference.samples,
        reference.sample_rate,
        OUTPUT_SAMPLE_RATE,
        max_samples,
    );
    let n = mono.len();
    let mut stereo = Vec::with_capacity(n * 2);
    stereo.extend_from_slice(&mono);
    stereo.extend_from_slice(&mono);

    let mut session = open_cpu_session(&enc_path, threads)?;
    let input = Tensor::from_array(([1usize, 2usize, n], stereo))
        .map_err(|err| format!("codec_encode input：{err}"))?;
    let outputs = session
        .run(ort::inputs!["input_values" => input])
        .map_err(|err| format!("codec_encode 推理：{err}"))?;
    let (shape, data) = outputs[0]
        .try_extract_tensor::<f32>()
        .map_err(|err| format!("codec_encode 输出：{err}"))?;
    if shape.len() != 3 || shape[0] != 1 || shape[1] as usize != n_vq || shape[2] <= 0 {
        return Err(format!(
            "codec_encode 输出形状异常：{shape:?}（期望 [1, {n_vq}, T]）"
        ));
    }
    let total_frames = shape[2] as usize;
    let keep_frames = total_frames.min(PROMPT_ROWS);
    let mut codes = Vec::with_capacity(keep_frames * n_vq);
    for t in 0..keep_frames {
        for c in 0..n_vq {
            codes.push(data[c * total_frames + t].round() as i32);
        }
    }
    eprintln!("mozart-tts: moss 参考音色编码完成：{keep_frames} 帧（已释放 codec_encode 会话）");
    Ok(codes)
}

/// 从 `codec_decode_step.onnx` 的 `audio_codes` 输入形状校验并读取窗口帧数（动态轴返回 1）。
fn inspect_codec_window_frames(codec_step: &Session, n_vq: usize) -> Result<usize, String> {
    let input = codec_step
        .inputs
        .first()
        .ok_or_else(|| "codec_decode_step.onnx 缺少输入节点".to_string())?;
    match &input.input_type {
        ValueType::Tensor { shape, .. } if shape.len() == 3 && shape[1] as usize == n_vq => {
            if shape[2] > 0 {
                Ok(shape[2] as usize)
            } else {
                Ok(1)
            }
        }
        other => Err(format!(
            "codec_decode_step.onnx 输入形状异常：{other:?}（期望 [1, {n_vq}, T]）"
        )),
    }
}

/// 因果滑窗流式 codec 解码状态机：
/// - `window == 1`：单帧直出（兼容旧图）；
/// - `window >= 2`：保留 `left = window - 2` 帧左上下文与 `right = 1` 帧右前瞻，
///   并以 `CODEC_XFADE_SAMPLES`（4 ms）与上一帧尾做线性淡变消除 80 ms 帧边界跳变。
struct CodecStreamDecoder {
    window: usize,
    left: usize,
    right: usize,
    xfade: usize,
    n_vq: usize,
    buf: VecDeque<Vec<i32>>,
    next_emit: usize,
    prev_tail: Option<Vec<f32>>,
}

impl CodecStreamDecoder {
    fn new(window: usize, n_vq: usize) -> Self {
        debug_assert!(window >= 1);
        let (left, right, xfade) = if window == 1 {
            (0, 0, 0)
        } else {
            (window - 2, 1, CODEC_XFADE_SAMPLES)
        };
        Self {
            window,
            left,
            right,
            xfade,
            n_vq,
            buf: VecDeque::with_capacity(window),
            next_emit: 0,
            prev_tail: None,
        }
    }

    /// 喂入一帧音频码；满足右前瞻条件时立即解出一帧 3840 样本单声道 PCM。
    /// 若解码失败则回滚刚入队的帧，避免滑窗状态超容量污染。
    fn push<F>(&mut self, tokens: &[i32], mut decode_window: F) -> Result<Option<Vec<f32>>, String>
    where
        F: FnMut(&[f32], usize) -> Result<Vec<f32>, String>,
    {
        self.buf.push_back(tokens.to_vec());
        if self.buf.len() > self.next_emit + self.right {
            match self.emit_next(&mut decode_window) {
                Ok(pcm) => Ok(Some(pcm)),
                Err(err) => {
                    self.buf.pop_back();
                    Err(err)
                }
            }
        } else {
            Ok(None)
        }
    }

    /// 块末刷出剩余挂起帧（最多 `right` 帧）。
    fn finish<F>(&mut self, mut decode_window: F) -> Result<Vec<Vec<f32>>, String>
    where
        F: FnMut(&[f32], usize) -> Result<Vec<f32>, String>,
    {
        let mut out = Vec::new();
        while self.next_emit < self.buf.len() {
            out.push(self.emit_next(&mut decode_window)?);
        }
        Ok(out)
    }

    fn emit_next<F>(&mut self, decode_window: &mut F) -> Result<Vec<f32>, String>
    where
        F: FnMut(&[f32], usize) -> Result<Vec<f32>, String>,
    {
        // 按 [1, n_vq, window] 布局填充当前滑窗，空余右槽补零（解码器因果，不影响左侧有效帧）。
        let mut planar = vec![0.0f32; self.n_vq * self.window];
        for (t, frame) in self.buf.iter().enumerate() {
            for (c, &tok) in frame.iter().enumerate().take(self.n_vq) {
                planar[c * self.window + t] = tok as f32;
            }
        }
        let wav = decode_window(&planar, self.window)?;
        let pos = self.next_emit * CODEC_FRAME_SAMPLES;
        let end = pos + CODEC_FRAME_SAMPLES;
        let need_len = if self.xfade > 0 {
            end + self.xfade
        } else {
            end
        };
        if wav.len() < need_len {
            return Err(format!(
                "codec 输出样本数 {} 小于目标切片需求 {need_len}",
                wav.len()
            ));
        }
        let mut chunk = wav[pos..end].to_vec();
        if self.xfade > 0 {
            if let Some(prev) = &self.prev_tail {
                let denom = (self.xfade - 1) as f32;
                for i in 0..self.xfade {
                    let w = i as f32 / denom;
                    chunk[i] = prev[i] * (1.0 - w) + chunk[i] * w;
                }
            }
            self.prev_tail = Some(wav[end..end + self.xfade].to_vec());
        }
        self.next_emit += 1;
        while self.next_emit > self.left {
            self.buf.pop_front();
            self.next_emit -= 1;
        }
        Ok(chunk)
    }
}

/// 将 `codec_decode_step` 的 `[1, channels, samples]` 立体声输出下混为单声道 f32。
fn downmix_codec_pcm(shape: &[i64], pcm: &[f32]) -> Result<Vec<f32>, String> {
    if shape.len() != 3 || shape[0] != 1 || shape[1] < 1 || shape[2] < 1 {
        return Err(format!(
            "codec_decode_step 输出形状异常：{shape:?}（期望 [1, channels, samples]）"
        ));
    }
    let channels = shape[1] as usize;
    let samples = shape[2] as usize;
    if pcm.len() != channels * samples {
        return Err(format!(
            "codec_decode_step 输出元素数 {} 与形状 {shape:?} 不匹配",
            pcm.len()
        ));
    }
    if channels == 1 {
        return Ok(pcm.to_vec());
    }
    let inv = 1.0 / channels as f32;
    Ok((0..samples)
        .map(|i| (0..channels).map(|c| pcm[c * samples + i]).sum::<f32>() * inv)
        .collect())
}

/// prompt 固定模板 + 3 个音频边界标记 + 参考音色帧的总行数（单一公式源）。
fn prompt_overhead_rows(meta: &Meta, ref_frames: usize) -> usize {
    meta.user_prefix.len()
        + 1
        + ref_frames
        + 1
        + meta.after_reference.len()
        + meta.assistant_prefix.len()
        + 1
}

/// 按上游 `ort_cpu_runtime.py::build_voice_clone_request_rows` 组装完整 prompt 矩阵（含 3 个边界标记）。
fn build_prompt_rows(meta: &Meta, reference_codes: &[i32], text_ids: &[i32]) -> Vec<Vec<i32>> {
    let ref_frames = reference_codes.len() / meta.n_vq;
    let mut rows = Vec::with_capacity(prompt_overhead_rows(meta, ref_frames) + text_ids.len());
    for &id in &meta.user_prefix {
        rows.push(audio_row(meta, id));
    }
    rows.push(audio_row(meta, meta.audio_start));
    for frame in 0..ref_frames {
        let mut line = vec![meta.audio_pad; meta.row_width];
        line[0] = meta.audio_user_slot;
        let base = frame * meta.n_vq;
        line[1..1 + meta.n_vq].copy_from_slice(&reference_codes[base..base + meta.n_vq]);
        rows.push(line);
    }
    rows.push(audio_row(meta, meta.audio_end));
    for &id in &meta.after_reference {
        rows.push(audio_row(meta, id));
    }
    for &id in text_ids {
        rows.push(audio_row(meta, id));
    }
    for &id in &meta.assistant_prefix {
        rows.push(audio_row(meta, id));
    }
    rows.push(audio_row(meta, meta.audio_start));
    rows
}

impl MossTts {
    /// 按 `[tts]` 配置加载：`moss_dir` 需含四张运行期 onnx + `tts_meta.json` + `tokenizer.model`。
    /// `provider = "cuda"` 启用 CUDA EP + 设备常驻紧凑 KV；`provider = "cpu"` 走 CPU 回退。
    #[allow(dead_code)]
    pub fn load(
        config: &mozart_core::config::TtsConfig,
        reference: Option<&ReferenceAudio>,
    ) -> Result<Self, String> {
        let mut cached = None;
        Self::load_with_cache(config, reference, &mut cached)
    }

    /// 带参考音频编码缓存的加载入口：首次在 CPU 编出 `reference_codes` 后缓存，
    /// 后续按需重载可直接复用而不必重新加载 `codec_encode.onnx`。
    pub fn load_with_cache(
        config: &mozart_core::config::TtsConfig,
        reference: Option<&ReferenceAudio>,
        cached_reference_codes: &mut Option<Vec<i32>>,
    ) -> Result<Self, String> {
        let use_cuda = match config.provider.as_str() {
            "cuda" => true,
            "cpu" => false,
            other => {
                return Err(format!(
                    "MOSS 不支持的 provider：{other}（仅支持 cpu / cuda）"
                ))
            }
        };
        let dir = config.moss_dir.as_path();
        if !assets_present(dir) {
            return Err(format!(
                "MOSS 资产缺失（需 prefill/decode/local_fixed_sampled_frame/codec_decode_step + tts_meta.json + tokenizer.model）：{}",
                dir.display()
            ));
        }
        let dylib = resolve_dylib(&config.ort_dylib);
        if !dylib.as_os_str().is_empty() && dylib.exists() {
            ort::init_from(dylib.display().to_string())
                .commit()
                .map_err(|err| format!("ort dylib {}：{err}", dylib.display()))?;
        }
        let meta_path = dir.join("tts_meta.json");
        let raw = std::fs::read_to_string(&meta_path)
            .map_err(|err| format!("读 {}：{err}", meta_path.display()))?;
        let value: serde_json::Value =
            serde_json::from_str(&raw).map_err(|err| format!("解析 meta：{err}"))?;
        let meta = parse_meta(&value)?;

        let tokenizer_path = dir.join("tokenizer.model");
        let sp_bytes = std::fs::read(&tokenizer_path)
            .map_err(|err| format!("读 {}：{err}", tokenizer_path.display()))?;
        let tokenizer = SentencePieceProcessor::from_serialized_model(&sp_bytes)
            .map_err(|err| format!("加载 {}：{err}", tokenizer_path.display()))?;

        // 参考音色在分配 GPU 常驻图之前完成编码并释放 codec_encode，降低峰值内存；
        // 重载时复用已缓存编码结果。
        let reference_codes = match cached_reference_codes {
            Some(codes) => codes.clone(),
            None => {
                let codes = match reference {
                    Some(ref_audio) => {
                        encode_reference_wav(dir, ref_audio, meta.n_vq, config.threads)?
                    }
                    None => Vec::new(),
                };
                *cached_reference_codes = Some(codes.clone());
                codes
            }
        };

        let (core, mut codec_step) = if use_cuda {
            let cuda = CudaCore::load(dir, &meta)?;
            let codec = open_cuda_codec_session(&dir.join("codec_decode_step.onnx"))?;
            (Core::Cuda(Box::new(cuda)), codec)
        } else {
            let cpu = CpuCore::load(dir, &meta, config.threads)?;
            let codec = open_cpu_session(&dir.join("codec_decode_step.onnx"), config.threads)?;
            (Core::Cpu(Box::new(cpu)), codec)
        };
        let codec_window = inspect_codec_window_frames(&codec_step, meta.n_vq)?;
        // 启动预热一次 codec_step，让 cuDNN 内核选择在启动阶段完成，避免首句 TTFA 抖动。
        let warmup_codes = vec![0.0f32; meta.n_vq * codec_window];
        let _ = State::decode_window(&mut codec_step, meta.n_vq, &warmup_codes, codec_window)?;
        eprintln!("mozart-tts: moss codec 就绪 window={codec_window} 帧");

        Ok(Self {
            state: RefCell::new(State {
                core,
                codec_step,
                codec_window,
                tokenizer,
                meta,
                reference_codes,
                rng: SAMPLE_SEED,
            }),
        })
    }
}

impl State {
    /// 下一个 `[0, 1)` 随机数（xorshift64*）。
    fn next_u(rng: &mut u64) -> f32 {
        let mut x = *rng;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        *rng = x;
        let v = x.wrapping_mul(0x2545_F491_4F6C_DD1D);
        ((v >> 40) as f32) / (1u32 << 24) as f32
    }

    fn decode_window(
        codec_step: &mut Session,
        n_vq: usize,
        planar_codes: &[f32],
        window: usize,
    ) -> Result<Vec<f32>, String> {
        let codes_t = Tensor::from_array(([1usize, n_vq, window], planar_codes.to_vec()))
            .map_err(|err| format!("codec codes：{err}"))?;
        let outputs = codec_step
            .run(ort::inputs!["audio_codes" => codes_t])
            .map_err(|err| format!("codec step：{err}"))?;
        let (shape, pcm) = outputs[0]
            .try_extract_tensor::<f32>()
            .map_err(|err| format!("codec pcm：{err}"))?;
        downmix_codec_pcm(shape, pcm)
    }

    fn synthesize_ids(
        &mut self,
        ids: &[i32],
        abort: &Abort<'_>,
        sink: &mut dyn FnMut(&[f32]) -> bool,
    ) -> Result<(), String> {
        if ids.is_empty() {
            return Ok(());
        }
        let ref_frames = self.reference_codes.len() / self.meta.n_vq;
        let overhead = prompt_overhead_rows(&self.meta, ref_frames);
        let prefill_seq = self.core.prefill_seq();
        let max_text_tokens = prefill_seq
            .checked_sub(overhead)
            .map(|budget| budget.min(MAX_TEXT_TOKENS_PER_CHUNK))
            .filter(|&n| n > 0)
            .ok_or_else(|| {
                format!("prompt 模板与参考音色共 {overhead} 行，超出 prefill 容量 {prefill_seq}")
            })?;

        let n_vq = self.meta.n_vq;
        let codec_window = self.codec_window;
        for chunk in ids.chunks(max_text_tokens) {
            if abort.aborted() {
                return Ok(());
            }
            let rows = build_prompt_rows(&self.meta, &self.reference_codes, chunk);
            let rng = &mut self.rng;
            let codec_step = &mut self.codec_step;
            let mut decoder = CodecStreamDecoder::new(codec_window, n_vq);
            let keep_going = self.core.generate_chunk(
                &rows,
                abort,
                &mut || Self::next_u(rng),
                &mut |tokens| {
                    if let Some(pcm) = decoder.push(tokens, |planar, win| {
                        Self::decode_window(codec_step, n_vq, planar, win)
                    })? {
                        return Ok(sink(&pcm));
                    }
                    Ok(true)
                },
            )?;
            if !keep_going || abort.aborted() {
                return Ok(());
            }
            for pcm in
                decoder.finish(|planar, win| Self::decode_window(codec_step, n_vq, planar, win))?
            {
                if abort.aborted() || !sink(&pcm) {
                    return Ok(());
                }
            }
        }
        Ok(())
    }
}

fn audio_row(meta: &Meta, token: i32) -> Vec<i32> {
    let mut line = vec![meta.audio_pad; meta.row_width];
    line[0] = token;
    line
}

/// 从导出元数据解析（`tts_browser_onnx_meta.json` 结构）并在入口校验所有必填正数与模板数组。
fn parse_meta(value: &serde_json::Value) -> Result<Meta, String> {
    let cfg = &value["model_config"];
    let get_pos = |key: &str| -> Result<usize, String> {
        cfg[key]
            .as_u64()
            .filter(|&v| v > 0)
            .map(|v| v as usize)
            .ok_or_else(|| format!("meta 缺或非正 {key}"))
    };
    let get_i = |key: &str| -> Result<i32, String> {
        cfg[key]
            .as_i64()
            .map(|v| v as i32)
            .ok_or_else(|| format!("meta 缺 {key}"))
    };
    let n_vq = get_pos("n_vq")?;
    let templates = &value["prompt_templates"];
    let audio_codebook_size = cfg["audio_codebook_sizes"]
        .as_array()
        .and_then(|a| a.first())
        .and_then(|v| v.as_u64())
        .filter(|&v| v > 0)
        .map(|v| v as usize)
        .ok_or_else(|| "meta 缺或非正 audio_codebook_sizes".to_string())?;
    Ok(Meta {
        n_vq,
        row_width: n_vq + 1,
        hidden_size: get_pos("hidden_size")?,
        audio_start: get_i("audio_start_token_id")?,
        audio_end: get_i("audio_end_token_id")?,
        audio_pad: get_i("audio_pad_token_id")?,
        audio_user_slot: get_i("audio_user_slot_token_id")?,
        audio_assistant_slot: get_i("audio_assistant_slot_token_id")?,
        audio_codebook_size,
        user_prefix: require_int_array(templates, "user_prompt_prefix_token_ids")?,
        after_reference: require_int_array(templates, "user_prompt_after_reference_token_ids")?,
        assistant_prefix: require_int_array(templates, "assistant_prompt_prefix_token_ids")?,
    })
}

fn require_int_array(parent: &serde_json::Value, key: &str) -> Result<Vec<i32>, String> {
    let items = parent[key]
        .as_array()
        .ok_or_else(|| format!("meta prompt_templates 缺 {key}"))?;
    if items.is_empty() {
        return Err(format!("meta prompt_templates.{key} 为空"));
    }
    items
        .iter()
        .map(|v| {
            v.as_i64()
                .map(|n| n as i32)
                .ok_or_else(|| format!("meta prompt_templates.{key} 含非整数项"))
        })
        .collect()
}

impl Synthesizer for MossTts {
    /// MOSS 多语模型保留原始标点：不做英文句末规则改写
    /// （`synth::precondition` 会剥除中文标点，导致韵律丢失）。
    fn prepare_text(&self, text: &str) -> String {
        text.trim().to_string()
    }

    fn sample_rate(&self) -> u32 {
        OUTPUT_SAMPLE_RATE
    }

    fn synthesize(
        &self,
        text: &str,
        _reference: &[f32],
        _ref_rate: u32,
        abort: &Abort<'_>,
        sink: &mut dyn FnMut(&[f32]) -> bool,
    ) -> Result<(), String> {
        let mut state = self
            .state
            .try_borrow_mut()
            .map_err(|_| "MOSS 合成重入（上一句未结束）".to_string())?;
        let ids: Vec<i32> = state
            .tokenizer
            .encode_to_ids(text)
            .map_err(|err| format!("分词失败：{err}"))?
            .into_iter()
            .map(|id| id as i32)
            .collect();
        state.synthesize_ids(&ids, abort, sink)
    }
}

/// 模块级加载入口（main.rs 按 `[tts].engine` 分派）。
#[allow(dead_code)]
pub fn load(
    config: &mozart_core::config::TtsConfig,
    reference: Option<&ReferenceAudio>,
) -> Result<Box<dyn Synthesizer>, String> {
    Ok(Box::new(MossTts::load(config, reference)?))
}

/// 带参考音色编码缓存的模块级加载入口。
pub fn load_with_cache(
    config: &mozart_core::config::TtsConfig,
    reference: Option<&ReferenceAudio>,
    cached_reference_codes: &mut Option<Vec<i32>>,
) -> Result<Box<dyn Synthesizer>, String> {
    Ok(Box::new(MossTts::load_with_cache(
        config,
        reference,
        cached_reference_codes,
    )?))
}

/// 资产探测（目录内四张运行期图 + meta + tokenizer）。
pub fn assets_present(dir: &Path) -> bool {
    dir.join("tts_meta.json").exists()
        && dir.join("prefill.onnx").exists()
        && dir.join("decode.onnx").exists()
        && dir.join("local_fixed_sampled_frame.onnx").exists()
        && dir.join("codec_decode_step.onnx").exists()
        && dir.join("tokenizer.model").exists()
}

/// ORT 动态库解析：显式配置优先，其次环境变量。
pub fn resolve_dylib(configured: &Path) -> PathBuf {
    if !configured.as_os_str().is_empty() {
        return configured.to_path_buf();
    }
    std::env::var_os("ORT_DYLIB_PATH")
        .map(PathBuf::from)
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sample_meta() -> Meta {
        Meta {
            n_vq: 4,
            row_width: 5,
            hidden_size: 8,
            audio_start: 6,
            audio_end: 7,
            audio_pad: 1024,
            audio_user_slot: 8,
            audio_assistant_slot: 9,
            audio_codebook_size: 16,
            user_prefix: vec![4, 10],
            after_reference: vec![20, 21],
            assistant_prefix: vec![5, 30],
        }
    }

    #[test]
    fn downmix_codec_pcm_handles_stereo_and_mono_and_rejects_bad_shape() {
        let stereo = vec![1.0, 2.0, 3.0, 4.0, 3.0, 4.0, 5.0, 6.0];
        let mono = downmix_codec_pcm(&[1, 2, 4], &stereo).unwrap();
        assert_eq!(mono, vec![2.0, 3.0, 4.0, 5.0]);

        let frame_3840 = vec![0.25f32; 2 * CODEC_FRAME_SAMPLES];
        let out = downmix_codec_pcm(&[1, 2, CODEC_FRAME_SAMPLES as i64], &frame_3840).unwrap();
        assert_eq!(out.len(), CODEC_FRAME_SAMPLES);
        assert!((out[0] - 0.25).abs() < 1e-6);

        let mono_in = vec![0.1, -0.2, 0.3];
        assert_eq!(downmix_codec_pcm(&[1, 1, 3], &mono_in).unwrap(), mono_in);

        assert!(downmix_codec_pcm(&[2, 3840], &frame_3840).is_err());
        assert!(downmix_codec_pcm(&[1, 2, 5], &stereo).is_err());
    }

    #[test]
    fn build_prompt_rows_includes_audio_end_and_matches_upstream_layout() {
        let meta = sample_meta();
        let ref_codes = vec![11, 12, 13, 14, 21, 22, 23, 24];
        let text_ids = vec![100, 101];
        let rows = build_prompt_rows(&meta, &ref_codes, &text_ids);
        assert_eq!(rows.len(), prompt_overhead_rows(&meta, 2) + text_ids.len());
        assert_eq!(rows.len(), 13);
        assert_eq!(rows[0], vec![4, 1024, 1024, 1024, 1024]);
        assert_eq!(rows[2], vec![6, 1024, 1024, 1024, 1024]);
        assert_eq!(rows[3], vec![8, 11, 12, 13, 14]);
        assert_eq!(rows[4], vec![8, 21, 22, 23, 24]);
        assert_eq!(rows[5], vec![7, 1024, 1024, 1024, 1024]);
        assert_eq!(rows[8], vec![100, 1024, 1024, 1024, 1024]);
        assert_eq!(rows[12], vec![6, 1024, 1024, 1024, 1024]);
    }

    #[test]
    fn resample_linear_mono_upsamples_24k_to_48k_and_clamps() {
        let src = vec![0.0, 1.0, 0.0];
        let dst = resample_linear_mono(&src, 24_000, 48_000, 100);
        assert_eq!(dst.len(), 6);
        assert!((dst[0] - 0.0).abs() < 1e-6);
        assert!((dst[1] - 0.5).abs() < 1e-6);
        assert!((dst[2] - 1.0).abs() < 1e-6);
        assert!((dst[3] - 0.5).abs() < 1e-6);

        let clamped = resample_linear_mono(&vec![0.5; 100], 48_000, 48_000, 10);
        assert_eq!(clamped.len(), 10);
    }

    #[test]
    fn parse_meta_validates_positive_dims_and_required_templates() {
        let valid = json!({
            "model_config": {
                "n_vq": 16,
                "hidden_size": 768,
                "audio_start_token_id": 6,
                "audio_end_token_id": 7,
                "audio_pad_token_id": 1024,
                "audio_user_slot_token_id": 8,
                "audio_assistant_slot_token_id": 9,
                "audio_codebook_sizes": [1024]
            },
            "prompt_templates": {
                "user_prompt_prefix_token_ids": [4],
                "user_prompt_after_reference_token_ids": [5],
                "assistant_prompt_prefix_token_ids": [6]
            }
        });
        let meta = parse_meta(&valid).unwrap();
        assert_eq!(meta.audio_start, 6);
        assert_eq!(meta.audio_end, 7);
        assert_eq!(meta.row_width, 17);

        let mut zero_vq = valid.clone();
        zero_vq["model_config"]["n_vq"] = json!(0);
        assert!(parse_meta(&zero_vq).is_err());

        let mut bad_tmpl = valid.clone();
        bad_tmpl["prompt_templates"]["user_prompt_prefix_token_ids"] = json!([]);
        assert!(parse_meta(&bad_tmpl).is_err());
    }

    #[test]
    fn load_rejects_unknown_provider() {
        let mut cfg = mozart_core::config::TtsConfig::default();
        cfg.provider = "tensorrt".to_string();
        let err = MossTts::load(&cfg, None).err().unwrap();
        assert!(err.contains("不支持的 provider"), "{err}");
    }

    #[test]
    fn codec_stream_decoder_slides_window_crossfades_and_flushes() {
        // 每次调用输出不同的电平（第 call 次为 call），从而明确区分上一窗的 prev_tail 与当前窗的新起点。
        fn fake_decode(
            seen: &mut Vec<Vec<i32>>,
            planar: &[f32],
            win: usize,
        ) -> Result<Vec<f32>, String> {
            let call_val = (seen.len() + 1) as f32;
            seen.push(planar[..win].iter().map(|&v| v as i32).collect());
            Ok(vec![call_val; win * CODEC_FRAME_SAMPLES])
        }

        let mut dec = CodecStreamDecoder::new(5, 2);
        let mut seen_windows: Vec<Vec<i32>> = Vec::new();
        let mut emitted: Vec<Vec<f32>> = Vec::new();

        for id in 1..=7i32 {
            if let Some(chunk) = dec
                .push(&[id, id * 10], |p, w| fake_decode(&mut seen_windows, p, w))
                .unwrap()
            {
                emitted.push(chunk);
            }
        }
        assert_eq!(emitted.len(), 6);
        emitted.extend(
            dec.finish(|p, w| fake_decode(&mut seen_windows, p, w))
                .unwrap(),
        );
        assert_eq!(emitted.len(), 7);
        assert_eq!(
            seen_windows,
            vec![
                vec![1, 2, 0, 0, 0],
                vec![1, 2, 3, 0, 0],
                vec![1, 2, 3, 4, 0],
                vec![1, 2, 3, 4, 5],
                vec![2, 3, 4, 5, 6],
                vec![3, 4, 5, 6, 7],
                vec![4, 5, 6, 7, 0],
            ]
        );
        // 帧 0 无前置淡变，整帧为第 1 次解码值 1.0。
        assert!((emitted[0][0] - 1.0).abs() < 1e-6);
        // 帧 1 前 192 样本须从 prev_tail(1.0) 线性过渡到当前窗值(2.0)，验证起点/中点/终点与淡变外。
        assert!((emitted[1][0] - 1.0).abs() < 1e-6);
        let mid = CODEC_XFADE_SAMPLES / 2;
        let expected_mid = 1.0 + (mid as f32 / (CODEC_XFADE_SAMPLES - 1) as f32);
        assert!((emitted[1][mid] - expected_mid).abs() < 1e-5);
        assert!((emitted[1][CODEC_XFADE_SAMPLES - 1] - 2.0).abs() < 1e-6);
        assert!((emitted[1][CODEC_XFADE_SAMPLES] - 2.0).abs() < 1e-6);

        // 单帧语音可在 finish 时正常刷出。
        let mut single = CodecStreamDecoder::new(5, 2);
        let mut seen1 = Vec::new();
        assert!(single
            .push(&[42, 0], |p, w| fake_decode(&mut seen1, p, w))
            .unwrap()
            .is_none());
        let flushed = single
            .finish(|p, w| fake_decode(&mut seen1, p, w))
            .unwrap();
        assert_eq!(flushed.len(), 1);
        assert_eq!(seen1, vec![vec![42, 0, 0, 0, 0]]);

        // 失败回滚：push 报错后滑窗长度不越界，后续重试不 panic。
        let mut err_dec = CodecStreamDecoder::new(2, 2);
        assert!(err_dec.push(&[1, 0], |_, _| Ok(vec![])).unwrap().is_none());
        assert!(err_dec
            .push(&[2, 0], |_, _| Err("boom".to_string()))
            .is_err());
        let mut seen_retry = Vec::new();
        let recovered = err_dec
            .push(&[3, 0], |p, w| fake_decode(&mut seen_retry, p, w))
            .unwrap()
            .unwrap();
        assert_eq!(recovered.len(), CODEC_FRAME_SAMPLES);
        assert_eq!(seen_retry, vec![vec![1, 3]]);

        // 兼容旧单帧窗口（window=1）直出且 finish 为空。
        let mut legacy = CodecStreamDecoder::new(1, 2);
        let mut seen_leg = Vec::new();
        let out = legacy
            .push(&[7, 0], |p, w| fake_decode(&mut seen_leg, p, w))
            .unwrap()
            .unwrap();
        assert_eq!(out.len(), CODEC_FRAME_SAMPLES);
        assert!(legacy
            .finish(|p, w| fake_decode(&mut seen_leg, p, w))
            .unwrap()
            .is_empty());
    }
}
