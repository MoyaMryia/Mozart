//! Smart Turn v3 语义完结判定（SPEC-05 步骤 4）。
//!
//! whisper 80 mel 特征（金标滤波器组 + 440 Hz 校验向量，`asr/fixtures/`）+
//! ort 推理：utterance 尾部 8 s 音频 → 完结概率。模型缺省时返回 Err 优雅降级
//! （decoder 回退静音上限强切）。判别力基线见
//! `reports/language-si-probe-20261129`：真实 utterance 抽样 8 例 7 例判定正确。

use std::path::{Path, PathBuf};

use ort::value::Tensor;


const WINDOW_SAMPLES: usize = 128_000; // 8 s @16 kHz → 800 帧 @100 fps
const N_FFT: usize = 400;
const HOP: usize = 160;
const STFT_BINS: usize = N_FFT / 2 + 1;
const MEL_BINS: usize = 80;
const FEATURE_FRAMES: usize = WINDOW_SAMPLES / HOP; // 800
const LOG10_EPS: f32 = 1e-10;
const PEAK_MARGIN: f32 = 8.0;
/// ort 动态库环境变量（load-dynamic 模式必需）。
pub const ORT_DYLIB_ENV: &str = "ORT_DYLIB_PATH";

/// Smart Turn 推理器。decoder 单线程持有，非 Send 要求场景。
pub struct SmartTurn {
    session: ort::session::Session,
    filters: Vec<f32>, // [MEL_BINS * STFT_BINS] 行主序（金标导出）
    window: Vec<f32>,  // periodic hann
    input_name: String,
}

impl SmartTurn {
    /// 模型目录布局：`model_quantized.onnx` + `mel_filters_80.bin`。
    /// `dylib_path` 为 load-dynamic 的 ORT 动态库；缺失时 ort 走进程内默认解析。
    pub fn load(model_dir: &Path, dylib_path: Option<&Path>) -> Result<Self, String> {
        let model_path = model_dir.join("model_quantized.onnx");
        let filters_path = model_dir.join("mel_filters_80.bin");
        if !model_path.exists() || !filters_path.exists() {
            return Err(format!(
                "smart turn 资产缺失：{} / {}",
                model_path.display(),
                filters_path.display()
            ));
        }
        let filters = read_f32_bin(&filters_path, MEL_BINS * STFT_BINS)?;
        let window: Vec<f32> = (0..N_FFT)
            .map(|i| 0.5 - 0.5 * (std::f32::consts::TAU * i as f32 / N_FFT as f32).cos())
            .collect();

        if let Some(dylib) = dylib_path.filter(|p| p.exists()) {
            ort::init_from(dylib.display().to_string())
                .commit()
                .map_err(|err| format!("ort dylib {}：{err}", dylib.display()))?;
        }
        let session = ort::session::Session::builder()
            .and_then(|b| b.with_optimization_level(ort::session::builder::GraphOptimizationLevel::Level3))
            .and_then(|b| b.with_intra_threads(2))
            .and_then(|b| b.commit_from_file(model_path.display().to_string()))
            .map_err(|err| format!("ort 加载 {}：{err}", model_path.display()))?;
        let input_name = session
            .inputs
            .iter()
            .next()
            .map(|input| input.name.to_string())
            .ok_or_else(|| "smart turn 模型无输入".to_string())?;
        Ok(Self { session, filters, window, input_name })
    }

    /// utterance 尾部（≤8 s，不足补静音）→ 完结概率 [0, 1]。
    pub fn complete_probability(&mut self, tail: &[f32]) -> Result<f32, String> {
        let mut windowed = if tail.len() >= WINDOW_SAMPLES {
            tail[tail.len() - WINDOW_SAMPLES..].to_vec()
        } else {
            let mut padded = vec![0f32; WINDOW_SAMPLES];
            padded[WINDOW_SAMPLES - tail.len()..].copy_from_slice(tail);
            padded
        };
        let mel = Self::log_mel(&mut windowed, &self.filters, &self.window);
        let tensor = Tensor::from_array(([1_usize, MEL_BINS, FEATURE_FRAMES], mel))
            .map_err(|err| format!("mel 张量：{err}"))?;
        let outputs = self
            .session
            .run(ort::inputs![self.input_name.as_str() => tensor])
            .map_err(|err| format!("ort run：{err}"))?;
        let (_, logits) = outputs[0]
            .try_extract_tensor::<f32>()
            .map_err(|err| format!("ort logits：{err}"))?;
        let raw = logits.first().copied().unwrap_or(0.0);
        Ok(1.0 / (1.0 + (-raw).exp()))
    }

