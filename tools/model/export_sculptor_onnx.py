#!/usr/bin/env python3
"""Export and verify the L2 prosody sculptor for Mozart.

The ONNX output is [1, T, 3 + hubert_dim]. The first three channels are
log F0, voiced logit, and gain in dB. The tail is hubert_upsampled + delta.

Usage:
  python3 export_sculptor_onnx.py --checkpoint best.pt --l2-dir /path/prosody_sculptor_l2 \
      --output sculptor.onnx
Requires PyTorch, ONNX Runtime, and the L2 package at --l2-dir.
"""
import argparse
import sys
import tempfile
from pathlib import Path

import numpy as np

from realtime_chain_params import derive_geometry, load_params, sculptor_history_limit


PARITY_TOLERANCE = 1e-4


def verify_output(got, heads, hub):
    f0, voiced, gain, delta = heads
    # Build the reference from the unwrapped model, not the exporter wrapper.
    if any(head.shape != hub.shape[:-1] for head in (f0, voiced, gain)) or delta.shape != hub.shape:
        raise ValueError("reference head shape does not match the input frames and channels")
    fused = hub + delta
    expected_shape = (*hub.shape[:-1], 3 + hub.shape[-1])
    if got.shape != expected_shape:
        raise ValueError(f"ORT output shape {got.shape} != {expected_shape}")
    if not np.all(np.isfinite(got)):
        raise ValueError("ORT output contains non-finite values")
    pairs = [(got[..., i], expected) for i, expected in enumerate((f0, voiced, gain))]
    pairs.append((got[..., 3:], fused))
    diffs = np.array([np.max(np.abs(actual - expected)) for actual, expected in pairs])
    diff = float(np.max(diffs))
    if not (np.isfinite(diff) and diff < PARITY_TOLERANCE):
        raise ValueError(f"ORT parity check failed: f0/voiced/gain/fused max errors {diffs}")
    return diff


def publish_onnx(output, export, verify):
    output.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=output.parent) as directory:
        candidate = Path(directory) / output.name
        export(candidate)
        diff = verify(candidate)
        candidate.replace(output)
    return diff


def main() -> None:
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--checkpoint", type=Path, required=True)
    p.add_argument("--l2-dir", type=Path, required=True,
                   help="Directory containing the prosody_sculptor_l2 python modules")
    p.add_argument("--output", type=Path, required=True)
    params = load_params()
    p.add_argument("--target-frames", type=int, default=derive_geometry(params).front_frames)
    p.add_argument("--fused", action="store_true",
                   help="Compatibility flag. The output always contains fused features.")
    args = p.parse_args()
    frames = args.target_frames
    try:
        history_limit = sculptor_history_limit(params, frames)
    except ValueError as err:
        p.error(str(err))

    import torch
    import onnxruntime as ort

    sys.path.insert(0, str(args.l2_dir.resolve()))
    from kit import INPUTS, load_sculptor  # noqa: E402

    model = load_sculptor(args.checkpoint).eval()
    if model.receptive_field_frames > history_limit:
        p.error(f"receptive field {model.receptive_field_frames} exceeds the {history_limit} frames available at a file seam")

    class Combined(torch.nn.Module):
        def __init__(self, inner):
            super().__init__()
            self.inner = inner

        def forward(self, hubert_upsampled, intent_signals, cond):
            f0, voiced, gain, delta = self.inner(hubert_upsampled, intent_signals, cond)
            return torch.cat((f0.unsqueeze(-1), voiced.unsqueeze(-1), gain.unsqueeze(-1),
                              hubert_upsampled + delta), dim=-1)

    wrapper = Combined(model).eval()
    sample = (
        torch.randn(1, frames, model.hubert_dim),
        torch.randn(1, frames, 4),
        torch.tensor([[1.0, 0.65, 0.43, 0.7]], dtype=torch.float32),
    )

    def export(path):
        torch.onnx.export(wrapper, sample, str(path), opset_version=17,
                          input_names=list(INPUTS), output_names=["outputs"],
                          do_constant_folding=True, dynamo=False)

    def verify(path):
        sess = ort.InferenceSession(str(path), providers=["CPUExecutionProvider"])
        with torch.inference_mode():
            heads = tuple(head.numpy() for head in model(*sample))
        inputs = dict(zip(INPUTS, (tensor.numpy() for tensor in sample), strict=True))
        got, = sess.run(["outputs"], inputs)
        return verify_output(got, heads, sample[0].numpy())

    try:
        diff = publish_onnx(args.output, export, verify)
    except ValueError as err:
        p.error(str(err))
    print(f"Exported {args.output} frames={frames} channels={3 + model.hubert_dim} ORT max_diff={diff:.3e}")
    print("Jetson (run in the ONNX directory):")
    print("  /usr/src/tensorrt/bin/trtexec --onnx=sculptor.onnx --fp16 --saveEngine=sculptor.engine")


if __name__ == "__main__":
    main()
