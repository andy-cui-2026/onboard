# SPDX-FileCopyrightText: 2026 mimicverse.ai
# SPDX-License-Identifier: GPL-3.0-only

"""Project Description assets and package an Onboard software release."""
import argparse
import hashlib
import io
import json
import posixpath
from pathlib import Path, PurePosixPath
import re
import shutil
import subprocess
import sys
import tarfile
import tempfile
import xml.etree.ElementTree as ET
from xml.parsers import expat

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from build.board_artifacts import sha256_file
from build.cargo_manifest import checkout_identity
from build.locked_json import json_object, reject_constant, unique_object
from build.motion_profile import direct_motion_actions, direct_motion_commands
from simulation.camera_supply import CAMERA_BUILD_RECORD, CAMERA_EXECUTABLE, read_camera_build
from simulation.control_supply import BYTECODE_HEADER, CONTROL_REPOSITORY, read_control_build
from simulation.launch import camera_provider_settings

XML_ROOTS = {'urdf/robot.urdf': ('robot', 'name'), 'mjcf/robot.xml': ('mujoco', 'model')}
SCHEMA = 'onboard.description-runtime/v1'
DESCRIPTION_SCHEMA = 'solidworks-to-urdf.model-distribution-manifest/v1'
MESH_PATH = re.compile(r'(?:meshes/visual/[A-Za-z0-9_.-]+\.stl|mjcf/collision/[A-Za-z0-9_.-]+\.obj)')
REJECTIONS = ('changed-model', 'missing-model', 'old-report', 'wrong-platform')
STARTS = ('alpha', 'beta')
BOARD_EVIDENCE = ('profile.json', 'install.json', 'inspect.json', 'readback.json', 'chrome.json',
                  'wrong-host.stderr', 'missing-archive.stderr', 'wrong-archive.stderr')
NATIVE_EVIDENCE = ('readback.json',
                   *(f'replays/{run}/readback.json' for run in (*STARTS, *REJECTIONS)),
                   *(f'replays/{run}/browser/action-preflight.json' for run in STARTS))
ONBOARD_REPOSITORY = 'mimicverse/onboard'
LINUX_SIMULATION_TARGET = 'linux-x86_64'
SKILL_REPOSITORY = 'mimicverse/onboard-skill-execution'
HARDWARE_SDK = 'onboard-hardware-sdk'
HWI_ATTITUDE_WIRE = 'onboard-body-attitude-v2'
HWI_ATTITUDE = 'onboard-attitude-provider'
HWI_PROVIDERS = {
    'ONBCAM01': ('hwi-camera-config-v1', 'onboard-camera-provider-linux-aarch64'),
    'ONBTAC01': ('hwi-tactile-config-v2', 'onboard-tactile-provider-linux-aarch64'),
    HWI_ATTITUDE_WIRE: ('hwi-attitude-config-v3', 'onboard-attitude-provider-linux-aarch64'),
}
BOARD_ROLES = {'robot-control': 'control', 'onboard-console': 'console', 'skill-runtime': 'skill',
               'onboard-realtime-relay': 'realtime_relay',
               'onboard': 'installer', 'onboard-task': 'task', 'onboard-recorder': 'recorder',
               'gimbal-control': 'gimbal'}
NATIVE_ROLES = {'control', 'console', 'skill', 'realtime_relay', 'camera_provider'}
REQUIRED_ROLES = {'control', 'console', 'skill'}
REQUIRED_BOARD_ROLES = REQUIRED_ROLES | {'installer', 'task', 'recorder'}
EXCLUDED_EXAMPLES = {'uv.lock', 'evaluation.toml', 'input-lock.toml', 'flat_walk.toml'}
TAG = re.compile(rb"<[\w:.-]+(?P<attributes>(?:[^>\"']|\"[^\"]*\"|'[^']*')*)>")
ATTRIBUTE = re.compile(rb"([\w:.-]+)\s*=\s*([\"'])(.*?)\2", re.DOTALL)


def digest(data):
    return hashlib.sha256(data).hexdigest()


def encoded(value):
    return (json.dumps(value, indent=2, sort_keys=True) + '\n').encode()


def linux_release_names(version):
    if not re.fullmatch(r'[0-9]+(?:\.[0-9]+)+(?:-[0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*)?'
                        r'(?:\+[0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*)?', version):
        raise ValueError('Invalid release version; use a version such as 1.2.3 without the v prefix')
    tag = f'v{version}'
    return {'release_version': version, 'tag': tag, 'title': f'Onboard {tag}',
            'platform': LINUX_SIMULATION_TARGET, 'archive': f'onboard-{tag}-{LINUX_SIMULATION_TARGET}.tar.gz'}


def neutral_root(data, tag, attribute):
    parser = expat.ParserCreate()
    location = []

    def record_start(name, attributes):
        if location:
            return
        if name != tag or attribute not in attributes:
            raise ValueError(f'Expected the {tag} root identity {attribute}')
        location.append(parser.CurrentByteIndex)

    parser.StartElementHandler = record_start
    parser.Parse(data, True)
    root = TAG.match(data, location[0])
    if root is None:
        raise ValueError(f'Cannot locate the {tag} root attributes')
    offset = root.start('attributes')
    for match in ATTRIBUTE.finditer(root.group('attributes')):
        if match[1] != attribute.encode():
            continue
        start, end = (offset + point for point in match.span(3))
        neutral = data[:start] + b'robot' + data[end:]
        if ET.fromstring(neutral).get(attribute) != 'robot':
            raise ValueError(f'Invalid neutral identity for {tag}')
        return neutral
    raise ValueError(f'Cannot locate the {tag} root identity {attribute}')


def description_git(source, *args):
    return subprocess.check_output(['git', '--no-replace-objects', *args], cwd=source)


def description_identity(source, reference):
    def git(*args):
        return description_git(source, *args).decode().strip()

    require(not source.is_symlink() and Path(git('rev-parse', '--show-toplevel')).resolve() == source.resolve(),
            'Expected the root of the fixed Description checkout')
    require(not git('status', '--porcelain', '--untracked-files=all'), 'Description checkout must be clean')
    commit = git('rev-parse', 'HEAD')
    require(bool(reference.strip()), 'Description provenance reference is empty')
    resolved = git('rev-parse', '--verify', '--end-of-options', f'{reference}^{{commit}}')
    require(resolved == commit, 'Description reference does not resolve to checkout HEAD')
    return source_identity(commit, git('rev-parse', 'HEAD^{tree}'))


