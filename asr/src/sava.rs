//! Inworld SAVA 流式 ONNX：每 40 ms 更新一次模型状态，取当前帧的轮次结束概率。

use mozart_core::INPUT_SAMPLES;
use ort::session::{builder::GraphOptimizationLevel, Session, SessionInputValue};
use ort::tensor::TensorElementType;
use ort::value::{DynValue, Tensor, TensorRef, ValueType};
use std::path::{Path, PathBuf};

const PCM: &str = "pcm";
const TURN: &str = "turn";
// SAVA 固定接收 16 kHz 单声道的 40 ms 帧；ASR 输入帧为 20 ms。
const SAVA_SAMPLES: usize = 2 * INPUT_SAMPLES;

struct Cache {
    input: String,
    output: String,
    initial: DynValue,
    value: Option<DynValue>,
}

pub(crate) struct Sava {
    session: Session,
    caches: Vec<Cache>,
    pending: Option<[f32; INPUT_SAMPLES]>,
}

pub(crate) fn model_path(asr_dir: &Path) -> PathBuf {
    asr_dir
        .parent()
        .unwrap_or(asr_dir)
        .join("sava/sava_streaming_int8.onnx")
}

/// 40 ms 轮次概率源。生产实现是 `Sava`；测试注入脚本化概率以驱动切句状态机。
pub(crate) trait TurnModel: Send {
    /// 推进一帧；每两次 20 ms 调用完成一次 40 ms 推理，返回该模型帧的列 0 概率。
    fn push(&mut self, frame: &[f32; INPUT_SAMPLES]) -> Result<Option<f32>, String>;
    /// 清空模型状态与未凑齐的半帧。
    fn reset(&mut self);
}

impl TurnModel for Sava {
    fn push(&mut self, frame: &[f32; INPUT_SAMPLES]) -> Result<Option<f32>, String> {
        Sava::push(self, frame)
    }

    fn reset(&mut self) {
        Sava::reset(self)
    }
}

impl Sava {
    pub fn load(path: &Path, dylib: &Path) -> Result<Self, String> {
        if !dylib.is_file() {
            return Err(format!("ORT_DYLIB_PATH 不是文件：{}", dylib.display()));
        }
        ort::init_from(dylib.display())
            .commit()
            .map_err(|err| format!("初始化 ORT：{err}"))?;
        let session = Session::builder()
            .and_then(|b| b.with_optimization_level(GraphOptimizationLevel::Level3))
            .and_then(|b| b.with_intra_threads(1))
            .and_then(|b| b.commit_from_file(path))
            .map_err(|err| format!("加载 {}：{err}", path.display()))?;

        let pcm = session.inputs.iter().find(|i| i.name == PCM);
        if !matches!(pcm.map(|i| &i.input_type), Some(ValueType::Tensor { ty: TensorElementType::Float32, shape, .. }) if **shape == [1, SAVA_SAMPLES as i64])
        {
            return Err("SAVA 图的 pcm 输入类型或形状不符".to_string());
        }
        let turn = session.outputs.iter().find(|o| o.name == TURN);
        if !matches!(turn.map(|o| &o.output_type), Some(ValueType::Tensor { ty: TensorElementType::Float32, shape, .. }) if **shape == [1, 4])
        {
            return Err("SAVA 图的 turn 输出类型或形状不符".to_string());
        }
        let caches = session
            .inputs
            .iter()
            .filter(|i| i.name != PCM)
            .map(|i| {
                let output = format!("next_{}", i.name);
                if !session
                    .outputs
                    .iter()
                    .any(|o| o.name == output && o.output_type == i.input_type)
                {
                    return Err(format!("SAVA 图缺少匹配的状态输出 {output}"));
                }
                Ok(Cache {
                    input: i.name.clone(),
                    output,
                    initial: zero_cache(&i.input_type)
                        .map_err(|e| format!("SAVA 状态 {}：{e}", i.name))?,
                    value: None,
                })
            })
            .collect::<Result<Vec<_>, String>>()?;
        if caches.is_empty() {
            return Err("SAVA 流式图没有状态输入".to_string());
        }
        Ok(Self {
            session,
            caches,
            pending: None,
        })
    }

    /// 普通切句保留模型上下文；只在输入流结束时清空状态和半帧。
    pub fn reset(&mut self) {
        self.pending = None;
        for cache in &mut self.caches {
            cache.value = None;
        }
    }

