#!/usr/bin/env python3
"""Prepare real voice-clone requests offline, or decode one saved chunk for a PCM spot check."""
import argparse
import json
import re
import sys
from pathlib import Path

import torch
import torchaudio
from transformers import AutoModel

PROBE_TEXT = '大家好，这是 MOSS TTS Nano 流式速度基准测试。昇腾芯片的故事很长，我们慢慢讲。'


@torch.inference_mode()
def run(args):
    model = AutoModel.from_pretrained(str(args.codec), trust_remote_code=True, local_files_only=True).eval()
    if args.mode == 'decode':
        codes = torch.tensor(json.loads(args.frames.read_text())).T.contiguous()
        audio = model.batch_decode([codes], chunk_duration=0.64).audio[0]
        print(f'samples={audio.shape[-1]} rms={audio.square().mean().sqrt().item()} peak={audio.abs().max().item()}')
        torchaudio.save(str(args.wav), audio, model.sampling_rate)
        return
    import sentencepiece as spm
    sys.path.insert(0, str(args.upstream.resolve()))
    from onnx_tts_runtime import OnnxTtsRuntime
    runtime = OnnxTtsRuntime.__new__(OnnxTtsRuntime)
    runtime.sp_model = spm.SentencePieceProcessor(model_file=str(args.static / 'tokenizer.model'))
    runtime.manifest = json.loads((args.static / 'browser_poc_manifest.json').read_text())
    wave, rate = torchaudio.load(str(args.reference))
    wave = torchaudio.functional.resample(wave[:, :8 * rate], rate, model.sampling_rate)
    n_vq = runtime.manifest['tts_config']['n_vq']
    codes = model.batch_encode([wave.expand(model.number_channels, -1).contiguous()], num_quantizers=n_vq,
                               chunk_duration=0.64).audio_codes[:, 0].T.tolist()
    if len(codes) != 100:
        raise ValueError('expected an 8 s prompt (100 frames)')
    text = re.sub(r'^=== \[\d\d:\d\d:\d\d\] ===\s*', '', args.transcript.read_text(), flags=re.M)
    chunks = runtime.split_voice_clone_text(text, 75)
    args.work.mkdir(parents=True, exist_ok=True)
    for path, items, prompt in [('chunks.jsonl', chunks, codes), ('probe.jsonl', [PROBE_TEXT], [[0] * n_vq for _ in codes])]:
        with (args.work / path).open('w') as out:
            for chunk in items:
                rows = runtime.build_voice_clone_request_rows(prompt, runtime.encode_text(chunk))['inputIds']
                out.write(json.dumps([rows, runtime.estimate_voice_clone_inter_chunk_pause_seconds(chunk)]) + '\n')
        print(f'{path}: {len(items)} chunks')


if __name__ == '__main__':
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument('--codec', type=Path, required=True)
    sub = ap.add_subparsers(dest='mode', required=True)
    p = sub.add_parser('encode')
    for arg in ('upstream', 'static', 'reference', 'transcript', 'work'):
        p.add_argument(arg, type=Path)
    p = sub.add_parser('decode')
    p.add_argument('frames', type=Path)
    p.add_argument('wav', type=Path)
    run(ap.parse_args())