def description_blobs(source, tree):
    blobs = {}
    for entry in description_git(source, 'ls-tree', '-rz', '--full-tree', tree).split(b'\0'):
        if entry:
            metadata, name = entry.split(b'\t', 1)
            mode, kind, object_id = metadata.split()
            if kind == b'blob' and mode in (b'100644', b'100755'):
                blobs[name] = object_id.decode('ascii')
    return blobs


def runtime_geometry(roots):
    paths = set(XML_ROOTS)
    for path, tag, attribute in (('urdf/robot.urdf', 'robot', 'filename'), ('mjcf/robot.xml', 'mujoco', 'file')):
        root = ET.fromstring(roots[path])
        require(root.tag == tag, f'Invalid Description root: {path}')
        for element in root.iter():
            require(element.tag != 'include' and not (element.tag == 'compiler' and
                    {'assetdir', 'meshdir', 'texturedir', 'strippath'} & element.attrib.keys()),
                    f'Unsupported external asset resolution: {path}')
            if element.tag != 'mesh':
                require(not {'file', 'filename'} & element.attrib.keys(), f'Unsupported external asset: {path}')
                continue
            if attribute in element.attrib:
                reference = element.attrib[attribute]
                require(not reference.startswith('/') and '\\' not in reference, f'Invalid mesh reference: {reference}')
                name = posixpath.normpath(posixpath.join(posixpath.dirname(path), reference))
                require(MESH_PATH.fullmatch(name), f'Mesh falls outside the Description runtime closure: {name}')
                paths.add(name)
    require(len(paths) > len(XML_ROOTS), 'Description runtime inventory has no meshes')
    return paths


def project(args):
    source, output = args.source, args.output
    reference = args.source_ref
    identity = description_identity(source, reference)
    blobs = description_blobs(source, identity['tree'])

    def read_blob(name):
        object_id = blobs.get(name.encode())
        require(object_id is not None, f'Description source tree has no regular file: {name}')
        return description_git(source, 'cat-file', 'blob', object_id)

    source_bytes = read_blob('manifest.json')
    require(digest(source_bytes) == args.manifest_sha256, 'Description source manifest SHA-256 differs')
    source_manifest = json_object(source_bytes)
    require(source_manifest['schema_version'] == DESCRIPTION_SCHEMA
            and source_manifest['purpose'] == 'inspection_preview', 'Unsupported Description publication manifest')
    source_members = manifest_inventory(source_manifest)

    def read_member(name):
        require(name in source_members, f'Description manifest is missing runtime member: {name}')
        record = source_members[name]
        data = read_blob(name)
        require(len(data) == record['bytes'] and digest(data) == record['sha256'], f'Description input differs: {name}')
        return data

    roots = {path: read_member(path) for path in XML_ROOTS}
    normalized = {path: roots[path] if path in roots else read_member(path) for path in sorted(runtime_geometry(roots))}
    transforms = []
    for path, (tag, attribute) in XML_ROOTS.items():
        data = neutral_root(roots[path], tag, attribute)
        transforms.append({'path': path, 'root': tag, 'attribute': attribute,
                           'input_sha256': source_members[path]['sha256'], 'output_sha256': digest(data)})
        normalized[path] = data
    source_record = identity | {'ref': reference, 'purpose': source_manifest['purpose'],
                                'manifest_sha256': digest(source_bytes)}
    require(description_identity(source, reference) == identity, 'Description source changed during projection')
    return write_projection(output, normalized, source_record, transforms)


def project_model_packages(args):
    """Reconstruct Linux runtime geometry from the two independently distributed model archives."""
    packages = {'urdf': args.urdf_sha256, 'mjcf': args.mjcf_sha256}
    geometry = {}
    transforms = []
    revisions = set()
    for xml_path, (tag, identity_attr) in XML_ROOTS.items():
        kind, filename = xml_path.split('/')
        archive_bytes = read_approved(getattr(args, kind), packages[kind], f'{kind.upper()} archive')
        with tarfile.open(fileobj=io.BytesIO(archive_bytes), mode='r:gz') as archive:
            check_archive(archive)
            roots = {PurePosixPath(m.name).parts[0] for m in archive.getmembers()}
            require(len(roots) == 1, f'Expected one root directory in the {kind.upper()} archive')
            prefix = roots.pop() + '/'
            notice = member(archive, prefix + 'NOTICE.txt').splitlines()
            require(notice and sum(line.lstrip().startswith(b'Revision:') for line in notice) == 1
                    and re.fullmatch(rb'Revision: [0-9a-f]{40}', notice[-1]),
                    f'Expected one final full Revision in {kind.upper()} NOTICE.txt')
            revisions.add(notice[-1])

            xml = member(archive, prefix + filename)
            root = ET.fromstring(neutral_root(xml, tag, identity_attr))
            attr = 'filename' if kind == 'urdf' else 'file'
            mesh_paths = set()
            for mesh in root.iter('mesh'):
                if attr not in mesh.attrib:
                    continue
                name = mesh.attrib[attr]
                runtime_path = name
                if name.startswith('meshes/collision/'):
                    runtime_path = 'mjcf/' + name.removeprefix('meshes/')
                require(name.startswith('meshes/') and MESH_PATH.fullmatch(runtime_path),
                        f'Unsupported standalone model mesh path: {name}')
                if name not in mesh_paths:
                    data = member(archive, prefix + name)
                    require(geometry.setdefault(runtime_path, data) == data,
                            f'Model archives disagree on shared mesh: {runtime_path}')
                    mesh_paths.add(name)
                mesh.set(attr, posixpath.relpath(runtime_path, kind))
            geometry[xml_path] = ET.tostring(root, encoding='utf-8', xml_declaration=True) + b'\n'
            transforms.append({'path': xml_path, 'root': tag, 'attribute': identity_attr,
                               'input_sha256': digest(xml), 'output_sha256': digest(geometry[xml_path])})

    require(len(revisions) == 1, 'Model archives have different revisions')
    require(runtime_geometry(geometry) == geometry.keys(), 'Projected mesh inventory differs from the XML references')
    return write_projection(args.output, geometry, {'packages': packages}, transforms)


def write_projection(output, normalized, source, transforms):
    records = [{'path': path, 'bytes': len(data), 'sha256': digest(data)} for path, data in normalized.items()]
    manifest = {'schema': SCHEMA, 'purpose': 'runtime_geometry', 'source': source,
                'transform': {'schema': SCHEMA, 'xml_roots': sorted(transforms, key=lambda row: row['path'])},
                'files': sorted(records, key=lambda row: row['path'])}
    if output.exists() or output.is_symlink():
        raise FileExistsError(output)
    with tempfile.TemporaryDirectory(prefix='project-description-', dir=output.parent) as temporary:
        target = Path(temporary) / 'runtime'
        target.mkdir()
        for name, data in normalized.items():
            path = target / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(data)
        (target / 'manifest.json').write_bytes(encoded(manifest))
        target.rename(output)
    return digest(encoded(manifest))