    pub fn push(&mut self, frame: &[f32; INPUT_SAMPLES]) -> Result<Option<f32>, String> {
        let Some(first) = self.pending.take() else {
            self.pending = Some(*frame);
            return Ok(None);
        };
        let mut pcm = [0.0; SAVA_SAMPLES];
        pcm[..INPUT_SAMPLES].copy_from_slice(&first);
        pcm[INPUT_SAMPLES..].copy_from_slice(frame);
        let audio = TensorRef::from_array_view(([1, SAVA_SAMPLES], &pcm[..]))
            .map_err(|err| format!("SAVA pcm：{err}"))?;
        let inputs: Vec<(&str, SessionInputValue<'_>)> = std::iter::once((PCM, audio.into()))
            .chain(self.caches.iter().map(|c| {
                (
                    c.input.as_str(),
                    c.value.as_ref().unwrap_or(&c.initial).into(),
                )
            }))
            .collect();
        let mut outputs = self
            .session
            .run(inputs)
            .map_err(|err| format!("SAVA 推理：{err}"))?;
        let (_, probs) = outputs[TURN]
            .try_extract_tensor::<f32>()
            .map_err(|err| format!("SAVA turn：{err}"))?;
        // 第 0 列是当前帧，不用未来时距的其它列。
        let p = probs[0];
        if !(0.0..=1.0).contains(&p) {
            return Err(format!("SAVA 输出无效概率：{p}"));
        }
        for cache in &mut self.caches {
            cache.value = Some(outputs.remove(&cache.output).expect("已校验 SAVA 状态输出"));
        }
        Ok(Some(p))
    }
}

fn zero_cache(value_type: &ValueType) -> Result<DynValue, String> {
    let ValueType::Tensor { ty, shape, .. } = value_type else {
        return Err("预期张量输入".to_string());
    };
    let size = shape
        .iter()
        .try_fold(1_usize, |n, &d| {
            usize::try_from(d)
                .ok()
                .filter(|&d| d > 0)
                .and_then(|d| n.checked_mul(d))
        })
        .ok_or_else(|| format!("预期固定形状，实际为 {shape:?}"))?;
    match ty {
        TensorElementType::Float32 => {
            Tensor::from_array((shape.to_vec(), vec![0_f32; size])).map(Tensor::into_dyn)
        }
        TensorElementType::Int64 => {
            Tensor::from_array((shape.to_vec(), vec![0_i64; size])).map(Tensor::into_dyn)
        }
        _ => return Err(format!("不支持的张量类型：{ty:?}")),
    }
    .map_err(|err| err.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "需要外部 SAVA ONNX 图和 ORT 动态库"]
    fn sava_stream_matches_python_reference() {
        let path = std::env::var_os("SAVA_TEST_MODEL").expect("设置 SAVA_TEST_MODEL");
        let dylib = crate::smart_turn::default_dylib().expect("设置 ORT_DYLIB_PATH");
        let mut model = Sava::load(Path::new(&path), &dylib).unwrap();
        // sava_onnx.Session 1.0.0 与 SETUP 中固定的 INT8 图，取当前帧概率。
        let golden = [
            (0, 0.00045589),
            (4, 0.00028092),
            (14, 0.00022575),
            (15, 0.00059620),
            (21, 0.00100198),
            (29, 0.00119296),
        ];
        for _ in 0..2 {
            for step in 0..30 {
                let pcm: [f32; SAVA_SAMPLES] = std::array::from_fn(|i| {
                    if step < 15 {
                        (((step * SAVA_SAMPLES + i) % 137) as f32 - 68.0) / 256.0
                    } else {
                        0.0
                    }
                });
                let (first, second) = pcm.split_at(INPUT_SAMPLES);
                assert!(model.push(first.try_into().unwrap()).unwrap().is_none());
                let p = model.push(second.try_into().unwrap()).unwrap().unwrap();
                if let Some(&(_, expected)) = golden.iter().find(|&&(n, _)| n == step) {
                    assert!(
                        (p - expected).abs() < 1e-5,
                        "step={step}: {p} != {expected}"
                    );
                }
            }
            // 未凑齐的半帧不应留给下一股音频。
            assert!(model.push(&[0.5; INPUT_SAMPLES]).unwrap().is_none());
            model.reset();
        }
    }
}
