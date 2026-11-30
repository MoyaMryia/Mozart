//! MOSS-TTS-Nano ONNX 合成后端（SPEC-05 步骤 7）。
//!
//! 纯 Rust：分词用 `sentencepiece-rs`（与 Python sentencepiece 逐 id 对拍通过），
//! 推理用 `ort`（load-dynamic），六图编排：
//! - `prefill.onnx`：文本 + 参考音色 → 全局 hidden；
//! - `local_fixed_sampled_frame.onnx`：融合采样 → 帧 token（[1, n_vq]）；
//! - `decode.onnx`：逐帧全局步进（`past_valid_lengths` 维护逻辑长度）；
//! - `codec_decode_step.onnx`：每帧 16 token → 3840 样本 @48 kHz 双声道。
//!
//! 与 PocketTTS 并列，由 `[tts].engine = "moss"` 选择。协议细节与数值基线见
//! `reports/cosyvoice-onnx-probe-20261129`（第五~十四轮）。

use std::cell::RefCell;
use std::path::{Path, PathBuf};

use ort::session::Session;
use ort::value::Tensor;
use sentencepiece_rs::SentencePieceProcessor;

use crate::ffi::Synthesizer;
use crate::state::Abort;

/// 原生采样率（codec 输出 48 kHz 双声道）。
const SAMPLE_RATE: u32 = 48_000;
/// 单句最大帧数（12.5 帧/秒 → 20 s 音频上限）。
const MAX_FRAMES: usize = 250;
/// 参考音色 prompt 行数上限。
const PROMPT_ROWS: usize = 100;
/// 采样随机数生成器状态初值（xorshift，逐帧变化；与 numpy 序列不逐位对齐，
/// 但保证采样分布正确；逐位对拍需要复制 numpy 的 PCG64，列为后续项）。
const SAMPLE_SEED: u64 = 0x9E37_79B9_7F4A_7C15;

pub struct MossTts {
    state: RefCell<State>,
}

struct State {
    prefill: Session,
    decode: Session,
    frame: Session,
    codec_step: Session,
    tokenizer: SentencePieceProcessor,
    meta: Meta,
    /// 参考音色语音 token（n_vq 的整数倍；空表示无参考音色）。
    reference_codes: Vec<i32>,
    /// 当前句已步进的帧数（past_valid_lengths 增量）。
    frame_done: i32,
    /// 全局 KV 缓冲（past/present 各 n_layers 组，形状 [1, cap, heads, dim]）。
    kv: Option<KvBuffers>,
    /// 采样随机数状态（xorshift64）。
    rng: u64,
}

/// decode 图的 past/present 缓冲（compact 协议：past 定长，present = past + 1）。
struct KvBuffers {
    layers: usize,
    heads: usize,
    head_dim: usize,
    capacity: usize,
    /// 当前 past（有效前缀在 [0, valid)，其余为零）。
    past: Vec<Vec<f32>>,      // [layer*2 + (0=key,1=value)][1*cap*heads*dim]
    /// present 输出缓冲（cap + 1）。
    present: Vec<Vec<f32>>,
}

struct Meta {
    n_vq: usize,
    row_width: usize,
    hidden_size: usize,
    audio_start: i32,
    audio_pad: i32,
    audio_user_slot: i32,
    audio_assistant_slot: i32,
    audio_codebook_size: usize,
    /// prefill 静态输入序列长度（导出图定长，不足填充）。
    prefill_seq: usize,
    /// decode 静态 past 容量（compact 协议）。
    past_capacity: usize,
    /// KV 层数/头数/头维（从 decode past 形状解析）。
    kv_layers: usize,
    kv_heads: usize,
    kv_head_dim: usize,
    user_prefix: Vec<i32>,
    after_reference: Vec<i32>,
    assistant_prefix: Vec<i32>,
}