    /// whisper log-mel：center 反射填充 → hann STFT → 功率谱 → 金标滤波器组 →
    /// log10 夹紧 → 全局峰值归一化（(x+4)/4）→ [MEL_BINS, 800]。
    fn log_mel(windowed: &mut [f32], filters: &[f32], window: &[f32]) -> Vec<f32> {
        // center=True：两端各反射填充 N_FFT/2
        let mut padded = vec![0f32; windowed.len() + 2 * (N_FFT / 2)];
        reflect_pad(windowed, N_FFT / 2, &mut padded);
        // whisper 帧数 = 输入长度 / HOP（center 填充不增加帧数）：1 s → 100 帧。
        let frames = ((padded.len() - N_FFT) / HOP).max(1) + 1;
        let frames = frames.min(windowed.len() / HOP).max(1);
        let mut spec = vec![0f32; frames * MEL_BINS];
        // DFT 基（实输入，k = 0..=N_FFT/2）
        let mut basis_r = vec![0f32; STFT_BINS * N_FFT];
        let mut basis_i = vec![0f32; STFT_BINS * N_FFT];
        for k in 0..STFT_BINS {
            for i in 0..N_FFT {
                let angle = std::f32::consts::TAU * k as f32 * i as f32 / N_FFT as f32;
                basis_r[k * N_FFT + i] = angle.cos();
                basis_i[k * N_FFT + i] = -angle.sin();
            }
        }
        for frame in 0..frames {
            let start = frame * HOP;
            let mut row = vec![0f32; STFT_BINS];
            for k in 0..STFT_BINS {
                let mut re = 0f32;
                let mut im = 0f32;
                for i in 0..N_FFT {
                    let sample = padded[start + i] * window[i];
                    re += sample * basis_r[k * N_FFT + i];
                    im += sample * basis_i[k * N_FFT + i];
                }
                row[k] = re * re + im * im;
            }
            // 滤波器组点积
            for m in 0..MEL_BINS {
                let f_row = &filters[m * STFT_BINS..(m + 1) * STFT_BINS];
                let mut acc = 0f32;
                for f in 0..STFT_BINS {
                    acc += f_row[f] * row[f];
                }
                spec[frame * MEL_BINS + m] = acc;
            }
        }
        // whisper 归一化：log10(clamp) → max-8 下限 → (x+4)/4，
        // 输出转 [MEL_BINS, frames]（bin 主序，与模型输入一致）。
        let mut max_log = f32::NEG_INFINITY;
        for value in &mut spec {
            *value = (*value).max(LOG10_EPS).log10();
            max_log = max_log.max(*value);
        }
        let mut out = vec![0f32; frames * MEL_BINS];
        for frame in 0..frames {
            for m in 0..MEL_BINS {
                let v = spec[frame * MEL_BINS + m];
                let v = v.max(max_log - PEAK_MARGIN);
                out[m * frames + frame] = (v + 4.0) / 4.0;
            }
        }
        out
    }
}

/// 测试入口：复用生产 log-mel 实现（金标对拍用）。
#[cfg(test)]
pub fn log_mel_for_test(
    signal: &mut [f32],
    filters: &[f32],
    mel_bins: usize,
    n_fft: usize,
    hop: usize,
    _window_samples: usize,
) -> Vec<f32> {
    assert_eq!(mel_bins, MEL_BINS);
    assert_eq!(n_fft, N_FFT);
    assert_eq!(hop, HOP);
    let window: Vec<f32> = (0..N_FFT)
        .map(|i| 0.5 - 0.5 * (std::f32::consts::TAU * i as f32 / N_FFT as f32).cos())
        .collect();
    SmartTurn::log_mel(signal, filters, &window)
}

fn read_f32_bin(path: &Path, expected: usize) -> Result<Vec<f32>, String> {
    let bytes = std::fs::read(path).map_err(|err| format!("读 {}：{err}", path.display()))?;
    if bytes.len() != expected * 4 {
        return Err(format!(
            "{} 尺寸不符：{} B，期望 {} B",
            path.display(),
            bytes.len(),
            expected * 4
        ));
    }
    Ok(bytes
        .chunks_exact(4)
        .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .collect())
}

/// 反射填充（torch.stft center=True 的 reflect 口径，端点值不重复）。
fn reflect_pad(src: &[f32], pad: usize, dst: &mut [f32]) {
    let n = src.len();
    for i in 0..pad {
        let left = src[pad - i.min(n - 1)];
        dst[i] = left;
    }
    dst[pad..pad + n].copy_from_slice(src);
    for i in 0..pad {
        let idx = n - 2 - (i % (n - 1).max(1));
        dst[pad + n + i] = src[idx.min(n - 1)];
    }
}

/// 模型目录约定：`asr.model_dir` 的同级 `smart-turn-v3/`。
pub fn default_model_dir(model_dir: &Path) -> PathBuf {
    model_dir.parent().unwrap_or(model_dir).join("smart-turn-v3")
}

/// ORT 动态库默认探测：环境变量优先，其次本地已知路径。
pub fn default_dylib() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os(ORT_DYLIB_ENV) {
        return Some(PathBuf::from(path));
    }
    let candidates = [
        "/home/moyamryia/.local/lib/python3.10/site-packages/onnxruntime/capi/libonnxruntime.so",
        "/home/moyamryia/mozart-toolkit/cosy-env/lib/python3.12/site-packages/onnxruntime/capi/libonnxruntime.so",
    ];
    candidates.iter().map(PathBuf::from).find(|p| p.exists())
}
