#!/usr/bin/env python3
"""MOSS CUDA core: read one [voice-clone request rows, pause seconds] per JSONL line.

Requires the compact export: valid attention keys are the logical prefix and the last
physical slot (current key). Never feed this loop the historical sliding-window graph.
"""
import argparse
import json
import os
import time
from pathlib import Path

import numpy as np
import onnxruntime as ort
from cuda.bindings import runtime as cuda

TYPES = {'tensor(float)': np.float32, 'tensor(float16)': np.float16, 'tensor(int32)': np.int32}
COPY = cuda.cudaMemcpyKind
MAX_FRAMES = 240


def checked(result):
    status, *out = result
    if status != cuda.cudaError_t.cudaSuccess:
        raise RuntimeError(f'CUDA: {status.name}')
    return out[0] if out else None


class Buffer:
    def __init__(self, shape, dtype, allocator, alias=None):
        self.shape = tuple(shape)
        self.dtype = np.dtype(dtype)
        self.size = int(np.prod(shape)) * self.dtype.itemsize
        if alias is not None:
            self.owner, offset = alias
            if not 0 <= offset <= self.owner.size - self.size:
                raise ValueError('KV binding exceeds its allocation')
            self.ptr = self.owner.ptr + offset
        elif allocator == 'torch':
            import torch
            self.owner = torch.empty(self.shape, device='cuda', dtype=torch.from_numpy(np.empty(0, dtype)).dtype)
            self.ptr = self.owner.data_ptr()
        else:
            self.owner = ort.OrtValue.ortvalue_from_shape_and_type(self.shape, dtype, 'cuda', 0)
            self.ptr = self.owner.data_ptr()

    def upload(self, arr):
        checked(cuda.cudaMemcpy(self.ptr, arr.ctypes.data, arr.nbytes, COPY.cudaMemcpyHostToDevice))

    def download(self, arr):
        checked(cuda.cudaMemcpy(arr.ctypes.data, self.ptr, arr.nbytes, COPY.cudaMemcpyDeviceToHost))


class Graph:
    def __init__(self, path, capture, stream):
        opts = ort.SessionOptions()
        opts.intra_op_num_threads = 1
        opts.log_severity_level = 3
        opts.add_session_config_entry('session.disable_cpu_ep_fallback', '1')
        # A blocking stream permits capture and is ordered against legacy cudaMemcpy.
        po = {'device_id': 0, 'user_compute_stream': str(int(stream)), 'enable_cuda_graph': str(int(capture)),
              'arena_extend_strategy': 'kSameAsRequested'}
        self.sess = ort.InferenceSession(str(path), sess_options=opts, providers=[('CUDAExecutionProvider', po)])
        if self.sess.get_providers()[0] != 'CUDAExecutionProvider':
            raise RuntimeError(f'CUDA EP unavailable: {path}')
        self.capture = capture
        self.io = self.sess.io_binding()
        self.b = {}

    def bind(self, allocator, inputs, outputs):
        for args, specs, bind in [(self.sess.get_inputs(), inputs, self.io.bind_input),
                                  (self.sess.get_outputs(), outputs, self.io.bind_output)]:
            actual = {v.name: (TYPES[v.type], v.shape) for v in args}
            if actual != {name: spec[:2] for name, spec in specs.items()}:
                raise ValueError(f'incompatible static graph signature: {actual}')
            for arg in args:
                dtype, shape, *alias = specs[arg.name]
                buf = Buffer(shape, dtype, allocator, *alias)
                self.b[arg.name] = buf
                checked(cuda.cudaMemset(buf.ptr, 0, buf.size))
                bind(arg.name, 'cuda', 0, buf.dtype, buf.shape, buf.ptr)
        if self.capture:
            self.run()

    def run(self):
        self.sess.run_with_iobinding(self.io)