impl MossTts {
    /// 按 `[tts]` 配置加载：`moss_dir` 需含四张 onnx + `tts_meta.json` + `tokenizer.model`。
    /// `reference` 为参考音色 PCM（当前版本未启用克隆，保留形参以对齐调用方）。
    pub fn load(
        config: &mozart_core::config::TtsConfig,
        _reference: Option<&crate::synth::ReferenceAudio>,
    ) -> Result<Self, String> {
        let dir = config.moss_dir.as_path();
        if !assets_present(dir) {
            return Err(format!(
                "MOSS 资产缺失（需 prefill/decode/local_fixed_sampled_frame/codec_decode_step + tts_meta.json + tokenizer.model）：{}",
                dir.display()
            ));
        }
        let dylib = resolve_dylib(&config.ort_dylib);
        let threads = config.threads;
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

        let open = |name: &str| -> Result<Session, String> {
            let path = dir.join(name);
            if !path.exists() {
                return Err(format!("MOSS 资产缺失：{}", path.display()));
            }
            Session::builder()
                .and_then(|b| {
                    b.with_optimization_level(
                        ort::session::builder::GraphOptimizationLevel::Level3,
                    )
                })
                .and_then(|b| b.with_intra_threads(threads as usize))
                .and_then(|b| b.commit_from_file(path.display().to_string()))
                .map_err(|err| format!("加载 {}：{err}", path.display()))
        };
        Ok(Self {
            state: RefCell::new(State {
                prefill: open("prefill.onnx")?,
                decode: open("decode.onnx")?,
                frame: open("local_fixed_sampled_frame.onnx")?,
                codec_step: open("codec_decode_step.onnx")?,
                tokenizer,
                meta,
                reference_codes: Vec::new(),
                frame_done: 0,
                kv: None,
                rng: SAMPLE_SEED,
            }),
        })
    }

    /// 设置参考音色 token（由 codec encode 离线得到）。空串表示用默认音色。
    pub fn set_reference_codes(&mut self, codes: Vec<i32>) -> Result<(), String> {
        let n_vq = self.state.borrow().meta.n_vq;
        if !codes.is_empty() && codes.len() % n_vq != 0 {
            return Err(format!(
                "参考音色 token 数 {} 不是码本层数 {n_vq} 的整数倍",
                codes.len()
            ));
        }
        self.state.borrow_mut().reference_codes = codes;
        Ok(())
    }
}

impl State {
    /// 下一个 [0, 1) 随机数（xorshift64*）。
    fn next_u(&mut self) -> f32 {
        let mut x = self.rng;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.rng = x;
        let v = x.wrapping_mul(0x2545_F491_4F6C_DD1D);
        ((v >> 40) as f32) / (1u32 << 24) as f32
    }

    /// 文本行（每 token 一行：首列 token，其余 pad）。
    fn text_rows(&self, ids: &[i32]) -> Vec<Vec<i32>> {
        ids.iter()
            .map(|id| {
                let mut line = vec![self.meta.audio_pad; self.meta.row_width];
                line[0] = *id;
                line
            })
            .collect()
    }

    /// 参考音色行（每帧一行：首列 user slot，后 n_vq 列码）。
    fn reference_rows(&self) -> Vec<Vec<i32>> {
        let frames = (self.reference_codes.len() / self.meta.n_vq).min(PROMPT_ROWS);
        (0..frames)
            .map(|row| {
                let mut line = vec![self.meta.audio_pad; self.meta.row_width];
                line[0] = self.meta.audio_user_slot;
                for ch in 0..self.meta.n_vq {
                    line[ch + 1] = self.reference_codes[row * self.meta.n_vq + ch];
                }
                line
            })
            .collect()
    }