def require(condition, message):
    if not condition:
        raise ValueError(message)


def hex_digest(value, size):
    return isinstance(value, str) and bool(re.fullmatch(rf'[0-9a-f]{{{size}}}', value))


def source_identity(commit, tree):
    require(all(hex_digest(value, 40) for value in (commit, tree)),
            'Expected an exact Git commit and tree')
    return {'commit': commit, 'tree': tree}


def is_git_projection_source(source):
    return (isinstance(source, dict) and 'packages' not in source
            and all(hex_digest(source.get(key), 40) for key in ('commit', 'tree'))
            and ('repository' not in source
                 or isinstance(source['repository'], str) and bool(source['repository'].strip())))


def scene_matches_description(description, source, manifest_sha256):
    if (not isinstance(source, dict) or not isinstance(description, dict)
            or description.get('manifest_sha256') != manifest_sha256):
        return False
    if 'packages' in source:
        pins = source['packages']
        return (set(source) == {'packages'} and isinstance(pins, dict)
                and set(pins) == {'urdf', 'mjcf'} and all(hex_digest(pin, 64) for pin in pins.values())
                and set(description) == {'manifest_sha256', 'packages'} and description['packages'] == pins)
    if not is_git_projection_source(source) or 'packages' in description:
        return False
    return (all(description.get(key) == source[key] for key in ('commit', 'tree'))
            and ('repository' in description) == ('repository' in source)
            and description.get('repository') == source.get('repository'))


def relative_path(name):
    require(isinstance(name, str) and bool(name) and '\\' not in name, 'Invalid relative path')
    path = PurePosixPath(name)
    require(bool(path.parts) and not path.is_absolute() and '..' not in path.parts
            and path.as_posix() == name, f'Invalid relative path: {name}')
    return path


def confined_file(root, name):
    require(not root.is_symlink(), f'Input root is a symlink: {root}')
    base = root.resolve(strict=True)
    path = base
    for part in relative_path(name).parts:
        path /= part
        require(not path.is_symlink(), f'Input path component is a symlink: {name}')
    require(path.is_file() and path.resolve(strict=True).is_relative_to(base),
            f'Expected a regular file inside the input root: {name}')
    return path


def load(root, name):
    return json_object(confined_file(root, name).read_bytes())


def read_approved(path, expected, label):
    data = confined_file(path.parent, path.name).read_bytes()
    require(digest(data) == expected, f'{label} SHA-256 differs')
    return data


def manifest_inventory(manifest):
    require(isinstance(manifest['files'], list), 'Expected a Description file list')
    inventory = {}
    for row in manifest['files']:
        require(isinstance(row, dict), 'Expected a Description file record')
        name = row['path']
        relative_path(name)
        require(name not in inventory, f'Duplicate Description path: {name}')
        require(hex_digest(row['sha256'], 64)
                and type(row['bytes']) is int and row['bytes'] >= 0,
                f'Invalid Description file record: {name}')
        inventory[name] = row
    return inventory


def check_archive(archive):
    seen = set()
    for entry in archive.getmembers():
        relative_path(entry.name)
        require(entry.name not in seen, f'Duplicate archive member: {entry.name}')
        require(entry.isdir() or entry.isfile(), f'Unsupported archive member type: {entry.name}')
        seen.add(entry.name)


def member(archive, name):
    item = archive.getmember(name)
    require(item.isfile(), f'Expected a regular archive member: {name}')
    with archive.extractfile(item) as stream:
        return stream.read()


def require_elf(archive, name, machine):
    item = archive.getmember(name)
    require(item.isfile(), f'Expected an executable file: {name}')
    with archive.extractfile(item) as stream:
        header = stream.read(20)
    require(header.startswith(b'\x7fELF\x02\x01\x01')
            and int.from_bytes(header[18:20], 'little') == machine,
            f'Archive executable architecture differs: {name}')


def file_record(path):
    return {'path': path.name, 'sha256': sha256_file(path)}


def verify_reference(root, record):
    name = record['path']
    relative_path(name)
    require(name in NATIVE_EVIDENCE, f'Unexpected Native readback evidence path: {name}')
    data = confined_file(root, name).read_bytes()
    require(digest(data) == record['sha256'], f'Readback evidence does not match its recorded digest: {name}')
    return json_object(data)


def clean_native(replay):
    cleanup = replay['cleanup']
    return (cleanup['runtime_empty'] is True and cleanup['container_removed'] is True
            and bool(cleanup['ports_closed']) and all(closed is True for closed in cleanup['ports_closed'].values()))


