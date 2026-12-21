"""Tests for the generated client registry (no external dependencies)."""
import importlib.util
import unittest
from pathlib import Path

path = Path(__file__).with_name("generate-client-registry.py")
spec = importlib.util.spec_from_file_location("registry", path)
registry = importlib.util.module_from_spec(spec)
spec.loader.exec_module(registry)


def fixture(*ids):
    return "define_clients!(\n" + "".join(
        f'    Client{i} = {i} => {{\n        id: "{client}",\n    }},\n'
        for i, client in enumerate(ids)
    ) + ");\n"


class RegistryTest(unittest.TestCase):
    def test_real_registry_matches_checked_in_output(self):
        ids = registry.client_ids(registry.SOURCE.read_text(encoding="utf-8"))
        self.assertEqual(registry.render(ids), registry.TARGET.read_text(encoding="utf-8"))
        self.assertIn("opencode", ids)
        self.assertIn("synthetic", ids)

    def test_new_rust_id_propagates(self):
        self.assertEqual(registry.client_ids(fixture("codex", "new-client")),
                         ["codex", "new-client", "synthetic", "9router"])

    def test_duplicate_ids_rejected(self):
        for ids in [("codex", "codex"), ("synthetic",)]:
            with self.subTest(ids=ids), self.assertRaises(ValueError):
                registry.client_ids(fixture(*ids))

    def test_malformed_entry_rejected(self):
        for source in [
            "no registry",
            fixture("codex").replace('id: "codex",', 'id: CONST,'),
            fixture("codex").replace("Client0 = 0", "Client0"),
            fixture("codex").replace('id: "codex",', 'id: "codex",\n        id: "claude",'),
        ]:
            with self.subTest(source=source), self.assertRaises(ValueError):
                registry.client_ids(source)


if __name__ == "__main__":
    unittest.main()
