# SPDX-FileCopyrightText: 2026 mimicverse.ai
# SPDX-License-Identifier: GPL-3.0-only

"""Regression tests for the desktop simulation export Profile."""

from hashlib import sha256
import json
from pathlib import Path
from tempfile import TemporaryDirectory
import unittest

from simulation.control_supply import CONTROL_EXECUTABLE, CONTROL_REPOSITORY, CONTROL_TARGET, RUNTIME_FILES
from simulation.export_release import (
    BINARIES, stage_binaries, validate_desktop_browser, validate_onnx_runtime_payload,
)
from simulation.launch import stage_payload


class SupplierRuntimeTests(unittest.TestCase):
    def test_stages_the_approved_receipt_and_runtime_bytes(self):
        with TemporaryDirectory() as temporary:
            root = Path(temporary)
            supplier = root / "supplier"
            (supplier / "bin").mkdir(parents=True)
            header = b"\x7fELF\x02\x01\x01" + bytes(11) + (62).to_bytes(2, "little") + bytes(44)
            roles = {}
            executables = {}
            for role in ("control", "console", "skill"):
                binary = supplier / "bin" / BINARIES[role]
                binary.write_bytes(header + role.encode())
                executables[role] = str(binary)
                roles[role] = {"repository": "mimicverse/onboard", "source_commit": "a" * 40,
                               "source_tree": "b" * 40, "sha256": sha256(binary.read_bytes()).hexdigest()}
            control = roles["control"]
            control["repository"] = CONTROL_REPOSITORY
            runtime = {}
            for name in RUNTIME_FILES:
                file = supplier / name
                file.parent.mkdir(parents=True, exist_ok=True)
                file.write_bytes(name.encode())
                runtime[name] = sha256(file.read_bytes()).hexdigest()
            build = {key: control[key] for key in ("repository", "source_commit", "source_tree")}
            build.update(target=CONTROL_TARGET, role=CONTROL_EXECUTABLE, version="0.1.0",
                         artifact_sha256=control["sha256"], python={"version": "3.12.14"},
                         archives={"onboard-robot-control-sdk": {"source_commit": "c" * 40, "sha256": "d" * 64}},
                         runtime_files=runtime)
            receipt = json.dumps(build, indent=1).encode() + b"\n\n"
            (supplier / "bin/build.json").write_bytes(receipt)
            control["source_build_record_sha256"] = sha256(receipt).hexdigest()

            package = root / "verified"
            stage_binaries(package, {"executables": executables.copy()}, roles)
            self.assertEqual((package / "bin/build.json").read_bytes(), receipt)
            for name in runtime:
                self.assertEqual((package / name).read_bytes(), (supplier / name).read_bytes())
            duplicate = receipt.replace(b'"archives": {', b'"archives": {},\n "archives": {', 1)
            (supplier / "bin/build.json").write_bytes(duplicate)
            duplicate_control = control | {"source_build_record_sha256": sha256(duplicate).hexdigest()}
            with self.assertRaisesRegex(ValueError, "Duplicate JSON key: archives"):
                stage_binaries(root / "ambiguous", {"executables": executables.copy()},
                               roles | {"control": duplicate_control})

            (supplier / "bin/build.json").write_bytes(receipt)
            (supplier / "simulation/mujoco/world.py").write_bytes(b"changed supplier file")
            with self.assertRaisesRegex(ValueError, "Simulation release digest differs"):
                stage_binaries(root / "rejected", {"executables": executables.copy()}, roles)


class OnnxRuntimeNoticeTests(unittest.TestCase):
    def test_requires_both_pinned_notices_next_to_the_runtime(self):
        with TemporaryDirectory() as temporary:
            root = Path(temporary)
            source = root / "source"
            package = root / "package"
            files = {
                "scene/scene.json": b"scene",
                "runtime/ort.so": b"runtime",
                "runtime/ort-license": b"license",
                "runtime/ort-notices": b"third-party notices",
            }
            inventory = {}
            for member, content in files.items():
                path = source / member
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_bytes(content)
                inventory[member] = sha256(content).hexdigest()
            profile = {
                "control": {"control": {"device": {"policy_setup": {"runtime": "payload/runtime/ort.so"}}}},
                "payload": {"directory": str(source), "sha256": inventory},
                "scene": "payload/scene/scene.json",
            }

            stage_payload(profile, package, stage_scene=lambda *_: None)
            validate_onnx_runtime_payload(package, profile)
            for member in ("runtime/ort-license", "runtime/ort-notices"):
                self.assertEqual((package / "payload" / member).read_bytes(), files[member])
                with self.subTest(member=member):
                    pin = inventory.pop(member)
                    with self.assertRaisesRegex(ValueError, f"locked ONNX Runtime notice: {member}"):
                        validate_onnx_runtime_payload(package, profile)
                    inventory[member] = pin
                    (package / "payload" / member).write_bytes(b" \n")
                    with self.assertRaisesRegex(ValueError, f"locked ONNX Runtime notice: {member}"):
                        validate_onnx_runtime_payload(package, profile)
                    (package / "payload" / member).write_bytes(files[member])


class DesktopBrowserTests(unittest.TestCase):
    command = ["/usr/bin/chromium", "--user-data-dir={profile}"]

    def test_existing_browser_omits_the_browser_command(self):
        validate_desktop_browser({})
        for invalid in (None, [], "chromium", ["chromium"], ["/usr/bin/chromium", 5]):
            with self.subTest(browser=invalid), self.assertRaises(ValueError):
                validate_desktop_browser({"browser": invalid})

    def test_accepts_a_visible_browser_with_a_private_profile(self):
        validate_desktop_browser({"browser": [*self.command, "--ozone-platform=x11"]})

    def test_rejects_options_that_suppress_the_desktop_window(self):
        for flag in ("--headless", "--headless=new", "-headless", "--ozone-platform=headless",
                     "--ozone-platform-hint=headless", "--no-startup-window", "--silent-launch",
                     "--start-minimized"):
            with self.subTest(flag=flag), self.assertRaisesRegex(ValueError, "visible window"):
                validate_desktop_browser({"browser": [*self.command, flag]})

    def test_rejects_missing_or_overridden_private_profile(self):
        executable, private = self.command
        for flags in ([], ["--user-data-dir=/tmp/chrome"], [private, private],
                      [private, "-user-data-dir=/tmp/chrome"]):
            with self.subTest(flags=flags), self.assertRaisesRegex(ValueError, "private launcher profile"):
                validate_desktop_browser({"browser": [executable, *flags]})

    def test_rejects_the_end_of_options_before_the_private_profile(self):
        executable, private = self.command
        with self.assertRaisesRegex(ValueError, "options must precede"):
            validate_desktop_browser({"browser": [executable, "--", private]})