def verify_replays(evidence, board_digest, board_manifest_sha, native_digest, native_manifest_sha,
                   native_manifest, preview_count, skills):
    board = load(evidence, 'board/readback.json')
    native = load(evidence, 'native/readback.json')
    require(board['archive_sha256'] == board_digest and board['manifest_sha256'] == board_manifest_sha,
            'Board readback does not identify the selected archive and manifest')
    require(board['profile_sha256'] == sha256_file(confined_file(evidence, 'board/profile.json')),
            'Board readback does not identify the selected Profile')
    require(board['install_inspect_identical'] is True and board['missing_digest_and_wrong_platform_unpublished'] is True
            and type(board['console']['chrome_assets']) is int and board['console']['chrome_assets'] == preview_count
            and board['console']['listener_closed'] is True,
            'Board readback lacks install, preview or input rejection checks')
    installed = confined_file(evidence, 'board/install.json').read_bytes()
    require(installed == confined_file(evidence, 'board/inspect.json').read_bytes(),
            'Board install and inspect receipts differ')
    installed = json_object(installed)
    require(installed['archive_sha256'] == board_digest and installed['manifest_sha256'] == board_manifest_sha
            and installed['profile_sha256'] == board['profile_sha256'],
            'Board install receipt does not identify the selected archive, manifest and Profile')
    require(native['archive']['sha256'] == native_digest and native['manifest']['sha256'] == native_manifest_sha,
            'Native readback does not identify the selected archive and manifest')
    runs = native['starts']
    require(runs.keys() == set(STARTS), 'Native readback does not identify both launch runs')
    starts = list(runs.values())
    require(len({replay['launcher_installation'] for replay in starts}) == 2
            and len({replay['host_installation'] for replay in starts}) == 2
            and all(PurePosixPath(replay[field]).is_absolute()
                    for replay in starts for field in ('host_installation', 'launcher_installation'))
            and len({replay['compiled_scene_sha256'] for replay in starts}) == 1,
            'Native archive must launch the same scene from two absolute extraction directories')
    ledger_tables = {'control/originals.sqlite': {'operations', 'slots'},
                     'skill/tasks.sqlite': {'requests', 'tasks', 'executions', 'execution_reports', 'choice_events'}}
    original_ids = set()
    for name, replay in runs.items():
        require(replay['readback']['path'] == f'replays/{name}/readback.json'
                and replay['browser_receipts']['path'] == f'replays/{name}/browser/action-preflight.json',
                f'Native launch and browser evidence belong to different runs: {name}')
        raw = verify_reference(evidence / 'native', replay['readback'])
        browser = verify_reference(evidence / 'native', replay['browser_receipts'])
        require(raw.get('browser_receipts_sha256') == replay['browser_receipts']['sha256'],
                f'Native browser digest differs from the same-run launcher receipt: {name}')
        require(raw['archive_sha256'] == native_digest and raw['profile_sha256'] == native_manifest['profile_sha256']
                and raw['release'] == native_manifest and raw['extraction_root'] == replay['host_installation']
                and raw['in_container_root'] == replay['launcher_installation']
                and raw['compiled_scene_sha256'] == replay['compiled_scene_sha256']
                and raw['launcher_exit'] == replay['launcher_exit'] and raw['zero_rows'] == replay['zero_rows'],
                'Native launch evidence does not identify the selected archive, Profile and run')
        prepared = {name: digest(bytes(row['original'])) for name, row in browser['prepared'].items()}
        require(prepared == replay['prepare_original_sha256'], 'Native browser originals differ from the launch readback')
        require(original_ids.isdisjoint(prepared.values()), 'Native launch runs share a browser original')
        original_ids.update(prepared.values())
        rows = raw['zero_rows']
        require(all(type(replay[key]) is int and replay[key] == 0 for key in ('launcher_exit', 'browser_exit'))
                and prepared.keys() == skills
                and len(set(prepared.values())) == len(skills)
                and all(tables <= rows.get(name, {}).keys() for name, tables in ledger_tables.items())
                and all(type(count) is int and count == 0 for table in rows.values() for count in table.values())
                and clean_native(replay),
                'Native launch readback lacks the selected prepares, zero writes or cleanup')
    for name in REJECTIONS:
        replay = native['rejections'][name]
        require(replay['readback']['path'] == f'replays/{name}/readback.json',
                f'Native rejection evidence belongs to a different run: {name}')
        require(type(replay['launcher_exit']) is int and replay['launcher_exit'] == 1 and replay['state_files'] == ['launch.lock'] and clean_native(replay),
                f'Native rejection did not stop before startup: {name}')
        raw = verify_reference(evidence / 'native', replay['readback'])
        require(raw['archive_sha256'] == native_digest and raw['profile_sha256'] == native_manifest['profile_sha256']
                and raw['release'] == native_manifest and raw['launcher_exit'] == replay['launcher_exit']
                and raw['error'] == replay['error'] and raw['state_files'] == replay['state_files'],
                f'Native rejection evidence does not identify the selected archive and run: {name}')


def validate_build(record, executable, target):
    require(isinstance(record, dict) and hex_digest(record.get('sha256'), 64), 'Invalid artifact build SHA-256')
    repository = record.get('repository')
    commit = record.get('source_commit')
    hardware_release = record.get('hardware_release_sha256')
    require(record.get('cargo_package') is None, 'An SDK archive cannot be a runtime artifact')
    if hardware_release is not None:
        require(target == 'linux-aarch64' and executable and repository is None and commit is None
                and record.get('source_tree') is None and record.get('policy_asset') is None
                and record.get('role') is None and hex_digest(hardware_release, 64),
                'Invalid Hardware Interface executable source')
    else:
        require((repository is None and commit is None and not executable)
                or (isinstance(repository, str) and bool(repository.strip()) and hex_digest(commit, 40)),
                'Invalid artifact build source')
    if 'source_tree' in record or target == 'linux-x86_64':
        require(hex_digest(record.get('source_tree'), 40), 'Invalid artifact source tree')
    if target == 'linux-aarch64':
        require(record.get('platform') == target or (record.get('platform') is None and not executable),
                'Invalid Board artifact build platform')
        require(all(isinstance(record.get(key), str) and bool(record[key].strip())
                    for key in ('version', 'contract_version')) and hex_digest(record.get('evidence_sha256'), 64)
                and isinstance(record.get('sdk_inputs'), list)
                and all(hex_digest(pin, 64) for pin in record['sdk_inputs']), 'Invalid Board artifact build record')
    elif 'platform' in record or 'source_build_record_sha256' in record:
        require(('platform' not in record or record['platform'] == target)
                and ('source_build_record_sha256' not in record or hex_digest(record['source_build_record_sha256'], 64)),
                'Invalid Native artifact build record')


def verify_elf_sources(board_artifacts, native_artifacts, onboard, handoff):
    require(isinstance(native_artifacts, dict) and REQUIRED_ROLES <= native_artifacts.keys() <= NATIVE_ROLES,
            'Invalid Native executable roles')
    missing = REQUIRED_BOARD_ROLES - {BOARD_ROLES.get(name) for name in board_artifacts}
    require(not missing, f'Missing Board executable roles: {", ".join(sorted(missing))}')
    require(board_artifacts.keys() <= BOARD_ROLES.keys(), 'Invalid Board executable roles')
    fleet = board_artifacts['robot-control']
    if gimbal := board_artifacts.get('gimbal-control'):
        require(all(fleet.get(key) == gimbal.get(key) for key in ('source_commit', 'source_tree', 'version'))
                and fleet['sha256'] != gimbal['sha256'],
                'Board Fleet and Gimbal Control must use the same supplier release and distinct executables')
    skill = source_identity(handoff['source_commit'], handoff['source_tree'])
    native_paths = set()
    for target, artifacts in (('linux-aarch64', board_artifacts), ('linux-x86_64', native_artifacts)):
        for name, record in artifacts.items():
            role = BOARD_ROLES[name] if target == 'linux-aarch64' else name
            validate_build(record, True, target)
            if role in ('control', 'gimbal'):
                require(record['repository'] == CONTROL_REPOSITORY,
                        f'Unexpected executable repository for {target} {name}')
                if target == 'linux-aarch64':
                    source_identity(record['source_commit'], record.get('source_tree'))
                    require(record.get('role') == name and record['contract_version'] == '1',
                            f'Unexpected Board Control role or contract: {name}')
            else:
                repository = SKILL_REPOSITORY if role == 'skill' else ONBOARD_REPOSITORY
                identity = skill if role == 'skill' else onboard
                require(record['repository'] == repository, f'Unexpected executable repository for {target} {name}')
                require(record['source_commit'] == identity['commit'], f'Executable source commit differs: {target} {name}')
                require(record.get('source_tree', identity['tree']) == identity['tree'],
                        f'Executable source tree differs: {target} {name}')
                if role == 'skill':
                    require(record['sha256'] == handoff['runtime'][target]['sha256'],
                            f'Skill Runtime differs from the pinned supplier: {target}')
            if target == 'linux-x86_64':
                path = relative_path(record['path'])
                require(path not in native_paths, f'Duplicate Native executable path: {path}')
                native_paths.add(path)
    return skill


