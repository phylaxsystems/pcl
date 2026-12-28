"""Exercise release workflow shell steps without publishing a release."""

import hashlib
import os
import re
import subprocess
import tempfile
import unittest
from pathlib import Path

import yaml

WORKFLOW = yaml.safe_load(
    (Path(__file__).resolve().parents[1] / ".github/workflows/release.yml").read_text()
)
VERSION = "2.0.1"
PLATFORMS = ("macos-arm64", "linux-x86_64", "linux-arm64")


class ReleaseChecksums(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.expected = {}
        for platform in PLATFORMS:
            name = f"pcl-{VERSION}-{platform}.tar.gz"
            directory = (
                self.root / "pcl-artifacts" / f"pcl-binaries-{VERSION}-{platform}"
            )
            directory.mkdir(parents=True)
            payload = f"archive for {platform}\n".encode()
            (directory / name).write_bytes(payload)
            self.expected[name] = hashlib.sha256(payload).hexdigest()

    def run_step(self, step, cwd=None, extra_env=None):
        return subprocess.run(
            ["bash", "-e", "-c", step["run"]],
            cwd=cwd or self.root,
            env={
                **os.environ,
                "VERSION": VERSION,
                "GITHUB_OUTPUT": str(self.root / "outputs"),
                **(extra_env or {}),
            },
            capture_output=True,
            text=True,
            check=False,
        )

    def prepare(self):
        steps = WORKFLOW["jobs"]["prepare-release"]["steps"]
        step = next(step for step in steps if "run" in step)
        return self.run_step(step)

    def checksums(self):
        steps = WORKFLOW["jobs"]["update-homebrew"]["steps"]
        step = next(step for step in steps if step.get("id") == "checksums")
        cwd = self.root / step.get("working-directory", ".")
        return self.run_step(step, cwd=cwd)

    def test_nested_archives_reach_formula_with_correct_checksums(self):
        result = self.prepare()
        self.assertEqual(result.returncode, 0, result.stderr)
        result = self.checksums()
        self.assertEqual(result.returncode, 0, result.stderr)
        outputs = dict(
            line.split("=", 1)
            for line in (self.root / "outputs").read_text().splitlines()
        )
        for platform in PLATFORMS:
            self.assertEqual(
                outputs[f"{platform.replace('-', '_')}_sha"],
                self.expected[f"pcl-{VERSION}-{platform}.tar.gz"],
            )
        manifest = self.root / "release-artifacts" / "SHA256SUMS"
        self.assertEqual(
            {
                name: digest
                for digest, name in (
                    line.split() for line in manifest.read_text().splitlines()
                )
            },
            self.expected,
        )
        (self.root / "homebrew-pcl" / "Formula").mkdir(parents=True)
        step = next(
            step
            for step in WORKFLOW["jobs"]["update-homebrew"]["steps"]
            if step["name"] == "Update formula"
        )
        env_values = {
            "${{ needs.create-tag.outputs.version }}": VERSION,
            **{
                f"${{{{ steps.checksums.outputs.{key} }}}}": value
                for key, value in outputs.items()
            },
        }
        result = self.run_step(
            step,
            extra_env={key: env_values[value] for key, value in step["env"].items()},
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        formula = (self.root / "homebrew-pcl" / "Formula" / "phylax.rb").read_text()
        entries = re.findall(r'url "[^"]*/(pcl-[^"]+)"\s+sha256 "([a-f0-9]+)"', formula)
        self.assertEqual(
            {name.replace("#{version}", VERSION): digest for name, digest in entries},
            self.expected,
        )
        self.assertIn(f'version "{VERSION}"', formula)
        self.assertNotIn("PLACEHOLDER", formula)

    def test_release_publishes_prepared_artifact(self):
        jobs = WORKFLOW["jobs"]
        upload = next(
            step
            for step in jobs["prepare-release"]["steps"]
            if step.get("uses", "").startswith("actions/upload-artifact@")
        )
        self.assertEqual(
            jobs["release-github"]["with"]["artifact_name"], upload["with"]["name"]
        )
        self.assertIn("prepare-release", jobs["release-github"]["needs"])

    def test_missing_archive_is_rejected(self):
        next((self.root / "pcl-artifacts").rglob("*linux-arm64.tar.gz")).unlink()
        result = self.prepare()
        self.assertNotEqual(result.returncode, 0, result.stdout)

    def test_duplicate_archive_is_rejected(self):
        (self.root / "pcl-artifacts" / f"pcl-{VERSION}-linux-arm64.tar.gz").write_bytes(
            b"duplicate"
        )
        result = self.prepare()
        self.assertNotEqual(result.returncode, 0, result.stdout)

    def test_invalid_manifests_are_rejected(self):
        result = self.prepare()
        self.assertEqual(result.returncode, 0, result.stderr)
        manifest = self.root / "release-artifacts" / "SHA256SUMS"
        original = manifest.read_text()
        lines = original.splitlines(keepends=True)
        for label, text in {
            "empty": "",
            "missing entry": "".join(lines[1:]),
            "duplicate entry": original + lines[0],
            "wrong digest": "0" * 64 + original[64:],
            "malformed line": original + "not a checksum\n",
        }.items():
            with self.subTest(label=label):
                manifest.write_text(text)
                result = self.checksums()
                self.assertNotEqual(result.returncode, 0, result.stdout)
        manifest.unlink()
        self.assertNotEqual(self.checksums().returncode, 0)

    def test_changed_or_missing_release_archive_is_rejected(self):
        result = self.prepare()
        self.assertEqual(result.returncode, 0, result.stderr)
        archive = self.root / "release-artifacts" / f"pcl-{VERSION}-macos-arm64.tar.gz"
        archive.write_bytes(b"changed after checksum generation")
        self.assertNotEqual(self.checksums().returncode, 0)
        archive.unlink()
        self.assertNotEqual(self.checksums().returncode, 0)


if __name__ == "__main__":
    unittest.main()