    /// 单句流式合成：文本 → 帧 token → codec 逐帧 → sink。
    fn synthesize_ids(
        &mut self,
        ids: &[i32],
        abort: &Abort<'_>,
        sink: &mut dyn FnMut(&[f32]) -> bool,
    ) -> Result<(), String> {
        if ids.is_empty() {
            return Ok(());
        }
        self.frame_done = 0;
        let mut rows = self.text_rows(&self.meta.user_prefix);
        rows.push(audio_row(&self.meta, self.meta.audio_start));
        rows.extend(self.reference_rows());
        rows.extend(self.text_rows(&self.meta.after_reference));
        rows.extend(self.text_rows(ids));
        rows.extend(self.text_rows(&self.meta.assistant_prefix));
        rows.push(audio_row(&self.meta, self.meta.audio_start));

        let seq = rows.len();
        if seq > self.meta.prefill_seq {
            return Err(format!(
                "输入序列 {seq} 超过 prefill 静态容量 {}（文本过长）",
                self.meta.prefill_seq
            ));
        }
        // 静态图定长：尾部补 pad 行，attention_mask 置零（与 Python 基准口径一致）。
        let mut flat = Vec::with_capacity(self.meta.prefill_seq * self.meta.row_width);
        for row in &rows {
            flat.extend_from_slice(row);
        }
        let pad_row = vec![self.meta.audio_pad; self.meta.row_width];
        for _ in seq..self.meta.prefill_seq {
            flat.extend_from_slice(&pad_row);
        }
        let mut mask_values = vec![1i32; seq];
        mask_values.resize(self.meta.prefill_seq, 0);
        let input_ids =
            Tensor::from_array(([1usize, self.meta.prefill_seq, self.meta.row_width], flat))
                .map_err(|err| format!("input_ids 张量：{err}"))?;
        let mask = Tensor::from_array(([1usize, self.meta.prefill_seq], mask_values))
            .map_err(|err| format!("attention_mask 张量：{err}"))?;
        let hidden_size = self.meta.hidden_size;
        let cap = self.meta.past_capacity;
        let mut kv = KvBuffers {
            layers: self.meta.kv_layers,
            heads: self.meta.kv_heads,
            head_dim: self.meta.kv_head_dim,
            capacity: cap,
            past: Vec::new(),
            present: Vec::new(),
        };
        let elem = kv.heads * kv.head_dim;
        let mut global_hidden: Vec<f32> = {
            let outputs = self
                .prefill
                .run(ort::inputs!["input_ids" => input_ids, "attention_mask" => mask])
                .map_err(|err| format!("prefill：{err}"))?;
            let (_, hidden) = outputs[0]
                .try_extract_tensor::<f32>()
                .map_err(|err| format!("prefill hidden：{err}"))?;
            // compact 协议：prefill 的 hidden 取**最后一个有效行**，不是第 0 行。
            let last_row = seq.saturating_sub(1);
            let hidden_vec =
                hidden[last_row * hidden_size..(last_row + 1) * hidden_size].to_vec();
            // prefill 输出 present KV：写入 past 缓冲（有效前缀在头部，其余补零）
            for layer in 0..kv.layers {
                for (kind_idx, kind) in ["key", "value"].iter().enumerate() {
                    let out_idx = 1 + layer * 2 + kind_idx;
                    let (shape, data) = outputs[out_idx]
                        .try_extract_tensor::<f32>()
                        .map_err(|err| format!("present {kind}_{layer}：{err}"))?;
                    let frames = shape[1] as usize;
                    let mut buf = vec![0f32; cap * elem];
                    let copy_frames = frames.min(cap);
                    buf[..copy_frames * elem]
                        .copy_from_slice(&data[..copy_frames * elem]);
                    kv.past.push(buf);
                    kv.present.push(vec![0f32; (cap + 1) * elem]);
                }
            }
            hidden_vec
        };
        self.kv = Some(kv);

        let mut seen: Vec<Vec<u8>> =
            vec![vec![0u8; self.meta.audio_codebook_size]; self.meta.n_vq];
        for total_frames in 0..MAX_FRAMES {
            if abort.aborted() {
                return Ok(());
            }
            let (cont, frame_tokens) = self.sample_frame(&global_hidden, &mut seen)?;
            if std::env::var_os("MOSS_DEBUG").is_some() {
                eprintln!(
                    "frame {total_frames}: cont={cont} tokens={:?} hidden0={:.4}",
                    &frame_tokens[..frame_tokens.len().min(4)],
                    global_hidden.first().copied().unwrap_or(0.0)
                );
            }
            if !cont {
                break;
            }
            let pcm = self.decode_frame(&frame_tokens)?;
            if !pcm.is_empty() && !sink(&pcm) {
                return Ok(());
            }
            global_hidden = self.step_global(&frame_tokens, initial_valid(&rows))?;
            let _ = total_frames;
        }
        Ok(())
    }