def board_inventory(entries):
    require(isinstance(entries, list), 'Expected a Board artifact list')
    by_id, by_path = {}, {}
    for item in entries:
        require(isinstance(item, dict), 'Expected a Board artifact record')
        identifier = item['id']
        require(isinstance(identifier, str) and re.fullmatch('[a-z0-9-]{1,64}', identifier), 'Invalid Board artifact ID')
        path = item.get('path')
        path = identifier if path is None else path
        relative_path(path)
        require(identifier not in by_id, f'Duplicate Board artifact ID: {identifier}')
        require(path not in by_path, f'Duplicate Board artifact path: {path}')
        require(type(item.get('executable')) is bool, f'Invalid Board executable flag: {identifier}')
        require(item.get('config_version') is None or (isinstance(item['config_version'], str)
                and bool(item['config_version'].strip())), f'Invalid Board configuration version: {identifier}')
        validate_build(item['build'], item['executable'], 'linux-aarch64')
        by_path[path] = item
        by_id[identifier] = item
    return by_id, by_path


def skill_ids(entries):
    require(isinstance(entries, list), 'Expected a Skill entry list')
    ids = set()
    for entry in entries:
        require(isinstance(entry, dict) and isinstance(entry.get('id'), str)
                and re.fullmatch(r'[A-Za-z0-9][A-Za-z0-9._-]*', entry['id']), 'Invalid Skill entry ID')
        identifier = entry['id']
        require(identifier not in ids, f'Duplicate Skill entry ID: {identifier}')
        ids.add(identifier)
    return ids


def verify_board_motion_actions(board, profile, by_id, expected):
    consoles = [provider for provider in profile['inputs'] if provider['artifact'] == 'onboard-console']
    require(len(consoles) == 1, 'The Board release requires one Console configuration')
    runtimes = [provider for provider in profile['inputs'] if provider['artifact'] == 'skill-runtime']
    require(len(runtimes) == 1, 'The Board release requires one Skill Runtime configuration')
    selected = {identifier: version for identifier, (version, _) in expected.items()}
    approved = direct_motion_commands(selected, runtimes[0]['config']['settings']['task_methods'])
    require(approved == expected, 'Board and Native approved motion commands differ')
    arguments = consoles[0]['arguments']
    selectors = [index for index, argument in enumerate(arguments) if argument == '--motion-actions']
    require(len(selectors) == 1 and selectors[0] + 1 < len(arguments),
            'Board Console requires one motion actions asset')
    selector = arguments[selectors[0] + 1]
    require(isinstance(selector, dict) and selector.keys() == {'artifact'},
            'Board Console motion actions must select an installed asset')
    artifact = by_id[selector['artifact']]
    data = member(board, artifact.get('path') or artifact['id'])
    require(not artifact['executable'] and digest(data) == artifact['build']['sha256'],
            'Board Console motion actions differ from their installed asset')
    actions = json.loads(data, object_pairs_hook=unique_object, parse_constant=reject_constant)
    require(isinstance(actions, list), 'Expected a Board motion action list')
    observed = set()
    for action in actions:
        identifier = action['contract_id']
        require(identifier in approved and identifier not in observed,
                f'Board Console requires a unique approved motion action: {identifier}')
        version, command = approved[identifier]
        require(action['method_version'] == version and encoded(action['command']) == encoded(command),
                f'Board Console motion command differs from the approved method: {identifier}')
        observed.add(identifier)
    require(observed == approved.keys(), 'Board Console is missing approved motion actions')


def verify_board_build_records(manifest, records_bytes, expected):
    require(digest(records_bytes) == expected == manifest['build_records_sha256'],
            'Board approved build records SHA-256 differs')
    records = json_object(records_bytes)
    require(records.keys() == {'schema_version', 'records'} and type(records['schema_version']) is int
            and records['schema_version'] == 2 and isinstance(records['records'], list),
            'Invalid approved Board build records')
    # The Rust Build serialization omits None for these fields.
    optional = {'repository', 'source_commit', 'source_tree', 'role', 'policy_asset',
                'cargo_package', 'hardware_release_sha256'}
    approved = {}
    for record in records['records']:
        require(isinstance(record, dict) and hex_digest(record.get('sha256'), 64)
                and record['sha256'] not in approved, 'Invalid or duplicate approved Board build record')
        approved[record['sha256']] = {key: value for key, value in record.items()
                                      if value is not None or key not in optional}
    release = manifest['release']
    selected = [item['build'] for item in release['board_runtime']['artifacts']]
    selected.extend(item['build'] for layer in release['sdks'].values() for item in layer)
    for record in selected:
        require(record == approved.get(record['sha256']),
                f"Board build record differs from approval: {record['sha256']}")
    require({record['sha256'] for record in selected} == approved.keys(), 'Unused approved Board build records')


def verify_hwi_providers(by_id, release, profile, supplier, manifest_sha):
    providers = set()
    configs = {config for config, _ in HWI_PROVIDERS.values()}
    for name, item in by_id.items():
        build = item['build']
        wire = build['contract_version']
        if not (name == HWI_ATTITUDE or wire in HWI_PROVIDERS or item.get('config_version') in configs
                or build.get('hardware_release_sha256') is not None):
            continue
        require(supplier is not None, 'Board HWI providers require the pinned HWI release manifest')
        require(name not in BOARD_ROLES and wire in HWI_PROVIDERS and item['executable']
                and (name == HWI_ATTITUDE) == (wire == HWI_ATTITUDE_WIRE)
                and item.get('config_entry') is None and build.get('hardware_release_sha256') == manifest_sha,
                f'Invalid HWI executable: {name}')
        config, asset = HWI_PROVIDERS[wire]
        # The approved Board record already binds provider build evidence. The
        # HWI release manifest independently binds the published asset bytes.
        require(item.get('config_version') == config and build['version'] == supplier['backend_version']
                and build['sha256'] == supplier['artifacts'][asset], f'HWI executable differs from its release: {name}')
        providers.add(name)
    require({instance['artifact'] for instance in profile.get('media', {}).values()} <= providers - {HWI_ATTITUDE},
            'Board Profile selects an unverified media executable')
    if supplier is not None:
        require(providers, 'HWI release manifest has no selected Board HWI executable')
        sdk = f'{HARDWARE_SDK}-{supplier["sdk_version"]}.crate'
        sdk_sha = supplier['artifacts'][sdk]
        selected = hardware_sdk(release['sdks'])
        require(selected['asset'] == sdk and selected['build']['sha256'] == sdk_sha,
                'Board hardware SDK differs from the HWI release')
        for name in providers:
            require(by_id[name]['build']['sdk_inputs'] == [sdk_sha], f'HWI provider SDK differs: {name}')
    return providers


