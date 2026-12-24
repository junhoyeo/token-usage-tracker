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
            ("Org/x", "Org/x"),
            ("x", "x"),
        ):
            with self.subTest(raw=raw):
                row = receipt(self.response(model=raw))
                self.assertEqual(row["model"], expected)
                self.assertNotIn("choices", row)

    def test_rejects_paths_without_a_model_name(self):
        for raw in ("/", "C:\\", "/models/..", "/models/ /", "/models/x", " "):
            with self.subTest(raw=raw), self.assertRaises(ValueError):
                receipt(self.response(model=raw))

    def test_preserves_cache_and_reasoning_tokens(self):
        for reads in (30, None):
            with self.subTest(reads=reads):
                usage = receipt(self.response(reads=reads))["usage"]
                expected = {"created_cache_tokens": 45}
                if reads is not None:
                    expected["cached_tokens"] = 30
                self.assertEqual(usage["prompt_tokens_details"], expected)
                self.assertEqual(usage["completion_tokens_details"], {"reasoning_tokens": 5})

    def convert(self, responses, *args):
        with tempfile.TemporaryDirectory() as directory:
            for index, response in enumerate(responses):
                (Path(directory) / f"{index}.response.json").write_text(
                    json.dumps(response), encoding="utf-8"
                )
            with (
                patch("sys.argv", [str(SCRIPT), directory, *args]),
                redirect_stdout(io.StringIO()) as stdout,
                redirect_stderr(io.StringIO()) as stderr,
            ):
                try:
                    runpy.run_path(str(SCRIPT), run_name="__main__")
                except SystemExit as error:
                    return error.code, stdout.getvalue(), stderr.getvalue()
            return 0, stdout.getvalue(), stderr.getvalue()

    def test_empty_model_filter_does_not_export_any_receipts(self):
        code, output, stderr = self.convert([self.response()], "--model", "")
        self.assertEqual(code, 2)
        self.assertEqual(output, "")
        self.assertIn("no valid matching receipts", stderr)

    def test_duplicate_receipts_treat_missing_null_and_zero_counts_as_equal(self):
        omitted = self.response(model="/models/local-model")
        del omitted["usage"]["prompt_tokens_details"]
        del omitted["usage"]["completion_tokens_details"]
        zero = self.response(reads=0, writes=0)
        zero["usage"]["completion_tokens_details"]["reasoning_tokens"] = 0
        null = self.response(reads=None, writes=None)
        null["usage"]["completion_tokens_details"]["reasoning_tokens"] = None
        for copies in ((omitted, zero, null), (zero, null, omitted)):
            code, output, stderr = self.convert(copies)
            self.assertEqual(code, 0, stderr)
            self.assertEqual(len(output.splitlines()), 1)
            self.assertEqual(json.loads(output), receipt(omitted))

    def test_conflicting_receipts_fail_without_exporting_other_records(self):
        original = self.response(reads=0)
        conflict = self.response(reads=1)
        unrelated = self.response()
        unrelated["id"] = "chatcmpl-other"
        code, output, stderr = self.convert([unrelated, original, conflict])
        self.assertEqual(code, 2)
        self.assertEqual(output, "")
        self.assertIn("conflicting receipts for the same response ID", stderr)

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