    /// 融合采样帧图 → (是否继续, 帧 token)。
    fn sample_frame(
        &mut self,
        global_hidden: &[f32],
        seen: &mut [Vec<u8>],
    ) -> Result<(bool, Vec<i32>), String> {
        let mut rep_mask = vec![0i32; self.meta.n_vq * self.meta.audio_codebook_size];
        for (ch, seen_ch) in seen.iter().enumerate() {
            for (tok, flag) in seen_ch.iter().enumerate() {
                if *flag != 0 {
                    rep_mask[ch * self.meta.audio_codebook_size + tok] = 1;
                }
            }
        }
        let hidden_t =
            Tensor::from_array(([1usize, self.meta.hidden_size], global_hidden.to_vec()))
                .map_err(|err| format!("frame hidden：{err}"))?;
        let mask_t = Tensor::from_array((
            [1usize, self.meta.n_vq, self.meta.audio_codebook_size],
            rep_mask,
        ))
        .map_err(|err| format!("frame mask：{err}"))?;
        let asst = self.next_u();
        let audio_vals: Vec<f32> = (0..self.meta.n_vq).map(|_| self.next_u()).collect();
        let asst_u = Tensor::from_array(([1usize], vec![asst]))
            .map_err(|err| format!("assistant_random_u：{err}"))?;
        let audio_u = Tensor::from_array(([1usize, self.meta.n_vq], audio_vals))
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
        let frame_tokens: Vec<i32> = tokens[..self.meta.n_vq].to_vec();
        for (ch, tok) in frame_tokens.iter().enumerate() {
            if *tok >= 0 && (*tok as usize) < self.meta.audio_codebook_size {
                seen[ch][*tok as usize] = 1;
            }
        }
        Ok((true, frame_tokens))
    }

    /// codec 单帧 → 48 kHz 单声道（双声道下混）。
    fn decode_frame(&mut self, frame_tokens: &[i32]) -> Result<Vec<f32>, String> {
        let codes: Vec<f32> = frame_tokens.iter().map(|t| *t as f32).collect();
        let codes_t = Tensor::from_array(([1usize, self.meta.n_vq, 1usize], codes))
            .map_err(|err| format!("codec codes：{err}"))?;
        let outputs = self
            .codec_step
            .run(ort::inputs!["audio_codes" => codes_t])
            .map_err(|err| format!("codec step：{err}"))?;
        let (shape, pcm) = outputs[0]
            .try_extract_tensor::<f32>()
            .map_err(|err| format!("codec pcm：{err}"))?;
        let channels = shape.last().copied().unwrap_or(1).max(1) as usize;
        let samples = pcm.len() / channels;
        if channels == 1 {
            Ok(pcm[..samples].to_vec())
        } else {
            Ok((0..samples)
                .map(|i| (0..channels).map(|c| pcm[c * samples + i]).sum::<f32>() / channels as f32)
                .collect())
        }
    }

