import io
import sys
import tempfile
import unittest
from contextlib import nullcontext, redirect_stderr, redirect_stdout
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import patch

import numpy as np

from export_sculptor_onnx import main, publish_onnx, verify_output
from realtime_chain_params import load_params, sculptor_history_limit


class SculptorExportTest(unittest.TestCase):
    def setUp(self):
        self.hub = np.array([[[0.3, -0.2], [0.1, 0.5]]], dtype=np.float32)
        self.heads = (np.array([[5.3, 5.4]]), np.array([[1.0, -1.0]]),
                      np.array([[2.0, -2.0]]), np.full_like(self.hub, 0.25))
        self.fused = np.array([[[5.3, 1.0, 2.0, 0.55, 0.05],
                                [5.4, -1.0, -2.0, 0.35, 0.75]]])

    def test_publish_checks_candidate_before_replacing_original(self):
        with tempfile.TemporaryDirectory() as directory:
            output = Path(directory) / "sculptor.onnx"
            output.write_bytes(b"existing")
            paths = []

            def export(candidate):
                paths.append(candidate)
                self.assertEqual(candidate.parent.parent, output.parent)
                candidate.write_bytes(b"new")

            def verify(candidate):
                self.assertEqual(output.read_bytes(), b"existing")
                self.assertEqual(candidate.read_bytes(), b"new")
                return verify_output(self.fused, self.heads, self.hub)

            self.assertLess(publish_onnx(output, export, verify), 1e-6)
            self.assertEqual(output.read_bytes(), b"new")
            self.assertFalse(paths[0].parent.exists())

    def test_rejection_preserves_existing_asset_and_cleans_candidate(self):
        residual = self.fused.copy()
        residual[..., 3:] = self.heads[-1]
        nan_output = self.fused.copy()
        nan_output[0, 1, 4] = np.nan
        infinite_output = self.fused.copy()
        infinite_output[0, 0, 0] = np.inf
        nan_reference = (*self.heads[:-1], np.full_like(self.hub, np.nan))
        cases = ((residual, self.heads, "parity"), (nan_output, self.heads, "non-finite"),
                 (infinite_output, self.heads, "non-finite"), (self.fused, nan_reference, "parity"),
                 (self.fused[..., :-1], self.heads, "shape"),
                 (self.fused, (self.heads[0][0], *self.heads[1:]), "reference head shape"),
                 (self.fused, (*self.heads[:-1], self.heads[-1][..., :1]), "reference head shape"))
        with tempfile.TemporaryDirectory() as directory:
            output = Path(directory) / "sculptor.onnx"
            output.write_bytes(b"existing")
            for got, heads, error in cases:
                with self.subTest(error=error):
                    with self.assertRaisesRegex(ValueError, error):
                        publish_onnx(output, lambda p: p.write_bytes(b"invalid"),
                                     lambda p: verify_output(got, heads, self.hub))
                    self.assertEqual(output.read_bytes(), b"existing")
                    self.assertEqual(list(output.parent.iterdir()), [output])

    def test_first_retained_frame_defines_receptive_field_limit(self):
        params = load_params()
        self.assertEqual(sculptor_history_limit(params), 273)
        self.assertEqual(sculptor_history_limit(params, 272), 265)
        with self.assertRaisesRegex(ValueError, "positive multiple"):
            sculptor_history_limit(params, 279)

    def test_cli_default_fuses_and_rejects_receptive_fields_that_cross_a_seam(self):
        # Mock only PyTorch/ORT inference. Exercise the real wrapper and CLI without model assets.
        class Tensor(np.ndarray):
            def numpy(self):
                return np.asarray(self)

            def unsqueeze(self, axis):
                return np.expand_dims(self, axis)

        def tensor(values, dtype=np.float32):
            return np.asarray(values, dtype=dtype).view(Tensor)

        class Module:
            def eval(self):
                return self

            def __call__(self, *args):
                return self.forward(*args)

        class Model(Module):
            hubert_dim = 2
            receptive_field_frames = 273

            def forward(self, hub, intent, cond):
                shape = hub.shape[:-1]
                return (tensor(np.full(shape, 5.3)), tensor(np.ones(shape)),
                        tensor(np.zeros(shape)), tensor(np.full(hub.shape, 0.25)))

        model = Model()
        exported = {}

        def export(wrapper, inputs, path, **_):
            exported[path] = wrapper(*inputs)
            Path(path).write_bytes(b"new")

        torch = SimpleNamespace(nn=SimpleNamespace(Module=Module), float32=np.float32, tensor=tensor,
                                randn=lambda *shape: tensor(np.full(shape, 0.5)),
                                cat=lambda items, dim: tensor(np.concatenate(items, axis=dim)),
                                onnx=SimpleNamespace(export=export), inference_mode=nullcontext)
        kit = SimpleNamespace(INPUTS=("hubert_upsampled", "intent_signals", "cond"),
                              load_sculptor=lambda _: model)
        ort = SimpleNamespace(InferenceSession=lambda path, **_: SimpleNamespace(
            run=lambda *_: [exported[path]]))
        with tempfile.TemporaryDirectory() as directory:
            output = Path(directory) / "sculptor.onnx"
            argv = ["export", "--checkpoint", "test.pt", "--l2-dir", directory,
                    "--output", str(output)]
            with patch.dict(sys.modules, torch=torch, onnxruntime=ort, kit=kit), \
                    patch.object(sys, "argv", argv), patch.object(sys, "path", sys.path[:]), \
                    redirect_stdout(io.StringIO()), redirect_stderr(io.StringIO()) as errors:
                main()
                self.assertEqual(output.read_bytes(), b"new")
                self.assertEqual(len(exported), 1)
                self.assertTrue(np.all(next(iter(exported.values()))[..., 3:] == 0.75))
                for frames in range(274, 281):
                    model.receptive_field_frames = frames
                    with self.subTest(frames=frames), self.assertRaises(SystemExit):
                        main()
                self.assertIn("exceeds the 273 frames available at a file seam", errors.getvalue())
                self.assertEqual(len(exported), 1)
                self.assertEqual(output.read_bytes(), b"new")

    def test_export_failure_does_not_create_output(self):
        with tempfile.TemporaryDirectory() as directory:
            output = Path(directory) / "sculptor.onnx"

            def fail_export(path):
                path.write_bytes(b"partial")
                raise RuntimeError("export failed")

            with self.assertRaisesRegex(RuntimeError, "export failed"):
                publish_onnx(output, fail_export, self.fail)
            self.assertEqual(list(output.parent.iterdir()), [])


if __name__ == "__main__":
    unittest.main()
