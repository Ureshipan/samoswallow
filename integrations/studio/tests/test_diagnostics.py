"""Run inside the Compose guest or with its PyYAML dependency installed."""

import importlib.util
import json
from pathlib import Path
import tempfile
import unittest
from importlib.machinery import SourceFileLoader
from unittest import mock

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


class Resume(unittest.TestCase):
    def test_cold_start_preserves_previous_release_and_data(self):
        project, rev = "a" * 32, "b" * 32
        job = dict(project=project, rev=rev, lane="live", op="activate")
        for ready in (True, False):
            with self.subTest(ready=ready), tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp)
                folder = root / project / "live"
                folder.mkdir(parents=True)
                (folder / "current").write_text(rev)
                (folder / "previous").write_text("c" * 32)
                (folder / "before.tar").write_bytes(b"snapshot")
                with (
                    mock.patch.object(workload, "BASE", root),
                    mock.patch.object(workload, "SHARE", root),
                    mock.patch.object(workload, "render", return_value=("live.json", {"health": "/"})),
                    mock.patch.object(workload, "endpoint", return_value={"port": 3000}),
                    mock.patch.object(workload, "probe", side_effect=[ConnectionRefusedError(), {"status": 200}]),
                    mock.patch.object(workload, "compose") as compose,
                    mock.patch.object(workload, "run", side_effect=AssertionError("unexpected data operation")),
                ):
                    if ready:
                        self.assertEqual(workload.execute(job)["state"], "ready")
                    else:
                        compose.side_effect = ValueError("still starting")
                        with self.assertRaisesRegex(ValueError, "still starting"):
                            workload.execute(job)
                    compose.assert_called_once()
                    self.assertIn("up", compose.call_args.args)
                    self.assertIn("--no-recreate", compose.call_args.args)
                    self.assertNotIn("--remove-orphans", compose.call_args.args)
                self.assertEqual((folder / "current").read_text(), rev)
                self.assertEqual((folder / "previous").read_text(), "c" * 32)
                self.assertEqual((folder / "before.tar").read_bytes(), b"snapshot")
                self.assertFalse((folder / "updating").exists())
                self.assertEqual((folder / "endpoint.json").exists(), ready)


if __name__ == "__main__":
    unittest.main()