    /// 全局步进：本帧 token + KV past 喂 decode，写回 present 后滚动 past。
    /// compact 协议：past 容量固定，新 K/V 落物理末槽，有效前缀由
    /// `past_valid_lengths` 指示；present 尾行即新帧。
    fn step_global(&mut self, frame_tokens: &[i32], base_valid: i32) -> Result<Vec<f32>, String> {
        let mut row = vec![self.meta.audio_pad; self.meta.row_width];
        row[0] = self.meta.audio_assistant_slot;
        for (i, tok) in frame_tokens.iter().enumerate() {
            row[i + 1] = *tok;
        }
        let input_ids = Tensor::from_array(([1usize, 1usize, self.meta.row_width], row))
            .map_err(|err| format!("decode ids：{err}"))?;
        let valid = base_valid + self.frame_done;
        if valid < 0 || valid as usize >= self.meta.past_capacity {
            return Err(format!(
                "past 超容量 {}（句过长）",
                self.meta.past_capacity
            ));
        }
        self.frame_done += 1;
        let valid_t = Tensor::from_array(([1usize], vec![valid]))
            .map_err(|err| format!("decode valid：{err}"))?;

        let kv = self
            .kv
            .as_mut()
            .ok_or_else(|| "KV 缓冲未初始化（prefill 未执行）".to_string())?;
        let elem = kv.heads * kv.head_dim;
        let cap = kv.capacity;
        // 组装 feeds：input_ids/valid + 32 组 past
        let mut past_tensors = Vec::with_capacity(kv.layers * 2);
        for buf in kv.past.iter() {
            past_tensors.push(
                Tensor::from_array(([1usize, cap, kv.heads, kv.head_dim], buf.clone()))
                    .map_err(|err| format!("past 张量：{err}"))?,
            );
        }
        let mut feeds: Vec<(std::borrow::Cow<'_, str>, ort::session::SessionInputValue<'_>)> =
            vec![
                ("input_ids".into(), input_ids.into()),
                ("past_valid_lengths".into(), valid_t.into()),
            ];
        let mut names = Vec::new();
        for layer in 0..kv.layers {
            for kind in ["key", "value"] {
                names.push(format!("past_{kind}_{layer}"));
            }
        }
        for (name, tensor) in names.iter().zip(past_tensors) {
            feeds.push((name.as_str().into(), tensor.into()));
        }
        let outputs = self
            .decode
            .run(feeds)
            .map_err(|err| format!("decode：{err}"))?;
        let (_, hidden) = outputs[0]
            .try_extract_tensor::<f32>()
            .map_err(|err| format!("decode hidden：{err}"))?;
        let next_hidden = hidden[..self.meta.hidden_size].to_vec();
        // compact 协议：present 的**末槽**承载本帧新 K/V，写回 past 的逻辑位置
        // (valid + step)。不整体滚动——有效前缀由 past_valid_lengths 界定。
        let elem = kv.heads * kv.head_dim;
        let cap = kv.capacity;
        let write_pos = (base_valid + self.frame_done - 1) as usize;
        if write_pos < cap {
            for (idx, _layer) in (0..kv.layers).enumerate() {
                for (kind_idx, kind) in ["key", "value"].iter().enumerate() {
                    let out_idx = 1 + idx * 2 + kind_idx;
                    let (_, present) = outputs[out_idx]
                        .try_extract_tensor::<f32>()
                        .map_err(|err| format!("present {kind}_{idx}：{err}"))?;
                    // present 形状 [1, cap+1, heads, dim]；末槽偏移 = cap * elem
                    let src = &present[cap * elem..(cap + 1) * elem];
                    let target = &mut kv.past[idx * 2 + kind_idx];
                    target[write_pos * elem..(write_pos + 1) * elem].copy_from_slice(src);
                }
            }
        }
        Ok(next_hidden)
    }
}

fn audio_row(meta: &Meta, token: i32) -> Vec<i32> {
    let mut line = vec![meta.audio_pad; meta.row_width];
    line[0] = token;
    line
}

