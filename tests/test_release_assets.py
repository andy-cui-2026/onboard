# SPDX-FileCopyrightText: 2026 mimicverse.ai
# SPDX-License-Identifier: GPL-3.0-only

import gzip
import io
from pathlib import Path
import subprocess
import tarfile
from tempfile import TemporaryDirectory
from types import SimpleNamespace
import unittest
from unittest.mock import patch

from build import release_assets as release


def tar_data(*members):
    data = io.BytesIO()
    with tarfile.open(fileobj=data, mode='w') as archive:
        for name, content in members:
            entry = tarfile.TarInfo(name)
            entry.size = len(content)
            archive.addfile(entry, io.BytesIO(content))
    data.seek(0)
    return data


class ReleaseAssetsTest(unittest.TestCase):
    def test_release_exposes_only_independent_motion_methods(self):
        velocity = {"forward_mm_per_s": 100, "lateral_mm_per_s": 0, "yaw_mrad_per_s": 0}
        steps = [{"entry_id": "walk", "binding_id": "walk-binding", "allowed_targets": [velocity]},
                 {"entry_id": "transition", "binding_id": "transition-binding", "allowed_targets": [True]}]
        methods = [{"contract_id": step["entry_id"], "version": "1", "steps": [step]} for step in steps]
        actions = [{key: method[key] for key in ("contract_id", "version")} for method in methods]
        profile = {"motion_actions": actions, "skill": {"task_methods": methods}}
        commands = {"walk": ("1", {"kind": "walk", "targets": [velocity]}),
                    "transition": ("1", {"kind": "transition"})}
        self.assertEqual(release.direct_motion_actions(profile), commands)
        manual = profile | {"skill": {"task_methods": [methods[0] | {"manual_authorization_ms": 2000}, methods[1]]}}
        self.assertEqual(release.direct_motion_actions(manual),
                         commands | {"walk": ("1", {"kind": "manual_walk", "target": velocity})})
        sequence = {"contract_id": "group", "version": "1", "steps": steps}
        for changed in (
            methods + [sequence],
            methods + [sequence | {"locomotion_session": True}],
            [methods[0] | {"steps": [steps[0] | {"previous_result": {}}]}, methods[1]],
            methods[1:],
        ):
            with self.subTest(methods=changed), self.assertRaises(ValueError):
                release.direct_motion_actions(profile | {"skill": {"task_methods": changed}})

    def test_board_console_actions_match_the_direct_native_methods(self):
        velocity = {"forward_mm_per_s": 100, "lateral_mm_per_s": 0, "yaw_mrad_per_s": 0}
        goals = {"bipedal_walk": [velocity], "quadrupedal_walk": [velocity | {"forward_mm_per_s": 200}],
                 "bipedal_to_quadrupedal": [True], "quadrupedal_to_bipedal": [True]}
        methods = [{"contract_id": name, "version": "1", "manual_authorization_ms": 2000,
                    "steps": [{"entry_id": name, "allowed_targets": targets}]} for name, targets in goals.items()]
        native = {"motion_actions": [{"contract_id": name, "version": "1"} for name in goals],
                  "skill": {"task_methods": methods}}
        expected = release.direct_motion_actions(native)
        profile = {"inputs": [{"artifact": "onboard-console",
                               "arguments": ["--motion-actions", {"artifact": "actions"}]},
                              {"artifact": "skill-runtime", "config": {"settings": {"task_methods": methods}}}]}
        bipedal = {"kind": "manual_walk", "target": goals["bipedal_walk"][0]}
        quadrupedal = {"kind": "manual_walk", "target": goals["quadrupedal_walk"][0]}
        transition = {"kind": "manual_transition"}
        commands = [bipedal, quadrupedal, transition, transition]
        for label, payload in (
            ("approved", commands),
            ("walk and transition swapped", [transition, quadrupedal, bipedal, transition]),
            ("walk initial targets swapped", [quadrupedal, bipedal, transition, transition]),
            ("manual Walk replaced with a finite Walk", [{"kind": "walk", "targets": [velocity]}, *commands[1:]]),
            ("grouped command", [{"kind": "sequence"}, *commands[1:]]),
            ("wrong numeric type", [bipedal | {"target": velocity | {"lateral_mm_per_s": False}}, *commands[1:]]),
        ):
            data = release.encoded([{"contract_id": name, "method_version": "1", "command": command}
                                    for name, command in zip(goals, payload, strict=True)])
            by_id = {"actions": {"id": "actions", "executable": False, "build": {"sha256": release.digest(data)}}}
            with self.subTest(label=label), tarfile.open(fileobj=tar_data(("actions", data))) as archive:
                if label == "approved":
                    release.verify_board_motion_actions(archive, profile, by_id, expected)
                else:
                    with self.assertRaisesRegex(ValueError, "motion command differs.*bipedal_walk"):
                        release.verify_board_motion_actions(archive, profile, by_id, expected)

    def setUp(self):
        temporary = TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)

    def test_project_standalone_model_archives(self):
        args = SimpleNamespace(urdf=self.root / 'urdf.tgz', mjcf=self.root / 'mjcf.tgz', output=self.root / 'geometry')
        revision = b'1' * 40
        visual = 'meshes/visual/body.stl'
        collision = 'meshes/collision/foot.obj'
        urdf = b'<robot name="model"><mesh filename="meshes/visual/body.stl"/></robot>'
        mjcf = (b'<mujoco model="model"><asset><mesh file="meshes/visual/body.stl"/>'
                b'<mesh file="meshes/collision/foot.obj"/></asset></mujoco>')

        def pack(kind, entry, xml, meshes, rev=revision):
            rows = {entry: xml, 'NOTICE.txt': b'Revision: ' + rev + b'\n', **meshes}
            raw = tar_data(*[(f'model/{path}', data) for path, data in rows.items()])
            data = gzip.compress(raw.getvalue(), mtime=0)
            getattr(args, kind).write_bytes(data)
            return release.digest(data)

        args.urdf_sha256 = pack('urdf', 'robot.urdf', urdf, {visual: b'visual'})
        args.mjcf_sha256 = pack('mjcf', 'robot.xml', mjcf, {visual: b'visual', collision: b'collision'})
        pin = release.project_model_packages(args)
        manifest, inventory = release.read_description_projection(args.output, pin)
        self.assertEqual(release.json_object(manifest)['source']['packages'],
                         {'urdf': args.urdf_sha256, 'mjcf': args.mjcf_sha256})
        self.assertEqual(set(inventory), {*release.XML_ROOTS, visual, 'mjcf/collision/foot.obj'})
        self.assertIn(b'filename="../meshes/visual/body.stl"', (args.output / 'urdf/robot.urdf').read_bytes())
        self.assertIn(b'file="collision/foot.obj"', (args.output / 'mjcf/robot.xml').read_bytes())

        args.output = self.root / 'rejected'
        args.urdf_sha256 = '0' * 64
        with self.assertRaisesRegex(ValueError, 'URDF archive SHA-256 differs'):
            release.project_model_packages(args)
        args.urdf_sha256 = release.sha256_file(args.urdf)
        for geom, rev, error in [(b'different', revision, 'disagree on shared mesh'),
                                 (b'visual', b'2' * 40, 'different revisions')]:
            args.mjcf_sha256 = pack('mjcf', 'robot.xml', mjcf, {visual: geom, collision: b'collision'}, rev)
            with self.assertRaisesRegex(ValueError, error):
                release.project_model_packages(args)
        for footer in (revision + b'\nRevision: 123456789abc', revision + b'\ntrailing line'):
            args.mjcf_sha256 = pack('mjcf', 'robot.xml', mjcf, {visual: b'visual', collision: b'collision'}, footer)
            with self.assertRaisesRegex(ValueError, 'one final full Revision'):
                release.project_model_packages(args)
        self.assertFalse(args.output.exists())

    def test_deterministic_description_projection(self):
        source = self.root / 'source'
        source.mkdir()
        inputs = {'urdf/robot.urdf': b'<robot name="source"><mesh filename="../meshes/visual/body.stl"/></robot>',
                  'mjcf/robot.xml': b"<mujoco model='source'><worldbody/></mujoco>",
                  'meshes/visual/body.stl': b'mesh bytes', 'mjcf/simulation.json': b'{}\n',
                  'meshes/visual/unused.stl': b'not a runtime asset'}
        for name, content in inputs.items():
            path = source / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(content)
        manifest = release.encoded({'schema_version': release.DESCRIPTION_SCHEMA, 'purpose': 'inspection_preview',
            'files': [{'path': name, 'bytes': len(content), 'sha256': release.digest(content)}
                      for name, content in inputs.items()]})
        (source / 'manifest.json').write_bytes(manifest)
        subprocess.run(['git', 'init', '-q', '--initial-branch=model'], cwd=source, check=True)
        subprocess.run(['git', 'add', '--all'], cwd=source, check=True)
        subprocess.run(['git', '-c', 'user.name=Fixture', '-c', 'user.email=fixture@example.test',
                        'commit', '-qm', 'Description fixture'], cwd=source, check=True)
        args = SimpleNamespace(source=source, output=self.root / 'first', source_ref='refs/heads/model',
                               manifest_sha256=release.digest(manifest))
        first = release.project(args)
        projected_source = release.json_object((args.output / 'manifest.json').read_bytes())['source']
        self.assertEqual(set(projected_source), {'commit', 'tree', 'ref', 'purpose', 'manifest_sha256'})
        with self.assertRaises(FileExistsError):
            release.project(args)
        second_source = self.root / 'source-copy'
        subprocess.run(['git', 'clone', '-q', source, second_source], check=True)
        args.source = second_source
        args.output = self.root / 'second'
        self.assertEqual(first, release.project(args))
        self.assertEqual((args.output / 'urdf/robot.urdf').read_bytes(),
                         inputs['urdf/robot.urdf'].replace(b'"source"', b'"robot"'))
        self.assertEqual((args.output / 'meshes/visual/body.stl').read_bytes(), inputs['meshes/visual/body.stl'])
        for name in ('mjcf/simulation.json', 'meshes/visual/unused.stl'):
            self.assertFalse((args.output / name).exists())
        subprocess.run(['git', '-c', 'user.name=Fixture', '-c', 'user.email=fixture@example.test',
                        'commit', '--allow-empty', '-qm', 'Advance the checkout'], cwd=second_source, check=True)
        args.source_ref = 'HEAD^'
        args.output = self.root / 'wrong-ref'
        with self.assertRaisesRegex(ValueError, 'reference does not resolve'):
            release.project(args)
        self.assertFalse(args.output.exists())
        (second_source / 'untracked').write_text('dirty')
        args.source_ref = 'HEAD'
        with self.assertRaisesRegex(ValueError, 'Description checkout must be clean'):
            release.project(args)

    def test_paths_and_symlinks_cannot_escape_the_input_root(self):
        outside = self.root / 'outside'
        outside.write_text('outside')
        inputs = self.root / 'inputs'
        inputs.mkdir()
        (inputs / 'escape').symlink_to(outside)
        with self.assertRaisesRegex(ValueError, 'symlink'):
            release.confined_file(inputs, 'escape')
        with self.assertRaisesRegex(ValueError, 'Invalid relative path'):
            release.confined_file(inputs, '../outside')

    def test_description_rejects_a_mesh_ignored_by_its_fixed_tree(self):
        source = self.root / 'source'
        source.mkdir()
        mesh = 'meshes/visual/body.stl'
        inputs = {'urdf/robot.urdf': b'<robot name="source"><mesh filename="../meshes/visual/body.stl"/></robot>',
                  'mjcf/robot.xml': b'<mujoco model="source"/>', mesh: b'ignored mesh bytes'}
        for name, data in inputs.items():
            path = source / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(data)
        manifest = release.encoded({'schema_version': release.DESCRIPTION_SCHEMA, 'purpose': 'inspection_preview',
            'files': [{'path': name, 'bytes': len(data), 'sha256': release.digest(data)}
                      for name, data in inputs.items()]})
        (source / 'manifest.json').write_bytes(manifest)
        (source / '.gitignore').write_text(f'/{mesh}\n')
        subprocess.run(['git', 'init', '-q'], cwd=source, check=True)
        subprocess.run(['git', 'add', '--all'], cwd=source, check=True)
        subprocess.run(['git', '-c', 'user.name=Fixture', '-c', 'user.email=fixture@example.test',
                        'commit', '-qm', 'Description without its ignored mesh'], cwd=source, check=True)
        self.assertEqual(subprocess.check_output(['git', 'status', '--porcelain'], cwd=source), b'')
        args = SimpleNamespace(source=source, output=self.root / 'projection', source_ref='HEAD',
                               manifest_sha256=release.digest(manifest))
        with self.assertRaisesRegex(ValueError, f'Description source tree has no regular file: {mesh}'):
            release.project(args)
        self.assertFalse(args.output.exists())

    def test_duplicate_json_and_tar_members_are_rejected(self):
        with self.assertRaisesRegex(ValueError, 'Duplicate JSON key'):
            release.json_object(b'{"receipt": {"sha256": "a", "sha256": "b"}}')
        with tarfile.open(fileobj=tar_data(('asset', b'a'), ('asset', b'b'))) as archive:
            with self.assertRaisesRegex(ValueError, 'Duplicate archive member'):
                release.check_archive(archive)

    def test_duplicate_board_artifact_ids_and_paths_are_rejected(self):
        cases = (({'id': 'a'}, {'id': 'a', 'path': 'b'}, 'ID'),
                 ({'id': 'a'}, {'id': 'b', 'path': 'a'}, 'path'))
        for first, second, field in cases:
            with self.subTest(field=field), self.assertRaisesRegex(ValueError, f'Duplicate Board artifact {field}'):
                release.board_inventory([self.board_artifact(item) for item in (first, second)])

    def test_archive_excludes_unselected_evidence(self):
        evidence = self.root / 'evidence'
        for target, names in (('board', release.BOARD_EVIDENCE), ('native', release.NATIVE_EVIDENCE)):
            for name in names:
                path = evidence / target / name
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_text('selected')
        (evidence / 'native/decoy.json').write_text('unselected')
        board_manifest = self.root / 'board.json'
        projection = self.root / 'description.json'
        for path in (board_manifest, projection):
            path.write_text('{}\n')
        tar = self.root / 'release-evidence.tar'
        fixed = {'board/release.json': board_manifest.read_bytes(),
                 'description/manifest.json': projection.read_bytes(),
                 'board/build-records.json': b'approved Board bytes',
                 'native/materials.json': b'approved Native bytes'}
        release.stage_evidence(tar, evidence, fixed)
        with tarfile.open(tar) as archive:
            self.assertNotIn('native/decoy.json', archive.getnames())
            for name, data in fixed.items():
                self.assertEqual(archive.extractfile(name).read(), data)

    def board_artifact(self, fields):
        return {'executable': True, 'build': {'repository': release.ONBOARD_REPOSITORY,
                'source_commit': 'a' * 40, 'platform': 'linux-aarch64', 'sha256': '1' * 64,
                'version': 'fixture', 'contract_version': 'fixture', 'evidence_sha256': '2' * 64, 'sdk_inputs': []},
                **fields}

    def hardware_sdk(self, version, digest):
        return {'asset': f'onboard-hardware-sdk-{version}.crate',
                'build': {'cargo_package': 'onboard-hardware-sdk', 'version': version, 'sha256': digest,
                          'evidence_sha256': 'e' * 64, 'sdk_inputs': [], 'platform': None}}

    def test_executables_use_the_selected_onboard_and_supplier_sources(self):
        onboard = {'commit': 'a' * 40, 'tree': 'b' * 40}
        skill_commit, skill_tree = 'c' * 40, 'd' * 40
        handoff = {'source_commit': skill_commit, 'source_tree': skill_tree,
                   'runtime': {'linux-aarch64': {'sha256': 'e' * 64}, 'linux-x86_64': {'sha256': 'f' * 64}}}
        board = {name: self.board_artifact({'id': name})['build']
                 for name in ('onboard', 'robot-control', 'onboard-console', 'skill-runtime',
                              'onboard-task', 'onboard-recorder', 'gimbal-control')}
        for name, pin in (('robot-control', '1'), ('gimbal-control', '2')):
            board[name].update(repository=release.CONTROL_REPOSITORY, role=name, source_commit='3' * 40,
                               source_tree='4' * 40, contract_version='1', sha256=pin * 64)
        board['skill-runtime'].update(repository=release.SKILL_REPOSITORY, source_commit=skill_commit, sha256='e' * 64)
        native = {name: {'repository': release.ONBOARD_REPOSITORY, 'source_commit': onboard['commit'],
                         'source_tree': onboard['tree'], 'sha256': '1' * 64, 'path': f'bin/{name}'}
                  for name in ('control', 'console', 'skill')}
        native['control'].update(repository=release.CONTROL_REPOSITORY)
        native['skill'].update(repository=release.SKILL_REPOSITORY, source_commit=skill_commit,
                               source_tree=skill_tree, sha256='f' * 64)
        self.assertEqual(release.verify_elf_sources(board, native, onboard, handoff),
                         {'commit': skill_commit, 'tree': skill_tree})
        cases = ((board, 'gimbal-control', 'source_commit', '0' * 40, 'same supplier release'),
                 (board, 'robot-control', 'role', 'gimbal-control', 'Unexpected Board Control role'),
                 (board, 'robot-control', 'repository', release.ONBOARD_REPOSITORY, 'Unexpected executable repository'),
                 (native, 'control', 'repository', release.ONBOARD_REPOSITORY, 'Unexpected executable repository'),
                 (board, 'onboard-console', 'repository', 'fixture/unknown', 'Unexpected executable repository'),
                 (board, 'onboard-console', 'platform', 'linux-x86_64', 'Invalid Board artifact build platform'),
                 (board, 'onboard-console', 'source_tree', '0' * 40, 'Executable source tree differs'),
                 (native, 'skill', 'source_tree', '0' * 40, 'Executable source tree differs'),
                 (native, 'console', 'sha256', 'not-a-sha', 'Invalid artifact build SHA-256'))
        for records, name, field, value, message in cases:
            with self.subTest(name=name, field=field), patch.dict(records[name], {field: value}):
                with self.assertRaisesRegex(ValueError, message):
                    release.verify_elf_sources(board, native, onboard, handoff)
        native['replacement'] = native.pop('console')
        with self.assertRaisesRegex(ValueError, 'Invalid Native executable roles'):
            release.verify_elf_sources(board, native, onboard, handoff)

    def test_board_release_requires_the_task_cli_and_recorder_as_executables(self):
        identity = {'commit': 'a' * 40, 'tree': 'b' * 40}
        native = release.encoded({'schema_version': 1, 'target': 'linux-x86_64',
                                  'onboard': {'source_commit': identity['commit'], 'source_tree': identity['tree']},
                                  'executables': {role: {} for role in ('control', 'console', 'skill')}})
        names = ('onboard', 'robot-control', 'onboard-console', 'skill-runtime', 'onboard-task', 'onboard-recorder')
        with tarfile.open(fileobj=tar_data(('onboard-simulation/release.json', native))) as archive:
            for name, role in (('onboard-task', 'task'), ('onboard-recorder', 'recorder')):
                for present in (False, True):
                    entries = [self.board_artifact({'id': other}) for other in names if other != name]
                    if present:
                        entries.append(self.board_artifact({'id': name, 'executable': False}))
                    manifest = {'release': {'board_runtime': {'artifacts': entries}}}
                    with self.subTest(name=name, present=present), self.assertRaisesRegex(
                            ValueError, f'Missing Board executable roles: {role}$'):
                        release.verify_targets(None, archive, manifest, {}, None, None, identity, None,
                                               materials_bytes=b'', materials_sha='')

    def test_board_providers_use_the_selected_hwi_release_and_sdk(self):
        pin, sdk_sha = 'c' * 64, 'd' * 64
        sdk = self.hardware_sdk('0.9.0', sdk_sha)
        board = {'sdks': {'hardware_interface': [sdk]}}
        assets = {sdk['asset']: sdk_sha}
        supply = {'backend_version': '0.13.2', 'sdk_version': '0.9.0', 'artifacts': assets}
        entries = []
        for name, wire, config, digest in (('camera', 'ONBCAM01', 'hwi-camera-config-v1', '1' * 64),
                                           ('tactile', 'ONBTAC01', 'hwi-tactile-config-v2', '2' * 64),
                                           ('attitude', release.HWI_ATTITUDE_WIRE, 'hwi-attitude-config-v3', '3' * 64)):
            identifier = release.HWI_ATTITUDE if name == 'attitude' else name
            item = self.board_artifact({'id': identifier, 'config_version': config})
            item['build'].update(repository=None, source_commit=None, hardware_release_sha256=pin,
                                 version='0.13.2', contract_version=wire,
                                 evidence_sha256='5' * 64, sha256=digest, sdk_inputs=[sdk_sha])
            entries.append(item)
            assets[f'onboard-{name}-provider-linux-aarch64'] = digest
        by_id, _ = release.board_inventory(entries)
        profile = {'media': {'front': {'artifact': 'camera'}, 'left': {'artifact': 'tactile'}}}
        self.assertEqual(release.verify_hwi_providers(by_id, board, profile, supply, pin),
                         {'camera', 'tactile', release.HWI_ATTITUDE})
        for field, value in (('sha256', '2' * 64), ('hardware_release_sha256', '0' * 64),
                             ('version', '0.13.1'), ('sdk_inputs', []), ('contract_version', 'ONBTAC01')):
            with self.subTest(field=field), patch.dict(by_id['camera']['build'], {field: value}), self.assertRaises(ValueError):
                release.verify_hwi_providers(by_id, board, profile, supply, pin)
        with patch.dict(by_id['camera']['build'], repository=release.ONBOARD_REPOSITORY,
                        source_commit='0' * 40), self.assertRaisesRegex(ValueError, 'Invalid Hardware Interface'):
            release.board_inventory(entries)
        with self.assertRaisesRegex(ValueError, 'pinned HWI release manifest'):
            release.verify_hwi_providers(by_id, board, profile, None, None)
        with patch.dict(sdk['build'], {'sha256': '0' * 64}), self.assertRaisesRegex(ValueError, 'Board hardware SDK'):
            release.verify_hwi_providers(by_id, board, profile, supply, pin)

    def test_board_build_records_bind_provider_evidence_and_the_approval_bytes(self):
        item = self.board_artifact({'id': 'camera'})
        approved = release.encoded({'schema_version': 2, 'records': [item['build']]})
        sha = release.digest(approved)
        manifest = {'build_records_sha256': sha,
                    'release': {'board_runtime': {'artifacts': [item]}, 'sdks': {}}}
        release.verify_board_build_records(manifest, approved, sha)
        with self.assertRaisesRegex(ValueError, 'approved build records SHA-256 differs'):
            release.verify_board_build_records(manifest, approved + b'\n', sha)
        with patch.dict(item['build'], evidence_sha256='3' * 64), self.assertRaisesRegex(
                ValueError, 'build record differs from approval'):
            release.verify_board_build_records(manifest, approved, sha)

    def test_native_materials_bind_the_supplier_receipt_and_runtime_files(self):
        from simulation.control_supply import BYTECODE_HEADER, CONTROL_EXECUTABLE, CONTROL_TARGET, PYTHON_MAGIC, RUNTIME_FILES

        sdk = {'repository': release.CONTROL_REPOSITORY, 'source_commit': '1' * 40, 'sha256': '2' * 64}
        control = {'repository': release.CONTROL_REPOSITORY, 'source_commit': '3' * 40,
                   'source_tree': '4' * 40, 'sha256': '5' * 64}
        runtime = {path: (BYTECODE_HEADER if path.endswith('.pyc') else b'') + path.encode()
                   for path in RUNTIME_FILES}
        build = release.encoded({'repository': control['repository'], 'source_commit': control['source_commit'],
                                 'source_tree': control['source_tree'], 'artifact_sha256': control['sha256'],
                                 'role': CONTROL_EXECUTABLE, 'target': CONTROL_TARGET, 'version': 'fixture',
                                 'archives': {'onboard-robot-control-sdk': sdk},
                                 'python': {'version': '3.12.0', 'bytecode_magic': PYTHON_MAGIC},
                                 'runtime_files': {path: release.digest(data) for path, data in runtime.items()}})
        control['source_build_record_sha256'] = release.digest(build)
        materials = release.encoded({'schema_version': 1, 'profile_sha256': '6' * 64,
                                     'executables': {'control': control}})
        sha = release.digest(materials)
        manifest = {'materials_sha256': sha, 'source_profile_sha256': '6' * 64,
                    'executables': {'control': control | {'path': 'bin/' + CONTROL_EXECUTABLE}}}
        prefix = 'onboard-simulation/'
        files = {'bin/build.json': build, **runtime}
        with tarfile.open(fileobj=tar_data(*((prefix + path, data) for path, data in files.items()))) as archive:
            release.verify_native_inputs(archive, prefix, manifest, materials, sha, sdk)
            with self.assertRaisesRegex(ValueError, 'approved materials SHA-256 differs'):
                release.verify_native_inputs(archive, prefix, manifest, materials + b'\n', sha, sdk)
            with self.assertRaisesRegex(ValueError, 'Control SDK differs'):
                release.verify_native_inputs(archive, prefix, manifest, materials, sha, sdk | {'sha256': '7' * 64})

    def test_wrong_elf_architectures_are_rejected(self):
        for expected, actual in ((183, 62), (62, 183)):
            header = b'\x7fELF\x02\x01\x01' + bytes(11) + actual.to_bytes(2, 'little')
            with tarfile.open(fileobj=tar_data(('console', header))) as archive:
                with self.assertRaisesRegex(ValueError, 'executable architecture differs'):
                    release.require_elf(archive, 'console', expected)

    def test_input_record_types_and_skill_ids_are_checked(self):
        with self.assertRaisesRegex(ValueError, 'Invalid Board executable flag'):
            release.board_inventory([self.board_artifact({'id': 'console', 'executable': 'false'})])
        with self.assertRaisesRegex(ValueError, 'Invalid Description file record'):
            release.manifest_inventory({'files': [{'path': 'x', 'bytes': True, 'sha256': 'a' * 64}]})
        with self.assertRaisesRegex(ValueError, 'Duplicate Skill entry ID'):
            release.skill_ids([{'id': 'walk'}, {'id': 'walk'}])

    def test_tar_unsafe_names_and_member_types_are_rejected(self):
        for name, member_type in (('/asset', tarfile.REGTYPE), ('../asset', tarfile.REGTYPE),
                                  ('asset', tarfile.SYMTYPE), ('asset', tarfile.LNKTYPE), ('asset', tarfile.CHRTYPE)):
            data = io.BytesIO()
            with tarfile.open(fileobj=data, mode='w') as archive:
                entry = tarfile.TarInfo(name)
                entry.type = member_type
                archive.addfile(entry)
            data.seek(0)
            with self.subTest(name=name, member_type=member_type), tarfile.open(fileobj=data) as archive:
                with self.assertRaisesRegex(ValueError, 'Invalid relative path|Unsupported archive member type'):
                    release.check_archive(archive)

    def test_seal_requires_the_skill_handoff_and_board_to_share_the_control_sdk(self):
        sdk_name = 'onboard-robot-control-sdk-0.1.0.crate'
        control = {'source_commit': '1' * 40, 'sha256': '2' * 64}
        hardware_sha = '3' * 64
        task_api, skill_sdk = '6' * 64, '7' * 64
        selected = {'hardware_interface': [self.hardware_sdk('0.12.0', hardware_sha)],
                    'robot_control': [{'asset': sdk_name, 'build': control}],
                    'skill_execution': [{'build': {'sha256': digest}} for digest in (skill_sdk, task_api)]}
        board = {'onboard': {'sdk_inputs': []},
                 'robot-control': {'sdk_inputs': [hardware_sha, control['sha256'], skill_sdk, task_api]},
                 'gimbal-control': {'sdk_inputs': [hardware_sha, control['sha256']]},
                 'skill-runtime': {'sdk_inputs': [control['sha256']]}}
        runtime_input = {'path': f'inputs/{sdk_name}', **control}
        handoff = {'robot_control': {'sdk': runtime_input},
                   'archives': {'task_api': {'sha256': task_api}, 'skill_sdk': {'sha256': skill_sdk}}}
        release.verify_control_sdk_inputs(board, selected, handoff)
        for field, value in (('path', 'inputs/onboard-robot-control-sdk-0.2.0.crate'),
                             ('source_commit', '4' * 40), ('sha256', '5' * 64)):
            with self.subTest(field=field), patch.dict(runtime_input, {field: value}):
                with self.assertRaisesRegex(ValueError, 'Skill Runtime Control SDK differs'):
                    release.verify_control_sdk_inputs(board, selected, handoff)
        for role, inputs in (('robot-control', [hardware_sha, control['sha256']]),
                             ('gimbal-control', [hardware_sha, control['sha256'], skill_sdk, task_api])):
            with self.subTest(role=role), patch.dict(board[role], sdk_inputs=inputs):
                with self.assertRaisesRegex(ValueError, f'Board Control SDK inputs differ: {role}'):
                    release.verify_control_sdk_inputs(board, selected, handoff)
        with patch.dict(board['skill-runtime'], sdk_inputs=['5' * 64]):
            with self.assertRaisesRegex(ValueError, 'Skill Runtime Control SDK differs'):
                release.verify_control_sdk_inputs(board, selected, handoff)
        hardware = selected['hardware_interface'][0]['build']
        for field, value in (('cargo_package', 'onboard-robot-control-sdk'), ('version', '0.12.1'),
                             ('source_commit', '1' * 40), ('evidence_sha256', 'unapproved')):
            with self.subTest(field=field), patch.dict(hardware, {field: value}), self.assertRaisesRegex(
                    ValueError, 'Invalid approved Board Hardware Interface SDK archive'):
                release.verify_control_sdk_inputs(board, selected, handoff)

    def test_seal_publication_rechecks_identity_and_preserves_existing_output(self):
        identity = {'commit': 'a' * 40, 'tree': 'b' * 40}
        stage, output = self.root / 'stage', self.root / 'output'
        stage.mkdir()
        with patch.object(release, 'checkout_identity', return_value=('a' * 40, 'c' * 40)):
            with self.assertRaisesRegex(ValueError, 'checkout changed during sealing'):
                release.publish_stage(stage, output, identity)
        self.assertFalse(output.exists())
        output.mkdir()
        with patch.object(release, 'checkout_identity', return_value=('a' * 40, 'b' * 40)):
            with self.assertRaises(FileExistsError):
                release.publish_stage(stage, output, identity)
        self.assertTrue(stage.is_dir())

    def test_seal_publishes_projection_and_supplier_digest_without_supplier_manifest(self):
        identity = {'commit': 'a' * 40, 'tree': 'b' * 40}
        source = {'commit': 'c' * 40, 'tree': 'd' * 40}
        projection = release.encoded({'source': source, 'transform': 'fixture'})
        board = self.root / 'board'
        evidence = self.root / 'evidence'
        board.mkdir()
        for target, names in (('board', release.BOARD_EVIDENCE), ('native', release.NATIVE_EVIDENCE)):
            for name in names:
                path = evidence / target / name
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_bytes(b'{}')
        board_archive = board / 'board-runtime.tar'
        board_archive.write_bytes(tar_data().read())
        native = self.root / 'simulation-fixture.tar.gz'
        native.write_bytes(gzip.compress(tar_data().read()))
        records = self.root / 'build-records.json'
        records.write_bytes(release.encoded({'schema_version': 2, 'records': []}))
        (board / 'release.json').write_bytes(release.encoded({
            'archive_sha256': release.sha256_file(board_archive),
            'build_records_sha256': release.sha256_file(records),
            'release': {'schema_version': 7, 'release_version': '0.1.0-rc.1', 'robot': 'm3.2',
                        'board_runtime': {'artifacts': []}, 'sdks': {}},
        }))
        materials, skill, supplier = [self.root / f'{name}.json' for name in ('materials', 'skill', 'supplier')]
        for path in (materials, skill, evidence / 'board/chrome.json'):
            path.write_bytes(b'{"observed":{}}')
        supplier.write_bytes(release.encoded({'status': 'released', 'backend_version': '0.18.0',
                                               'sdk_version': '0.12.0', 'release': {'tag': 'v0.18.0'}}))
        pin = release.sha256_file(supplier)
        args = SimpleNamespace(board=board, simulation=native, build_records=records, evidence=evidence,
                               build_records_sha256=release.sha256_file(records), simulation_materials=materials,
                               simulation_materials_sha256=release.sha256_file(materials), description=self.root,
                               description_sha256=release.digest(projection), skill_handoff=skill,
                               skill_handoff_sha256=release.sha256_file(skill), hwi_manifest=supplier,
                               hwi_manifest_sha256=pin, output=self.root / 'output')
        targets = ({'scene': {}}, 'f' * 64, {}, set(), source)
        with patch.object(release, 'checkout_identity', return_value=(identity['commit'], identity['tree'])), \
             patch.object(release, 'read_description_projection', return_value=(projection, {})), \
             patch.object(release, 'verify_targets', return_value=targets), patch.object(release, 'verify_replays'):
            args.hwi_manifest_sha256 = '0' * 64
            with self.assertRaisesRegex(ValueError, 'HWI release manifest SHA-256 differs'):
                release.seal(args)
            self.assertFalse(args.output.exists())
            args.hwi_manifest_sha256 = pin
            mismatched = ({'scene': {}, 'release_names': release.linux_release_names('0.1.0-rc.2')}, *targets[1:])
            with patch.object(release, 'verify_targets', return_value=mismatched):
                with self.assertRaisesRegex(ValueError, 'Native and Board release names differ'):
                    release.seal(args)
            self.assertFalse(args.output.exists())
            self.assertEqual(release.seal(args), release.sha256_file(args.output / 'release-manifest.json'))
            for unbound in ({'commit': source['commit']}, {'packages': {'urdf': 'e' * 64, 'mjcf': 'f' * 64}}):
                unchecked = release.encoded({'source': unbound})
                with self.subTest(source=unbound), patch.object(
                        release, 'read_description_projection', return_value=(unchecked, {})), \
                     self.assertRaisesRegex(ValueError, 'requires a Description Git projection'):
                    release.seal(args)
        index = release.load(args.output, 'release-manifest.json')
        archive_name = 'onboard-v0.1.0-rc.1-linux-x86_64.tar.gz'
        self.assertEqual(index['release_names'], {
            'release_version': '0.1.0-rc.1', 'tag': 'v0.1.0-rc.1', 'title': 'Onboard v0.1.0-rc.1',
            'platform': 'linux-x86_64', 'archive': archive_name,
        })
        self.assertEqual(index['targets']['linux-x86_64']['archive'], release.file_record(args.output / archive_name))
        self.assertEqual((args.output / archive_name).read_bytes(), native.read_bytes())
        self.assertIn(f'{release.sha256_file(native)}  {archive_name}\n', (args.output / 'SHA256SUMS').read_text())
        self.assertEqual(index['provenance']['description'], source | {
            'runtime_manifest_sha256': args.description_sha256, 'transform': 'fixture'})
        self.assertEqual(index['provenance']['hardware_interface'], {
            'release_tag': 'v0.18.0', 'manifest_sha256': pin})
        with tarfile.open(args.output / 'release-evidence.tar') as archive:
            self.assertNotIn('hardware-interface/manifest.json', archive.getnames())

    def test_dirty_checkout_and_archive_identity_are_rejected(self):
        def git(*args):
            return subprocess.check_output(['git', *args], cwd=self.root, text=True)

        git('init', '-q')
        git('-c', 'user.name=Fixture', '-c', 'user.email=fixture@example.test',
            'commit', '--allow-empty', '-m', 'Fixture')
        (self.root / 'untracked').write_text('dirty')
        with patch('build.cargo_manifest.CHECKOUT', self.root):
            with self.assertRaisesRegex(ValueError, 'clean Onboard checkout'):
                release.seal(SimpleNamespace())
        manifest = release.encoded({'schema_version': 1, 'target': 'linux-x86_64',
                                     'onboard': {'source_commit': 'a' * 40, 'source_tree': 'b' * 40}})
        with tarfile.open(fileobj=tar_data(('onboard-simulation/release.json', manifest))) as archive:
            with self.assertRaisesRegex(ValueError, 'Onboard provenance differs'):
                release.verify_targets(None, archive, None, None, None, None,
                                       {'commit': 'c' * 40, 'tree': 'd' * 40}, None,
                                       materials_bytes=b'', materials_sha='')


if __name__ == '__main__':
    unittest.main()
