#!/usr/bin/env python3
"""Re-export the round-11 static MOSS exporter, then prepare mixed-IO fp16 ONNX graphs.

Use a new output directory. Run stages in separate processes on the 8 GB Jetson.
"""
import argparse
import json
import subprocess
import sys
from pathlib import Path


def export(args):
    args.work.mkdir(parents=True, exist_ok=False)
    source = args.exporter.read_text()
    # Only change the first (global) decode method. Neither prefill nor local attention changes.
    begin = source.index('    def _run_decode_attention(', source.index('class ExportableGlobalTransformerCore'))
    end = source.index('\n    def ', begin + 1)
    method = source[begin:end]
    old = 'attention_mask = key_mask & causal_mask'
    if method.count(old) != 1 or 'dynamic_axes=None,' not in source:
        raise ValueError('expected the round-11 static exporter')
    patched = method.replace(old, 'attention_mask = (key_positions < query_positions) | (key_positions == key_length - 1)')
    script = args.work / 'export_compact.py'
    script.write_text(source[:begin] + patched + source[end:])
    subprocess.run([sys.executable, str(script), '--checkpoint-path', str(args.checkpoint), '--output-dir',
                    str(args.work / 'compact'), '--sample-seq-len', '256', '--sample-past-len', '496'], check=True)
    meta = json.loads((args.work / 'compact' / 'tts_browser_onnx_meta.json').read_text())
    for name in meta['files'].values():
        for stage in ('simplify', 'half'):
            subprocess.run([sys.executable, __file__, stage, str(args.work), name], check=True)


def convert(args):
    import onnx
    if args.stage == 'simplify':
        from onnxsim import simplify
        model, ok = simplify(str(args.work / 'compact' / args.name), check_n=0)
        if not ok:
            raise RuntimeError(f'onnxsim failed for {args.name}')
        if args.name == 'moss_tts_decode_step.onnx':
            model.metadata_props.add(key='moss_probe_kv', value='prefix-plus-current-v1')
        dst = args.work / 'fp32'
        dst.mkdir(exist_ok=True)
        onnx.save(model, dst / args.name)
    else:
        from onnxruntime.transformers.onnx_model import OnnxModel
        model = OnnxModel(onnx.load(args.work / 'fp32' / args.name))
        # keep_io_types=True would add fp32 casts on *every* KV edge. Keep only non-KV float IO.
        keep = [v.name for v in [*model.model.graph.input, *model.model.graph.output]
                if v.type.tensor_type.elem_type == onnx.TensorProto.FLOAT
                and not v.name.removeprefix('local_').startswith(('past_', 'present_'))]
        model.convert_float_to_float16(keep_io_types=keep, use_symbolic_shape_infer=False,
                                       min_positive_val=5.96e-8, max_finite_val=65504)
        model.topological_sort()
        dst = args.work / 'slim'
        dst.mkdir(exist_ok=True)
        data = Path(args.name).with_suffix('.data').name
        if (dst / data).exists():
            raise FileExistsError(dst / data)
        onnx.save_model(model.model, dst / args.name, save_as_external_data=True, all_tensors_to_one_file=True,
                        location=data, size_threshold=1024)
        onnx.checker.check_model(str(dst / args.name))


if __name__ == '__main__':
    ap = argparse.ArgumentParser(description=__doc__)
    sub = ap.add_subparsers(dest='stage', required=True)
    p = sub.add_parser('export')
    p.add_argument('exporter', type=Path)
    p.add_argument('checkpoint', type=Path)
    p.add_argument('work', type=Path)
    for stage in ('simplify', 'half'):
        p = sub.add_parser(stage)
        p.add_argument('work', type=Path)
        p.add_argument('name')
    args = ap.parse_args()
    (export if args.stage == 'export' else convert)(args)