def hardware_sdk(sdks):
    entries = sdks['hardware_interface']
    require(len(entries) == 1, 'Board Control requires one hardware_interface SDK pin')
    entry, = entries
    build = entry['build']
    require(build.get('cargo_package') == HARDWARE_SDK
            and isinstance(build.get('version'), str) and bool(build['version'].strip())
            and entry['asset'] == f'{HARDWARE_SDK}-{build["version"]}.crate'
            and all(build.get(key) is None for key in
                    ('repository', 'source_commit', 'source_tree', 'hardware_release_sha256',
                     'role', 'platform', 'policy_asset'))
            and hex_digest(build.get('sha256'), 64)
            and hex_digest(build.get('evidence_sha256'), 64) and build.get('sdk_inputs') == [],
            'Invalid approved Board Hardware Interface SDK archive')
    return entry


def verify_control_sdk_inputs(board_artifacts, selected_sdks, skill_handoff):
    hardware = hardware_sdk(selected_sdks)
    require(len(selected_sdks['robot_control']) == 1, 'Board Control requires one robot_control SDK pin')
    control = selected_sdks['robot_control'][0]
    expected_control_inputs = [hardware['build']['sha256'], control['build']['sha256']]
    skill_inputs = [skill_handoff['archives'][name]['sha256'] for name in ('task_api', 'skill_sdk')]
    require(sorted(pin['build']['sha256'] for pin in selected_sdks['skill_execution']) == sorted(skill_inputs),
            'Skill SDK and Task API differ from the selected Board pins')
    require(board_artifacts['onboard']['sdk_inputs'] == [], 'Board installer has no SDK build inputs')
    for role, expected in (('robot-control', expected_control_inputs + skill_inputs),
                           ('gimbal-control', expected_control_inputs)):
        if role in board_artifacts:
            require(sorted(board_artifacts[role]['sdk_inputs']) == sorted(expected),
                    f'Board Control SDK inputs differ: {role}')
    runtime_input = skill_handoff['robot_control']['sdk']
    require(PurePosixPath(runtime_input['path']).name == control['asset']
            and all(runtime_input[key] == control['build'][key] for key in ('source_commit', 'sha256'))
            and board_artifacts['skill-runtime']['sdk_inputs'] == [runtime_input['sha256']],
            'Skill Runtime Control SDK differs from the selected Board SDK')


def verify_native_inputs(native, prefix, manifest, materials_bytes, expected, control_sdk):
    require(digest(materials_bytes) == expected == manifest['materials_sha256'],
            'Simulation approved materials SHA-256 differs')
    materials = json_object(materials_bytes)
    native_artifacts = manifest['executables']
    require(materials.keys() == {'schema_version', 'profile_sha256', 'executables'}
            and type(materials['schema_version']) is int and materials['schema_version'] == 1
            and manifest['source_profile_sha256'] == materials['profile_sha256']
            and {name: {key: value for key, value in record.items() if key != 'path'}
                 for name, record in native_artifacts.items()} == materials['executables'],
            'Simulation release differs from the approved materials')
    build = read_control_build(member(native, prefix + 'bin/build.json'), native_artifacts['control'])
    selected_sdk = build['archives']['onboard-robot-control-sdk']
    require(selected_sdk.get('repository') == CONTROL_REPOSITORY
            and all(selected_sdk[key] == control_sdk[key] for key in ('source_commit', 'sha256')),
            'Simulation Control SDK differs from the selected Board SDK')
    files = build['runtime_files']
    require({item.name for item in native.getmembers() if item.isfile()
             and item.name.startswith(prefix + 'simulation/mujoco/')} == {prefix + name for name in files},
            'Simulation Control runtime inventory differs')
    for path, pin in files.items():
        data = member(native, prefix + path)
        require(digest(data) == pin, f'Simulation Control runtime file differs: {path}')
        if path.endswith('.pyc'):
            require(data.startswith(BYTECODE_HEADER), f'Simulation Control bytecode header differs: {path}')
    if camera := native_artifacts.get('camera_provider'):
        require(camera['path'] == f'bin/{CAMERA_EXECUTABLE}', 'Simulation camera executable path differs')
        onboard = manifest['onboard']
        read_camera_build(member(native, prefix + f'bin/{CAMERA_BUILD_RECORD}'), camera,
                          (onboard['source_commit'], onboard['source_tree']))