class Pipeline:
    def __init__(self, root, meta, capture, allocator):
        f = meta['files']
        self.stream = checked(cuda.cudaStreamCreate())
        self.pre = Graph(root / f['prefill'], False, self.stream)
        self.dec = Graph(root / f['decode_step'], capture, self.stream)
        self.frm = Graph(root / f['local_fixed_sampled_frame'], capture, self.stream)
        c = meta['model_config']
        self.slot = c['audio_assistant_slot_token_id']
        if self.dec.sess.get_modelmeta().custom_metadata_map.get('moss_probe_kv') != 'prefix-plus-current-v1':
            raise ValueError('decode graph does not declare the compact KV protocol')
        key = next(v for v in self.dec.sess.get_inputs() if v.name == 'past_key_0')
        self.capacity, dtype = key.shape[1], TYPES[key.type]
        self.seq_len = next(v.shape[1] for v in self.pre.sess.get_inputs() if v.name == 'input_ids')
        if self.seq_len > self.capacity:
            raise ValueError('prefill exceeds KV capacity')
        self.width = c['n_vq'] + 1
        heads = [c['global_heads'], c['head_dim']]
        self.lanes = 2 * c['global_layers']
        self.stride = int(np.prod(heads)) * np.dtype(dtype).itemsize
        self.past = Buffer([self.lanes, self.capacity, *heads], dtype, allocator)
        self.present = Buffer([self.lanes, self.capacity + 1, *heads], dtype, allocator)
        before, after, prefix = {}, {}, {}
        for lane in range(self.lanes):
            name = f"{'value' if lane % 2 else 'key'}_{lane // 2}"
            old = (self.past, lane * self.capacity * self.stride)
            new = (self.present, lane * (self.capacity + 1) * self.stride)
            before['past_' + name] = (dtype, [1, self.capacity, *heads], old)
            prefix['present_' + name] = (dtype, [1, self.seq_len, *heads], old)
            after['present_' + name] = (dtype, [1, self.capacity + 1, *heads], new)
        h, n = c['hidden_size'], c['n_vq']
        self.pre.bind(allocator, {'input_ids': (np.int32, [1, self.seq_len, self.width]),
                                  'attention_mask': (np.int32, [1, self.seq_len])},
                      {'global_hidden': (np.float32, [1, self.seq_len, h]), **prefix})
        self.dec.bind(allocator, {'input_ids': (np.int32, [1, 1, self.width]),
                                  'past_valid_lengths': (np.int32, [1]), **before},
                      {'global_hidden': (np.float32, [1, 1, h]), **after})
        self.frm.bind(allocator, {'global_hidden': (np.float32, [1, h]), 'assistant_random_u': (np.float32, [1]),
                                  'audio_random_u': (np.float32, [1, n]),
                                  'repetition_seen_mask': (np.int32, [1, n, c['audio_codebook_sizes'][0]])},
                      {'should_continue': (np.int32, [1, 1]), 'frame_token_ids': (np.int32, [1, n])})
        self.rng = np.random.default_rng(1234)

    def generate(self, rows):
        pre, dec, frm = self.pre.b, self.dec.b, self.frm.b
        valid = len(rows)
        if not 0 < valid <= min(self.seq_len, self.capacity - MAX_FRAMES):
            raise ValueError(f'{valid} request rows do not fit compact export')
        rows = np.asarray(rows)
        if rows.shape != (valid, self.width) or not np.issubdtype(rows.dtype, np.integer):
            raise ValueError('request rows must be an integer token matrix')
        ids = np.zeros(pre['input_ids'].shape, np.int32)
        ids[:, :valid] = rows
        pre['input_ids'].upload(ids)
        pre['attention_mask'].upload((np.arange(self.seq_len) < valid).astype(np.int32))
        self.pre.run()
        h = frm['global_hidden']
        src = pre['global_hidden'].ptr + (valid - 1) * h.size
        mask = np.zeros(frm['repetition_seen_mask'].shape, np.int32)
        row = np.full(dec['input_ids'].shape, self.slot, np.int32)
        tokens = row[0, 0, 1:]
        channels = np.arange(len(tokens))
        cont = np.empty(1, np.int32)
        frames = []
        for step in range(MAX_FRAMES):
            checked(cuda.cudaMemcpy(h.ptr, src, h.size, COPY.cudaMemcpyDeviceToDevice))
            frm['repetition_seen_mask'].upload(mask)
            u = np.minimum(self.rng.random(len(tokens) + 1), 0.99999994).astype(np.float32)
            frm['assistant_random_u'].upload(u[:1])
            frm['audio_random_u'].upload(u[1:])
            self.frm.run()
            frm['should_continue'].download(cont)
            if not cont[0]:
                break
            frm['frame_token_ids'].download(tokens)
            frames.append(tokens.tolist())
            mask[0, channels, tokens] = 1
            dec['input_ids'].upload(row)
            dec['past_valid_lengths'].upload(np.array([valid + step], np.int32))
            self.dec.run()
            # Copy only the new row, across all K/V lanes, in one pitched D2D transfer.
            checked(cuda.cudaMemcpy2D(self.past.ptr + (valid + step) * self.stride, self.capacity * self.stride,
                                      self.present.ptr + self.capacity * self.stride, (self.capacity + 1) * self.stride,
                                      self.stride, self.lanes, COPY.cudaMemcpyDeviceToDevice))
            src = dec['global_hidden'].ptr
        checked(cuda.cudaDeviceSynchronize())
        return frames


def main():
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument('--models', type=Path, required=True)
    ap.add_argument('--meta', type=Path, default=Path('/tmp/moss-onnx/tts-static/tts_browser_onnx_meta.json'))
    ap.add_argument('--requests', type=Path, required=True)
    ap.add_argument('--first-frames', type=Path, required=True)
    ap.add_argument('--allocator', choices=['ort', 'torch'], default='ort')
    ap.add_argument('--empty-cache', action='store_true')
    ap.add_argument('--limit', type=int)
    args = ap.parse_args()
    if args.empty_cache and args.allocator != 'torch':
        ap.error('--empty-cache requires --allocator torch')
    pipe = Pipeline(args.models, json.loads(args.meta.read_text()), os.getenv('MOSS_CUDA_GRAPH', '1') == '1', args.allocator)
    total = 0.0
    with args.requests.open() as requests:
        pause = 0.0
        for index, line in enumerate(requests, 1):
            time.sleep(pause)
            rows, pause = json.loads(line)
            start = time.monotonic()
            frames = pipe.generate(rows)
            if not frames:
                raise RuntimeError(f'empty output at chunk {index}')
            if args.empty_cache:
                import torch
                torch.cuda.empty_cache()
            wall = time.monotonic() - start
            if index == 1:
                args.first_frames.write_text(json.dumps(frames))
            total += len(frames) / 12.5
            print(json.dumps(dict(chunk=index, rows=len(rows), frames=len(frames), audio_total=round(total, 2),
                                  wall=wall, end=time.monotonic())), flush=True)
            if args.limit == index:
                break


if __name__ == '__main__':
    main()
