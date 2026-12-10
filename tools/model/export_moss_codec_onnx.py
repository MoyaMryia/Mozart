#!/usr/bin/env python3
"""MOSS-Audio-Tokenizer-Nano → ONNX 导出（codec_encode / codec_decode_full / codec_decode_step）。

官方仓库只提供 TTS 半边导出（`export_moss_tts_browser_onnx.py`，读 TTS 的
`config.gpt2_config`），codec 旁路未覆盖；本脚本按已发布 checkpoint 的真实结构
（`encoder`/`quantizer`/`decoder` 三段，无 gpt2_config）导出三张图：

- `codec_encode.onnx`：波形 `[1, 2, N]`（48 kHz 双声道）→ 音频 token `[1, C, T]`
- `codec_decode_full.onnx`：token `[1, C, T]` → 波形 `[1, 2, N]`
- `codec_decode_step.onnx`：静态因果窗口解码（默认 5 帧 `[1, 16, 5]` → `[1, 2, 19200]`，供运行期滑窗流式解码）

用法（设备）：
  python export_moss_codec_onnx.py \
    --checkpoint ~/mozart-assets/models/tts/MOSS-TTS-Nano/MOSS-Audio-Tokenizer-Nano-HF \
    --output ~/mozart-assets/models/tts/MOSS-TTS-Nano/codec-onnx
"""

from __future__ import annotations

import argparse
import json
import sys
from pathlib import Path

import torch


def parse_args() -> argparse.Namespace:
    p = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    p.add_argument("--checkpoint", type=Path, required=True,
                   help="MOSS-Audio-Tokenizer-Nano checkpoint 目录")
    p.add_argument("--output", type=Path, required=True, help="ONNX 输出目录")
    p.add_argument("--opset", type=int, default=17)
    p.add_argument("--sample-seconds", type=float, default=2.0,
                   help="导出时使用的参考音频时长（秒），决定 encode/decode_full 的追踪长度")
    p.add_argument("--step-frames", type=int, default=5,
                   help="流式 decode_step 静态窗口帧数（因果解码需左上下文；5 帧=L3+1+R1）")
    p.add_argument("--num-quantizers", type=int, default=16, help="RVQ 码本层数")
    return p.parse_args()


def load_model(ckpt: Path):
    sys.path.insert(0, str(ckpt))
    from transformers import AutoModel  # 延迟导入，避免无 transformers 时误报

    model = AutoModel.from_pretrained(
        str(ckpt), trust_remote_code=True, local_files_only=True
    )
    return model.to(device="cpu", dtype=torch.float32).eval()


class EncodeWrapper(torch.nn.Module):
    """波形 → token 码，返回码本索引张量（int 域以 float 承载便于 ONNX 动态轴）。"""

    def __init__(self, inner: torch.nn.Module, num_quantizers: int) -> None:
        super().__init__()
        self.inner = inner
        self.num_quantizers = num_quantizers

    def forward(self, input_values: torch.Tensor) -> torch.Tensor:
        # 返回 dataclass MossAudioTokenizerEncoderOutput：audio_codes [C, B, T]。
        out = self.inner.encode(input_values, num_quantizers=self.num_quantizers)
        codes = out.audio_codes if hasattr(out, "audio_codes") else out
        # 转 [B, C, T] 与实际 runtime 口径一致
        return codes.transpose(0, 1).contiguous().float()


class DecodeWrapper(torch.nn.Module):
    """token 码 → 波形。"""

    def __init__(self, inner: torch.nn.Module) -> None:
        super().__init__()
        self.inner = inner

    def forward(self, audio_codes: torch.Tensor) -> torch.Tensor:
        # decode 入参为 [B, C, T]，内部转回 [C, B, T]。
        out = self.inner.decode(audio_codes.transpose(0, 1).contiguous().long())
        waveform = out.audio if hasattr(out, "audio") else out
        return waveform.float()


def export(module: torch.nn.Module, sample: torch.Tensor, out_path: Path,
           input_names: list[str], output_names: list[str], dynamic: dict, opset: int) -> None:
    torch.onnx.export(
        module,
        (sample,),
        str(out_path),
        input_names=input_names,
        output_names=output_names,
        dynamic_axes=dynamic,
        opset_version=opset,
        do_constant_folding=True,
        dynamo=False,  # 用旧 TorchScript 导出：torch 2.9+ 新 exporter 对动态轴支持不稳
    )
    print(f"  导出 {out_path.name}（{out_path.stat().st_size / 1e6:.1f} MB）")


def main() -> None:
    args = parse_args()
    if args.step_frames < 1:
        raise SystemExit("--step-frames 必须 >= 1")
    ckpt = args.checkpoint.expanduser().resolve()
    out_dir = args.output.expanduser().resolve()
    out_dir.mkdir(parents=True, exist_ok=True)

    model = load_model(ckpt)
    cfg = model.config
    sample_rate = int(getattr(cfg, "sampling_rate", 48000))
    channels = int(getattr(cfg, "number_channels", 2))
    print(f"checkpoint={ckpt}\nsample_rate={sample_rate} channels={channels} "
          f"quantizers={args.num_quantizers}")

    # encode：参考波形 [1, channels, N]
    samples = int(sample_rate * args.sample_seconds)
    waveform = torch.zeros((1, channels, samples), dtype=torch.float32)
    enc = EncodeWrapper(model, args.num_quantizers)
    export(enc, waveform, out_dir / "codec_encode.onnx",
           input_names=["input_values"], output_names=["audio_codes"],
           dynamic={"input_values": {2: "num_samples"}, "audio_codes": {2: "num_frames"}},
           opset=args.opset)

    # decode（整段）：先用 encode 产物形状作为样本
    with torch.no_grad():
        codes = enc(waveform)
    dec = DecodeWrapper(model)
    export(dec, codes, out_dir / "codec_decode_full.onnx",
           input_names=["audio_codes"], output_names=["waveform"],
           dynamic={"audio_codes": {2: "num_frames"}, "waveform": {2: "num_samples"}},
           opset=args.opset)

    # decode（流式因果窗口）：默认静态 5 帧，保留因果解码所需的左上下文
    step_codes = torch.zeros((1, args.num_quantizers, args.step_frames), dtype=torch.float32)
    export(dec, step_codes, out_dir / "codec_decode_step.onnx",
           input_names=["audio_codes"], output_names=["waveform"],
           dynamic={},
           opset=args.opset)

    meta = {
        "format_version": 1,
        "codec_config": {
            "sample_rate": sample_rate,
            "channels": channels,
            "num_quantizers": args.num_quantizers,
            "frame_rate_hz": 12.5,
        },
        "files": {
            "encode": "codec_encode.onnx",
            "decode_full": "codec_decode_full.onnx",
            "decode_step": "codec_decode_step.onnx",
        },
    }
    (out_dir / "codec_browser_onnx_meta.json").write_text(
        json.dumps(meta, ensure_ascii=False, indent=1), encoding="utf-8"
    )
    print(f"元数据 {out_dir / 'codec_browser_onnx_meta.json'}")


if __name__ == "__main__":
    main()