def verify_targets(board, native, manifest, profile, projection_bytes, geometry, identity, skill_handoff,
                   *, materials_bytes, materials_sha, hwi=None, hwi_sha=None):
    prefix = 'onboard-simulation/'
    native_manifest_bytes = member(native, prefix + 'release.json')
    native_manifest = json_object(native_manifest_bytes)
    require(type(native_manifest['schema_version']) is int and native_manifest['schema_version'] == 1
            and native_manifest['target'] == LINUX_SIMULATION_TARGET
            and native_manifest['onboard'] == {'source_commit': identity['commit'], 'source_tree': identity['tree']},
            'Native archive platform or Onboard provenance differs')
    by_id, board_members = board_inventory(manifest['release']['board_runtime']['artifacts'])
    providers = verify_hwi_providers(by_id, manifest['release'], profile, hwi, hwi_sha)
    board_artifacts = {identifier: item['build'] for identifier, item in by_id.items()
                       if item['executable'] and identifier not in providers}
    native_artifacts = native_manifest['executables']
    skill = verify_elf_sources(board_artifacts, native_artifacts, identity, skill_handoff)
    sdks = manifest['release']['sdks']
    verify_control_sdk_inputs(board_artifacts, sdks, skill_handoff)
    verify_native_inputs(native, prefix, native_manifest, materials_bytes, materials_sha, sdks['robot_control'][0]['build'])
    for path, item in board_members.items():
        if item['executable']:
            require_elf(board, path, 183)
            require(digest(member(board, path)) == item['build']['sha256'], f'Board executable SHA-256 differs: {path}')
    for record in native_artifacts.values():
        path = prefix + record['path']
        require_elf(native, path, 62)
        require(digest(member(native, path)) == record['sha256'], f'Native executable SHA-256 differs: {path}')
    require(by_id[profile['motion_scene']]['build']['sha256'] == digest(projection_bytes),
            'Board qualification selects a different Description projection')
    scene_path = prefix + native_manifest['scene']['path']
    scene_bytes = member(native, scene_path)
    require(digest(scene_bytes) == native_manifest['scene']['sha256'], 'Native scene SHA-256 differs')
    scene = json_object(scene_bytes)
    scene_directory = PurePosixPath(scene_path).parent
    for key, path in (('urdf', 'urdf/robot.urdf'), ('mjcf', 'mjcf/robot.xml')):
        active = scene['assets'][key]
        require(active == {'path': path, 'sha256': geometry[path]}
                and digest(member(native, str(scene_directory / path))) == geometry[path],
                f'Active Native {key.upper()} differs from the shared Description projection')
    projection = json_object(projection_bytes)
    description = scene['source']['description']
    require(scene_matches_description(description, projection['source'], digest(projection_bytes)),
            'Native scene provenance differs from the Description projection')
    require(all(board_members[path]['build']['source_commit'] == projection['source']['commit'] for path in geometry),
            'Board geometry provenance differs from the Description projection')
    require(member(board, 'description/manifest.json') == projection_bytes
            and member(native, prefix + 'payload/description/manifest.json') == projection_bytes,
            'A target lacks the matching Description projection manifest')
    native_files = {item.name for item in native.getmembers() if item.isfile()}
    for path, expected in geometry.items():
        require(digest(member(board, path)) == board_members[path]['build']['sha256'] == expected,
                f'Board Description member differs: {path}')
        require(digest(member(native, str(scene_directory / path))) == expected,
                f'Native Description member differs: {path}')
    models = {path: row['build']['sha256'] for path, row in board_members.items() if path.startswith('models/')}
    native_models = {name.removeprefix(prefix + 'payload/') for name in native_files
                     if name.startswith(prefix + 'payload/models/')}
    native_profile_bytes = member(native, prefix + 'profile.json')
    require(digest(native_profile_bytes) == native_manifest['profile_sha256'], 'Native Profile SHA-256 differs')
    native_profile = json_object(native_profile_bytes)
    require((camera_provider_settings(native_profile) is not None) == ('camera_provider' in native_artifacts),
            'Native simulation camera differs from the Profile')
    require(all(native_profile['executables'].get(name) == record['path']
                for name, record in native_artifacts.items()),
            'Native Profile executable paths differ from the release inventory')
    skills = skill_ids(native_profile['skill']['library']['entries'])
    native_actions = direct_motion_actions(native_profile)
    require(native_actions.keys() == skills, 'Native motion actions differ from the packaged Skill entries')
    verify_board_motion_actions(board, profile, by_id, native_actions)
    required_models = {f'models/{skill}/{filename}' for skill in skills for filename in ('model.onnx', 'manifest.json')}
    required_models.add('models/transitions/reference.json')
    require(skills and native_models == models.keys() == required_models, 'Target policy inventories differ')
    require(not any(PurePosixPath(path).suffix in {'.pt', '.ckpt'} or PurePosixPath(path).name in EXCLUDED_EXAMPLES
                    for path in native_files | board_members.keys()),
            'Training inputs are not runtime assets')
    for path, expected in models.items():
        require(digest(member(board, path)) == digest(member(native, prefix + 'payload/' + path)) == expected,
                f'Target policy asset differs: {path}')
    return native_manifest, digest(native_manifest_bytes), models, skills, skill


def stage_evidence(path, evidence, fixed):
    paths = {f'{target}/{name}': confined_file(evidence, f'{target}/{name}')
             for target, names in (('board', BOARD_EVIDENCE), ('native', NATIVE_EVIDENCE)) for name in names}
    with tarfile.open(path, 'x') as archive:
        for name in sorted(paths.keys() | fixed.keys()):
            data = fixed[name] if name in fixed else paths[name].read_bytes()
            entry = tarfile.TarInfo(name)
            entry.size = len(data)
            entry.mode = 0o644
            archive.addfile(entry, io.BytesIO(data))


def publish_stage(stage, output, identity):
    require(source_identity(*checkout_identity()) == identity, 'Onboard checkout changed during sealing')
    if output.exists() or output.is_symlink():
        raise FileExistsError(output)
    stage.rename(output)


def read_description_projection(directory, expected):
    projection_bytes = read_approved(directory / 'manifest.json', expected, 'Description projection manifest')
    projection = json_object(projection_bytes)
    require(projection['schema'] == SCHEMA and projection['purpose'] == 'runtime_geometry',
            'Unsupported Description runtime projection')
    records = manifest_inventory(projection)
    roots = {path: confined_file(directory, path).read_bytes() for path in XML_ROOTS}
    require(records.keys() == runtime_geometry(roots), 'Description projection inventory differs from its XML mesh closure')
    geometry = {}
    for path, row in records.items():
        source = confined_file(directory, path)
        require(source.stat().st_size == row['bytes'] and sha256_file(source) == row['sha256'],
                f'Description projection file differs: {path}')
        geometry[path] = row['sha256']
    for path, (tag, identity_attr) in XML_ROOTS.items():
        root = ET.fromstring(roots[path])
        require(root.tag == tag and root.get(identity_attr) == 'robot',
                f'Description root identity is not neutral: {path}')
    return projection_bytes, geometry


