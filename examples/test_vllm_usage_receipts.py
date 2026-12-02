import io
import json
import runpy
import tempfile
import unittest
from contextlib import redirect_stderr, redirect_stdout
from pathlib import Path
from unittest.mock import patch


SCRIPT = Path(__file__).with_name("vllm-usage-receipts.py")
receipt = runpy.run_path(str(SCRIPT))["receipt"]


class VllmUsageReceiptsTest(unittest.TestCase):
    def response(self, model="local-model", reads=30, writes=45):
        return {
            "id": "chatcmpl-fixture",
            "model": model,
            "created": 1783591200,
            "choices": [{"text": "not usage metadata"}],
            "usage": {
                "prompt_tokens": 100,
                "completion_tokens": 20,
                "total_tokens": 120,
                "prompt_tokens_details": {
                    "cached_tokens": reads,
                    "created_cache_tokens": writes,
                },
                "completion_tokens_details": {"reasoning_tokens": 5},
            },
        }

    def test_only_keeps_usage_and_path_safe_model_identity(self):
        for raw, expected in (
            (" /Users/example/private/ExampleModel/ ", "ExampleModel"),
            (r"C:\Users\example\private\ExampleModel", "ExampleModel"),
            ("C:/Users/example/private/ExampleModel", "ExampleModel"),
            (r"\\example\models\ExampleModel", "ExampleModel"),
            ("~/private/ExampleModel", "ExampleModel"),
            ("./private/ExampleModel", "ExampleModel"),
            ("private/models/ExampleModel", "ExampleModel"),
            ("Org/ExampleModel", "Org/ExampleModel"),
        ):
            with self.subTest(raw=raw):
                row = receipt(self.response(model=raw))
                self.assertEqual(row["model"], expected)
                self.assertNotIn("choices", row)

    def test_rejects_paths_without_a_model_name(self):
        for raw in ("/", "C:\\", "/models/..", "/models/ /", " "):
            with self.subTest(raw=raw), self.assertRaises(ValueError):
                receipt(self.response(model=raw))

    def test_preserves_read_and_write_tokens(self):
        for reads in (30, None):
            with self.subTest(reads=reads):
                details = receipt(self.response(reads=reads))["usage"]["prompt_tokens_details"]
                expected = {"created_cache_tokens": 45}
                if reads is not None:
                    expected["cached_tokens"] = 30
                self.assertEqual(details, expected)

    def test_rejects_invalid_cache_splits(self):
        for reads, writes in ((30, 71), (0, -1), (1, 2**63 - 1), (101, 0)):
            with self.subTest(reads=reads, writes=writes), self.assertRaises(ValueError):
                receipt(self.response(reads=reads, writes=writes))

    def test_export_handles_ascii_stdout_and_skips_bad_json(self):
        for malformed, model in (("{", "모델"), ("[" * 2000 + "]" * 2000, "model")):
            with self.subTest(model=model), tempfile.TemporaryDirectory() as directory:
                archive = Path(directory)
                (archive / "a.response.json").write_text(malformed, encoding="utf-8")
                (archive / "b.response.json").write_text(
                    json.dumps(self.response(model=model)), encoding="utf-8"
                )
                output = io.BytesIO()
                with io.TextIOWrapper(output, encoding="ascii", write_through=True) as stdout:
                    with (
                        patch("sys.argv", [str(SCRIPT), directory]),
                        redirect_stdout(stdout),
                        redirect_stderr(io.StringIO()) as stderr,
                    ):
                        runpy.run_path(str(SCRIPT), run_name="__main__")
                    self.assertEqual(json.loads(output.getvalue())["model"], model)
                    self.assertIn("1 unreadable or invalid files", stderr.getvalue())
