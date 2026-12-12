"""Run inside the Compose guest or with its PyYAML dependency installed."""

import importlib.util
import json
from pathlib import Path
import unittest
from importlib.machinery import SourceFileLoader

path = Path(__file__).resolve().parents[1] / "guest" / "workload.py"
if not path.exists():
    path = Path("/usr/local/bin/studio-workload")
spec = importlib.util.spec_from_loader(
    "workload", SourceFileLoader("workload", str(path))
)
workload = importlib.util.module_from_spec(spec)
spec.loader.exec_module(workload)


class Diagnostics(unittest.TestCase):
    def setUp(self):
        self.files = {
            "test.js": "",
            "Dockerfile": "FROM node:22\nWORKDIR /app\nCOPY . .\n",
            "compose.yaml": "services:\n  web:\n    build: .\n    volumes: [store:/data]\n",
            "studio.json": json.dumps({"test": ["node", "test.js"]}),
            "src/store.js": "const db = new Database(path.join(__dirname, 'local', 'x.sqlite'));",
        }

    def test_literal_path_and_writable_volume(self):
        report = workload.diagnose(self.files)
        self.assertTrue(report["passed"])
        (item,) = report["diagnostics"]
        self.assertEqual(
            (item["code"], item["file"], item["line"]),
            ("storage.unmounted", "src/store.js", 1),
        )
        self.assertIn("/app/src/local/x.sqlite", item["message"])
        self.files["src/store.js"] = "const db = new Database('/data/x.sqlite');"
        self.assertEqual(workload.diagnose(self.files)["diagnostics"], [])

    def test_declared_storage_checks_long_form_and_nested_mounts(self):
        self.files["studio.json"] = json.dumps(
            {"storagePaths": {"web": ["/data/private/db"]}}
        )
        self.files["compose.yaml"] = (
            "services:\n  web:\n    image: upstream\n    volumes: [store:/data, {type: volume, source: tmp, target: /data/private, read_only: true}]\n"
        )
        report = workload.diagnose(self.files)
        self.assertFalse(report["passed"])
        self.assertIn("storage.required", [r["code"] for r in report["diagnostics"]])
        self.files["studio.json"] = json.dumps(
            {"storagePaths": {"web": ["/data/public/db"]}}
        )
        self.assertTrue(workload.diagnose(self.files)["passed"])

    def test_root_working_directory_is_valid(self):
        self.files["compose.yaml"] += "    working_dir: /\n"
        self.files["src/store.js"] = "new Database('data/file.db')"
        report = workload.diagnose(self.files)
        self.assertTrue(report["passed"])
        self.assertFalse(report["diagnostics"])

    def test_missing_script_and_invalid_test_config(self):
        del self.files["test.js"]
        report = workload.diagnose(self.files)
        self.assertIn("test.script_absent", [x["code"] for x in report["diagnostics"]])
        self.assertTrue(report["passed"])
        self.files["studio.json"] = json.dumps({"test": "node test.js"})
        self.assertFalse(workload.diagnose(self.files)["passed"])

    def test_build_context_and_manifest_errors(self):
        del self.files["Dockerfile"]
        self.assertIn(
            "build.dockerfile",
            [x["code"] for x in workload.diagnose(self.files)["diagnostics"]],
        )
        self.files["studio.json"] = json.dumps({"service": "missing"})
        self.assertEqual(
            workload.diagnose(self.files)["diagnostics"][0]["code"], "manifest.invalid"
        )


if __name__ == "__main__":
    unittest.main()