def seal(args):
    identity = source_identity(*checkout_identity())
    projection_bytes, geometry = read_description_projection(args.description, args.description_sha256)
    projection = json_object(projection_bytes)
    require(is_git_projection_source(projection['source']),
            'Board and Native sealing requires a Description Git projection with a fixed commit and tree')
    board_manifest = confined_file(args.board, 'release.json')
    board_archive = confined_file(args.board, 'board-runtime.tar')
    board_manifest_bytes = board_manifest.read_bytes()
    manifest = json_object(board_manifest_bytes)
    board_manifest_sha = digest(board_manifest_bytes)
    board_digest = sha256_file(board_archive)
    native_archive = confined_file(args.simulation.parent, args.simulation.name)
    native_digest = sha256_file(native_archive)
    release = manifest['release']
    require(type(release['schema_version']) is int and release['schema_version'] == 7,
            'Expected the software-only Board release schema')
    require(all(isinstance(release[key], str) and bool(release[key].strip()) for key in ('release_version', 'robot')),
            'Invalid Board release identity')
    names = linux_release_names(release['release_version'])
    require(manifest['archive_sha256'] == board_digest, 'Board archive SHA-256 differs')
    board_records = confined_file(args.build_records.parent, args.build_records.name).read_bytes()
    verify_board_build_records(manifest, board_records, args.build_records_sha256)
    materials = confined_file(args.simulation_materials.parent, args.simulation_materials.name).read_bytes()
    skill_bytes = read_approved(args.skill_handoff, args.skill_handoff_sha256, 'Skill supplier handoff')
    fixed = {'board/release.json': board_manifest_bytes, 'board/build-records.json': board_records,
             'native/materials.json': materials, 'description/manifest.json': projection_bytes}
    hwi = None
    require(bool(args.hwi_manifest) == bool(args.hwi_manifest_sha256), 'Supply the HWI release manifest and its SHA-256 together')
    if args.hwi_manifest:
        data = read_approved(args.hwi_manifest, args.hwi_manifest_sha256, 'HWI release manifest')
        hwi = json_object(data)
        require(hwi['status'] == 'released'
                and all(isinstance(hwi[key], str) and bool(re.fullmatch(r'[0-9][0-9A-Za-z.+-]*', hwi[key]))
                        for key in ('backend_version', 'sdk_version'))
                and hwi['release']['tag'] == f'v{hwi["backend_version"]}',
                'Expected a published Hardware Interface release with exact backend and SDK versions')
    profile = load(args.evidence, 'board/profile.json')
    with tarfile.open(board_archive, 'r:') as board, tarfile.open(native_archive, 'r:gz') as native:
        for package in (board, native):
            check_archive(package)
        native_manifest, native_manifest_sha, models, skills, skill = verify_targets(
            board, native, manifest, profile, projection_bytes, geometry, identity, json_object(skill_bytes),
            materials_bytes=materials, materials_sha=args.simulation_materials_sha256,
            hwi=hwi, hwi_sha=args.hwi_manifest_sha256)
        if 'release_names' in native_manifest:
            require(native_manifest['release_names'] == names, 'Native and Board release names differ')
    preview = {path: pin for path, pin in geometry.items()
               if path == 'urdf/robot.urdf' or path.startswith('meshes/visual/')}
    require(load(args.evidence, 'board/chrome.json')['observed'] == preview,
            'Board browser readback differs from the selected Description preview')
    verify_replays(args.evidence, board_digest, board_manifest_sha, native_digest,
                   native_manifest_sha, native_manifest, len(preview), skills)

    output = args.output
    if output.exists() or output.is_symlink():
        raise FileExistsError(output)
    with tempfile.TemporaryDirectory(prefix='onboard-release-', dir=output.parent) as temporary:
        stage = Path(temporary) / 'release'
        stage.mkdir()
        board_file = stage / 'board-runtime.tar'
        native_file = stage / names['archive']
        shutil.copyfile(board_archive, board_file)
        shutil.copyfile(native_archive, native_file)
        require(sha256_file(board_file) == board_digest and sha256_file(native_file) == native_digest,
                'A target archive changed during sealing')
        evidence = stage / 'release-evidence.tar'
        stage_evidence(evidence, args.evidence, fixed)
        index = {'schema_version': 1, 'release_version': release['release_version'], 'release_names': names,
                 'scope': 'software-only',
                 'qualification': 'ColdValidation', 'provenance': {
                    'onboard': identity | {'release_tool_sha256': sha256_file(Path(__file__))},
                    'skill': skill | {'repository': SKILL_REPOSITORY, 'handoff_sha256': args.skill_handoff_sha256},
                    'description': projection['source'] | {'runtime_manifest_sha256': args.description_sha256,
                                                            'transform': projection['transform']}},
                 'common_assets': {'description': geometry, 'models': models},
                 'targets': {'linux-aarch64': {'archive': file_record(board_file), 'manifest_sha256': board_manifest_sha,
                                              'build_records_sha256': args.build_records_sha256},
                             LINUX_SIMULATION_TARGET: {'archive': file_record(native_file), 'scene': native_manifest['scene'],
                                              'materials_sha256': args.simulation_materials_sha256}},
                 'evidence': file_record(evidence)}
        if hwi is not None:
            index['provenance']['hardware_interface'] = {
                'release_tag': hwi['release']['tag'], 'manifest_sha256': args.hwi_manifest_sha256}
        (stage / 'release-manifest.json').write_bytes(encoded(index))
        (stage / 'SHA256SUMS').write_text(''.join(f'{sha256_file(path)}  {path.name}\n' for path in sorted(stage.iterdir())))
        publish_stage(stage, output, identity)
    return sha256_file(output / 'release-manifest.json')


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest='command', required=True)
    names = commands.add_parser('linux-release-name', help='Print the release title, tag, platform, and archive name as JSON')
    names.add_argument('--release-version', required=True, help='Onboard release version without the v prefix')
    projection = commands.add_parser('project-description', help='Project the fixed Description runtime assets')
    for option in ('source', 'output'):
        projection.add_argument('--' + option, type=Path, required=True)
    for option in ('source-ref', 'manifest-sha256'):
        projection.add_argument('--' + option, required=True)
    models = commands.add_parser('project-model-packages', help='Project standalone URDF and MJCF release archives')
    for kind in ('urdf', 'mjcf'):
        models.add_argument('--' + kind, type=Path, required=True)
        models.add_argument('--' + kind + '-sha256', required=True)
    models.add_argument('--output', type=Path, required=True)
    package = commands.add_parser('seal', help='Seal the verified Board and Native archives')
    for option in ('description', 'board', 'simulation', 'output', 'skill-handoff', 'build-records',
                   'simulation-materials'):
        package.add_argument('--' + option, type=Path, required=True)
    package.add_argument('--evidence', type=Path, required=True,
                         help='Evidence directory with board/profile.json, install.json, inspect.json and readback.json, '
                              'plus native/readback.json')
    package.add_argument('--description-sha256', required=True, help='Approved SHA-256 of the runtime geometry manifest')
    package.add_argument('--skill-handoff-sha256', required=True)
    package.add_argument('--build-records-sha256', required=True, help='Approved digest used at Board assembly')
    package.add_argument('--simulation-materials-sha256', required=True, help='Approved digest used at simulation export')
    package.add_argument('--hwi-manifest', type=Path, help='Published HWI manifest for selected Board providers')
    package.add_argument('--hwi-manifest-sha256', help='Expected SHA-256 of the published HWI manifest')
    args = parser.parse_args()
    try:
        if args.command == 'linux-release-name':
            print(encoded(linux_release_names(args.release_version)).decode(), end='')
            return
        run = {'project-description': project, 'project-model-packages': project_model_packages, 'seal': seal}
        print(run[args.command](args))
    except (KeyError, OSError, TypeError, ValueError, subprocess.CalledProcessError,
            tarfile.TarError, expat.ExpatError, ET.ParseError) as error:
        parser.exit(1, f'Onboard release: {error}\n')


if __name__ == '__main__':
    main()