fn initial_valid(rows: &[Vec<i32>]) -> i32 {
    rows.len() as i32
}

/// 从导出元数据解析（`tts_browser_onnx_meta.json` 结构）。
fn parse_meta(value: &serde_json::Value) -> Result<Meta, String> {
    let cfg = &value["model_config"];
    let get_u = |key: &str| -> Result<usize, String> {
        cfg[key]
            .as_u64()
            .map(|v| v as usize)
            .ok_or_else(|| format!("meta 缺 {key}"))
    };
    let get_i = |key: &str| -> Result<i32, String> {
        cfg[key]
            .as_i64()
            .map(|v| v as i32)
            .ok_or_else(|| format!("meta 缺 {key}"))
    };
    let n_vq = get_u("n_vq")?;
    let templates = &value["prompt_templates"];
    Ok(Meta {
        n_vq,
        row_width: n_vq + 1,
        hidden_size: get_u("hidden_size")?,
        audio_start: get_i("audio_start_token_id")?,
        audio_pad: get_i("audio_pad_token_id")?,
        audio_user_slot: get_i("audio_user_slot_token_id")?,
        audio_assistant_slot: get_i("audio_assistant_slot_token_id")?,
        audio_codebook_size: cfg["audio_codebook_sizes"]
            .as_array()
            .and_then(|a| a.first())
            .and_then(|v| v.as_u64())
            .map(|v| v as usize)
            .ok_or_else(|| "meta 缺 audio_codebook_sizes".to_string())?,
        prefill_seq: static_dim(value, "prefill", 1).unwrap_or(256),
        past_capacity: static_dim(value, "decode_past", 1).unwrap_or(496),
        kv_layers: static_dim(value, "decode_past", 3).map(|_| count_kv_layers(value)).unwrap_or(12),
        kv_heads: static_dim(value, "decode_past", 2).unwrap_or(12),
        kv_head_dim: static_dim(value, "decode_past", 3).unwrap_or(64),
        user_prefix: int_array(&templates["user_prompt_prefix_token_ids"]),
        after_reference: int_array(&templates["user_prompt_after_reference_token_ids"]),
        assistant_prefix: int_array(&templates["assistant_prompt_prefix_token_ids"]),
    })
}

/// 从导出 meta 的 `onnx.static_dims` 读静态维度（缺失时用调用方默认）。
fn static_dim(value: &serde_json::Value, graph: &str, axis: usize) -> Option<usize> {
    value["onnx"]["static_dims"][graph]
        .as_array()
        .and_then(|dims| dims.get(axis))
        .and_then(|v| v.as_u64())
        .map(|v| v as usize)
}

/// KV 层数：prefill 输出中 present_key_* 的数量。
fn count_kv_layers(value: &serde_json::Value) -> usize {
    value["onnx"]["prefill_output_names"]
        .as_array()
        .map(|names| {
            names
                .iter()
                .filter_map(|n| n.as_str())
                .filter(|n| n.starts_with("present_key_"))
                .count()
        })
        .unwrap_or(12)
}

fn int_array(value: &serde_json::Value) -> Vec<i32> {
    value
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|v| v.as_i64())
                .map(|v| v as i32)
                .collect()
        })
        .unwrap_or_default()
}

impl Synthesizer for MossTts {
    /// MOSS 多语模型保留原始标点：不做英文句末规则改写
    /// （`synth::precondition` 会剥除中文标点，导致韵律丢失）。
    fn prepare_text(&self, text: &str) -> String {
        text.trim().to_string()
    }

    fn sample_rate(&self) -> u32 {
        SAMPLE_RATE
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
pub fn load(
    config: &mozart_core::config::TtsConfig,
    reference: Option<&crate::synth::ReferenceAudio>,
) -> Result<Box<dyn Synthesizer>, String> {
    Ok(Box::new(MossTts::load(config, reference)?))
}

/// 资产探测（目录内四图 + meta + tokenizer）。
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
