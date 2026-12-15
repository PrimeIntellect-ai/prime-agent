#!/usr/bin/env python3
"""Execute release workflow shell with local gh/aws fakes; never publish anything."""
import hashlib
import json
import os
from pathlib import Path
import subprocess
import tempfile
import unittest

REPO = Path(__file__).resolve().parents[2]
WORKFLOW = REPO / '.github/workflows/release.yml'


def step_script(name):
    step = WORKFLOW.read_text().split(f'      - name: {name}\n', 1)[1]
    step = step.split('      - name:', 1)[0].split('        run: |\n', 1)[1]
    lines = []
    for line in step.splitlines():
        if line.strip() and not line.startswith('          '):
            break
        lines.append(line[10:])
    return '\n'.join(lines)


FAKE_GH = r'''#!/usr/bin/env python3
import json, os, pathlib, sys
args = sys.argv[1:]
mode = os.environ.get('MODE', 'existing')
with open('calls.jsonl', 'a') as f:
    f.write(json.dumps(args) + '\n')
if args[:2] == ['release', 'view']:
    if mode in ('absent', 'api-error', 'view-error'):
        sys.exit(1)
    response = {'assets': [{'name': 'beta.json'}]}
    if mode == 'empty': response = {'assets': []}
    if mode == 'malformed': response = {'assets': [{'other': 'beta.json'}]}
    if mode == 'wrong-shape': response = []
    if mode in ('no-beta-newer', 'no-beta-older', 'no-beta-unparsable'):
        served = '0.10.1-beta.11' if mode == 'no-beta-newer' else '0.10.1-beta.9'
        names = [f'prime-agent-{served}-linux-x64.tar.gz', 'prime-agent-0.9.9-beta.999.tgz',
                 'prime-agent-linux.debug.gz', 'SHA256SUMS', 'manifest.json']
        if mode == 'no-beta-unparsable': names = ['prime-agent-unversioned.tar.gz', 'SHA256SUMS']
        response = {'assets': [{'name': name} for name in names]}
    print(json.dumps(response))
elif args[:2] == ['release', 'download']:
    if mode == 'download-error': sys.exit(1)
    path = pathlib.Path(args[args.index('--dir') + 1]) / 'beta.json'
    path.write_text(json.dumps({'version': os.environ['CURRENT']}))
elif args[:2] in (['release', 'upload'], ['release', 'create']):
    if os.environ.get('FAIL_PUBLISH') == '1': sys.exit(1)
    pathlib.Path('published').write_text('yes')
    for arg in args:
        if arg.startswith('release-out/'):
            assert pathlib.Path(arg).is_file(), arg
elif args[:2] == ['release', 'edit']:
    assert pathlib.Path('published').exists()
    if os.environ.get('FAIL_METADATA') == '1': sys.exit(1)
    pathlib.Path('release-notes').write_text(pathlib.Path(args[args.index('--notes-file') + 1]).read_text())
elif args[0] == 'api' and '--method' in args and args[args.index('--method') + 1] == 'PATCH':
    assert args[1].endswith('/git/refs/tags/nightly')
    assert pathlib.Path('published').exists()
    if os.environ.get('FAIL_TAG') == '1': sys.exit(1)
    sha = next(a.removeprefix('sha=') for a in args if a.startswith('sha='))
    pathlib.Path('nightly-tag').write_text(sha)
    print(json.dumps({'object': {'sha': sha}}))
elif args[0] == 'api' and '--method' in args and args[args.index('--method') + 1] == 'DELETE':
    assert '/releases/assets/' in args[-1], args
    assert not pathlib.Path('published').exists(), 'prune must run before upload'
    if os.environ.get('FAIL_PRUNE') == '1': sys.exit(1)
elif args[0] == 'api':
    if '--include' in args:
        status = '404 Not Found' if mode == 'absent' else '503 Service Unavailable'
        if mode == 'view-error': status = '200 OK'
        print('HTTP/2.0 ' + status + '\n\n{}')
        sys.exit(0 if mode == 'view-error' else 1)
    if args[1].endswith('/releases/tags/nightly'):
        print(json.dumps({'id': 999}))
    elif '/releases/999/assets?' in args[1]:
        from urllib.parse import parse_qs, urlparse
        query = parse_qs(urlparse(args[1]).query)
        per_page = int(query.get('per_page', ['100'])[0])
        page = int(query.get('page', ['1'])[0])
        assets_file = os.environ.get('PRUNE_ASSETS_FILE')
        if assets_file:
            items = json.loads(pathlib.Path(assets_file).read_text())
        elif mode == 'empty':
            items = []
        else:
            items = [{'id': 1, 'name': 'beta.json'}]
        start = (page - 1) * per_page
        print(json.dumps(items[start : start + per_page]))
    elif '/git/ref/' in args[1]: print(json.dumps({'object': {'type': 'commit', 'sha': 'tag'}}))
    elif '/git/commits/' in args[1]: print('built')
    elif '/commits/main' in args[1]: print('newer')
    else: sys.exit(2)
else: sys.exit(2)
'''

FAKE_AWS = r'''#!/usr/bin/env python3
import json, os, pathlib, sys
args = sys.argv[1:]
assert args[:2] == ['s3', 'cp'], args
assert pathlib.Path(args[2]).is_file(), args
with open('uploads.jsonl', 'a') as f: f.write(json.dumps(args) + '\n')
if os.environ.get('FAIL_ARCHIVE') == '1' and args[2].endswith('.debug.gz'): sys.exit(1)
'''


class PublicationTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        (self.root / 'scripts').symlink_to(REPO / 'scripts')
        self.bin = self.root / 'bin'
        self.bin.mkdir()
        for name, script in [('gh', FAKE_GH), ('aws', FAKE_AWS), ('sleep', '#!/bin/sh\nexit 0\n')]:
            path = self.bin / name
            path.write_text(script)
            path.chmod(0o755)
        self.version = 'v0.10.1-beta.10'
        self.commit = 'a' * 40
        self.env = dict(os.environ, PATH=f'{self.bin}:{os.environ["PATH"]}',
                        RELEASE_VERSION=self.version, CURRENT='v0.10.1-beta.9',
                        GH_REPO='owner/repo', GITHUB_REPOSITORY='owner/repo',
                        GITHUB_REF_NAME=self.version, GITHUB_SHA='b' * 40, R2_BUCKET='bucket',
                        R2_ENDPOINT_URL='https://invalid.example',
                        R2_PUBLIC_BASE_URL='https://invalid.example')
        self.out = self.root / 'release-out'
        self.out.mkdir()
        names = [f'prime-agent-{self.version[1:]}-{p}.tar.gz' for p in
                 ('darwin-arm64', 'darwin-x64', 'linux-arm64', 'linux-x64', 'win32-x64')]
        names += [f'prime-agent-{self.version[1:]}.tgz', 'prime-agent-linux.debug.gz',
                  'manifest.json', 'beta.json', 'sbom-spdx-linux.json']
        for name in names:
            (self.out / name).write_text('{}')
        (self.out / 'manifest.json').write_text(json.dumps({'version': self.version, 'commit': self.commit}))
        (self.out / 'beta.json').write_text(json.dumps({'version': self.version}))
        self.sums = ''.join(f'{hashlib.sha256(b"{}").hexdigest()}  {name}\n'
                            for name in names if name.endswith(('.gz', '.tgz')))
        (self.out / 'SHA256SUMS').write_text(self.sums)

    def run_step(self, name, **env):
        return subprocess.run(['bash', '-c', step_script(name)], cwd=self.root,
                              env=dict(self.env, **env), capture_output=True, text=True)

    def mutations(self):
        calls = self.root / 'calls.jsonl'
        return [a for a in map(json.loads, calls.read_text().splitlines())
                if a[:2] in (['release', 'upload'], ['release', 'create'])] if calls.exists() else []

    def refresh(self, **env):
        return self.run_step('Refresh the rolling nightly release', **env)

    def test_existing_release_preserves_complete_payload_and_checksums(self):
        result = self.refresh()
        self.assertEqual(result.returncode, 0, result.stderr)
        mutations = self.mutations()
        self.assertEqual(len(mutations), 1)
        self.assertEqual(mutations[0][:3], ['release', 'upload', 'nightly'])
        self.assertEqual({a for a in mutations[0] if a.startswith('release-out/')},
                         {f'release-out/{p.name}' for p in self.out.iterdir()})
        self.assertEqual((self.out / 'SHA256SUMS').read_text(), self.sums)

    def test_corrupt_payload_never_publishes(self):
        (self.out / "prime-agent-linux.debug.gz").write_text("corrupt")
        result = self.refresh()
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(self.mutations(), [])

    def test_newer_release_blocks_stale_rerun(self):
        for current in ('v0.10.1-beta.11', 'v0.11.0-beta.1', 'v1.0.0-beta.1'):
            with self.subTest(current=current):
                result = self.refresh(CURRENT=current)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(self.mutations(), [])

    def test_same_version_rerun_and_new_numeric_base_can_publish(self):
        for current in (self.version, 'v0.9.9-beta.999'):
            with self.subTest(current=current):
                (self.root / 'calls.jsonl').write_text('')
                result = self.refresh(CURRENT=current)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(len(self.mutations()), 1)

    def test_unreadable_state_fails_closed(self):
        for mode in ('api-error', 'view-error', 'malformed', 'wrong-shape', 'download-error'):
            with self.subTest(mode=mode):
                result = self.refresh(MODE=mode)
                self.assertNotEqual(result.returncode, 0)
                self.assertEqual(self.mutations(), [])

    def test_invalid_version_fails_closed(self):
        for current in ('', 'not-a-version', 'v0.10.1', 'v0.10.1-beta.9\nv9.0.0-beta.1'):
            with self.subTest(current=current):
                result = self.refresh(CURRENT=current)
                self.assertNotEqual(result.returncode, 0)
                self.assertEqual(self.mutations(), [])

    def test_confirmed_absence_bootstraps_and_empty_release_heals(self):
        for mode, operation in (('absent', 'create'), ('empty', 'upload')):
            with self.subTest(mode=mode):
                (self.root / 'calls.jsonl').write_text('')
                result = self.refresh(MODE=mode)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(self.mutations()[0][:3], ['release', operation, 'nightly'])

    def test_witnessless_release_blocks_stale_rerun(self):
        result = self.refresh(MODE='no-beta-newer')
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn('already serves v0.10.1-beta.11', result.stdout)
        self.assertEqual(self.mutations(), [])

    def test_witnessless_release_heals_when_this_refresh_is_newest(self):
        result = self.refresh(MODE='no-beta-older')
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.mutations()[0][:3], ['release', 'upload', 'nightly'])

    def test_witnessless_release_with_unreadable_asset_names_fails_closed(self):
        result = self.refresh(MODE='no-beta-unparsable')
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(self.mutations(), [])

    def test_malformed_release_version_fails_closed_on_bootstrap_and_heal(self):
        for mode in ('absent', 'empty'):
            with self.subTest(mode=mode):
                result = self.refresh(MODE=mode, RELEASE_VERSION='v0.10.1-beta2')
                self.assertNotEqual(result.returncode, 0)
                self.assertEqual(self.mutations(), [])

    def test_tag_and_metadata_follow_the_published_manifest_commit(self):
        result = self.refresh()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual((self.root / 'nightly-tag').read_text(), self.commit)
        notes = (self.root / 'release-notes').read_text()
        self.assertIn(self.version, notes)
        self.assertIn(self.commit, notes)
        calls = list(map(json.loads, (self.root / 'calls.jsonl').read_text().splitlines()))
        upload = next(i for i, a in enumerate(calls) if a[:2] == ['release', 'upload'])
        patch = next(i for i, a in enumerate(calls) if a[0] == 'api' and 'PATCH' in a)
        edit = next(i for i, a in enumerate(calls) if a[:2] == ['release', 'edit'])
        self.assertLess(upload, patch)
        self.assertLess(patch, edit)
        self.assertIn('force=true', calls[patch])
        self.assertIn('--latest=false', calls[edit])

    def test_bootstrap_targets_the_manifest_commit(self):
        result = self.refresh(MODE='absent')
        self.assertEqual(result.returncode, 0, result.stderr)
        create = self.mutations()[0]
        self.assertEqual(create[create.index('--target') + 1], self.commit)
        self.assertEqual((self.root / 'nightly-tag').read_text(), self.commit)

    def test_invalid_payload_provenance_never_publishes(self):
        for document in ({'version': self.version},
                         {'version': self.version, 'commit': 'main'},
                         {'version': self.version, 'commit': 'a' * 39},
                         {'version': self.version, 'commit': None},
                         {'version': 'v0.10.1-beta.9', 'commit': self.commit}):
            with self.subTest(document=document):
                (self.out / 'manifest.json').write_text(json.dumps(document))
                result = self.refresh()
                self.assertNotEqual(result.returncode, 0)
                self.assertEqual(self.mutations(), [])
                self.assertFalse((self.root / 'nightly-tag').exists())

    def test_mismatched_channel_manifest_never_publishes(self):
        (self.out / 'beta.json').write_text(json.dumps({'version': 'v0.10.1-beta.9'}))
        result = self.refresh()
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(self.mutations(), [])

    def test_failed_asset_publication_never_advances_tag_or_metadata(self):
        for mode in ('existing', 'absent'):
            with self.subTest(mode=mode):
                result = self.refresh(MODE=mode, FAIL_PUBLISH='1')
                self.assertNotEqual(result.returncode, 0)
                self.assertFalse((self.root / 'nightly-tag').exists())
                self.assertFalse((self.root / 'release-notes').exists())

    def test_failed_tag_update_stops_metadata_and_same_version_retry_repairs_it(self):
        result = self.refresh(FAIL_TAG='1')
        self.assertNotEqual(result.returncode, 0)
        self.assertFalse((self.root / 'release-notes').exists())
        result = self.refresh(CURRENT=self.version)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual((self.root / 'nightly-tag').read_text(), self.commit)

    def test_stale_refresh_never_moves_tag_or_metadata(self):
        result = self.refresh(CURRENT='v0.10.1-beta.11')
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertFalse((self.root / 'nightly-tag').exists())
        self.assertFalse((self.root / 'release-notes').exists())

    def test_metadata_failure_fails_run_and_same_version_retry_repairs_it(self):
        result = self.refresh(FAIL_METADATA='1')
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual((self.root / 'nightly-tag').read_text(), self.commit)
        result = self.refresh(CURRENT=self.version)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn(self.commit, (self.root / 'release-notes').read_text())

    def test_superseded_beta_archives_every_file_without_advancing_pointers(self):
        result = self.run_step('Publish the R2 channel (the channel serves no GitHub URL)')
        self.assertEqual(result.returncode, 0, result.stderr)
        uploads = list(map(json.loads, (self.root / 'uploads.jsonl').read_text().splitlines()))
        self.assertEqual({a[3] for a in uploads},
                         {f's3://bucket/releases/{self.version}/{p.name}' for p in self.out.iterdir()})
        self.assertTrue(all(a[-1] == 'public, max-age=31536000, immutable' for a in uploads))

    def test_archive_failure_stops_promotion(self):
        result = self.run_step('Publish the R2 channel (the channel serves no GitHub URL)', FAIL_ARCHIVE='1')
        self.assertNotEqual(result.returncode, 0)
        self.assertFalse((self.root / 'calls.jsonl').exists())

    def test_prunes_old_versioned_assets_before_upload(self):
        assets = [
            {'id': 1, 'name': 'beta.json'},
            {'id': 2, 'name': 'manifest.json'},
            {'id': 3, 'name': 'SHA256SUMS'},
            {'id': 10, 'name': 'prime-agent-0.9.9-beta.17-linux-x64.tar.gz'},
            {'id': 11, 'name': 'sbom-spdx-0.9.9-beta.17-x86_64-unknown-linux-gnu.json'},
            {'id': 20, 'name': 'prime-agent-0.10.1-beta.7-linux-x64.tar.gz'},
            {'id': 30, 'name': 'prime-agent-0.10.1-beta.8-linux-x64.tar.gz'},
            {'id': 40, 'name': 'prime-agent-0.10.1-beta.9-linux-x64.tar.gz'},
        ]
        assets_file = self.root / 'existing-assets.json'
        assets_file.write_text(json.dumps(assets))
        result = self.refresh(PRUNE_ASSETS_FILE=str(assets_file))
        self.assertEqual(result.returncode, 0, result.stderr)
        calls = list(map(json.loads, (self.root / 'calls.jsonl').read_text().splitlines()))
        deletes = [i for i, a in enumerate(calls) if a[0] == 'api' and 'DELETE' in a]
        upload = next(i for i, a in enumerate(calls) if a[:2] == ['release', 'upload'])
        self.assertTrue(deletes)
        self.assertTrue(all(i < upload for i in deletes))
        deleted_ids = [int(calls[i][-1].rsplit('/', 1)[1]) for i in deletes]
        # Keeps target (beta.10), current (beta.9), and beta.8 (top 3); deletes beta.7 and 0.9.9-beta.17.
        self.assertEqual(deleted_ids, [10, 11, 20])

    def test_prune_failure_stops_upload_and_metadata(self):
        assets = [
            {'id': 1, 'name': 'beta.json'},
            {'id': 10, 'name': 'prime-agent-0.9.9-beta.17-linux-x64.tar.gz'},
            {'id': 30, 'name': 'prime-agent-0.10.1-beta.8-linux-x64.tar.gz'},
            {'id': 40, 'name': 'prime-agent-0.10.1-beta.9-linux-x64.tar.gz'},
        ]
        assets_file = self.root / 'existing-assets.json'
        assets_file.write_text(json.dumps(assets))
        result = self.refresh(PRUNE_ASSETS_FILE=str(assets_file), FAIL_PRUNE='1')
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(self.mutations(), [])
        self.assertFalse((self.root / 'nightly-tag').exists())
        self.assertFalse((self.root / 'release-notes').exists())


FAKE_GH_RESOLVE = r'''#!/usr/bin/env python3
import json, os, pathlib, sys
args = sys.argv[1:]
state = json.loads(pathlib.Path(os.environ['RESOLVE_FIXTURE']).read_text())
url = next(a for a in args[1:] if a.startswith('repos/'))
jq_expr = args[args.index('--jq') + 1] if '--jq' in args else None
if url in state['raw']:
    sys.stdout.write(state['raw'][url])
    sys.exit(0)
if url not in state['json']:
    sys.stderr.write(f'unexpected gh api url: {url}\n')
    sys.exit(2)
data = state['json'][url]
if jq_expr == '.tree.sha':
    print(data['tree']['sha'])
elif jq_expr == '.status':
    print(data['status'])
elif jq_expr is None:
    print(json.dumps(data))
else:
    sys.stderr.write(f'unexpected jq expr: {jq_expr}\n')
    sys.exit(2)
'''


class BetaTagVerificationTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.bin = self.root / 'bin'
        self.bin.mkdir()
        gh = self.bin / 'gh'
        gh.write_text(FAKE_GH_RESOLVE)
        gh.chmod(0o755)
        self.version = '0.10.9-beta.8'
        self.tag = f'v{self.version}'
        self.tag_obj_sha = '1' * 40
        self.commit_sha = '2' * 40
        self.parent_sha = '3' * 40
        self.tag_tree_sha = '4' * 40
        self.parent_tree_sha = '5' * 40
        self.parent_lock_blob = 'b' * 40
        self.parent_toml_blob = 'c' * 40
        self.tag_lock_blob = 'e' * 40
        self.tag_toml_blob = 'f' * 40
        self.parent_toml = (
            '[workspace]\n'
            'members = [\n'
            '    "crates/pa-cli",\n'
            '    "crates/pa-core",\n'
            ']\n\n'
            '[workspace.package]\n'
            'version = "0.10.8"\n'
        )
        self.tag_toml = self.parent_toml.replace('0.10.8', self.version)
        self.parent_lock = (
            'version = 4\n\n'
            '[[package]]\nname = "pa-cli"\nversion = "0.10.8"\n\n'
            '[[package]]\nname = "pa-core"\nversion = "0.10.8"\n\n'
            '[[package]]\nname = "serde"\nversion = "1.0.0"\n'
        )
        self.tag_lock = self.parent_lock.replace('0.10.8', self.version)

    def make_fixture(self, *, parents=None, tag_tree_entries=None, parent_tree_entries=None,
                     tag_toml=None, tag_lock=None, main_status='identical', truncated=False):
        repo = 'owner/repo'
        default_parent_entries = [
            {'path': '.github', 'mode': '040000', 'type': 'tree', 'sha': 'a' * 40},
            {'path': 'Cargo.lock', 'mode': '100644', 'type': 'blob', 'sha': self.parent_lock_blob},
            {'path': 'Cargo.toml', 'mode': '100644', 'type': 'blob', 'sha': self.parent_toml_blob},
            {'path': 'crates', 'mode': '040000', 'type': 'tree', 'sha': 'd' * 40},
        ]
        default_tag_entries = [
            {'path': '.github', 'mode': '040000', 'type': 'tree', 'sha': 'a' * 40},
            {'path': 'Cargo.lock', 'mode': '100644', 'type': 'blob', 'sha': self.tag_lock_blob},
            {'path': 'Cargo.toml', 'mode': '100644', 'type': 'blob', 'sha': self.tag_toml_blob},
            {'path': 'crates', 'mode': '040000', 'type': 'tree', 'sha': 'd' * 40},
        ]
        return {
            'json': {
                f'repos/{repo}/git/tags/{self.tag_obj_sha}': {
                    'object': {'type': 'commit', 'sha': self.commit_sha},
                },
                f'repos/{repo}/git/commits/{self.commit_sha}': {
                    'sha': self.commit_sha,
                    'tree': {'sha': self.tag_tree_sha},
                    'parents': [{'sha': p} for p in (parents if parents is not None else [self.parent_sha])],
                },
                f'repos/{repo}/git/commits/{self.parent_sha}': {
                    'sha': self.parent_sha,
                    'tree': {'sha': self.parent_tree_sha},
                },
                f'repos/{repo}/git/trees/{self.tag_tree_sha}': {
                    'tree': tag_tree_entries if tag_tree_entries is not None else default_tag_entries,
                    'truncated': truncated,
                },
                f'repos/{repo}/git/trees/{self.parent_tree_sha}': {
                    'tree': parent_tree_entries if parent_tree_entries is not None else default_parent_entries,
                    'truncated': False,
                },
                f'repos/{repo}/compare/{self.parent_sha}...main': {'status': main_status},
            },
            'raw': {
                f'repos/{repo}/git/blobs/{self.parent_toml_blob}': self.parent_toml,
                f'repos/{repo}/git/blobs/{self.tag_toml_blob}': (
                    self.tag_toml if tag_toml is None else tag_toml
                ),
                f'repos/{repo}/git/blobs/{self.parent_lock_blob}': self.parent_lock,
                f'repos/{repo}/git/blobs/{self.tag_lock_blob}': (
                    self.tag_lock if tag_lock is None else tag_lock
                ),
            },
        }

    def run_verify(self, fixture, *, github_sha=None, tag=None):
        fixture_path = self.root / 'fixture.json'
        fixture_path.write_text(json.dumps(fixture))
        github_output = self.root / 'github-output'
        github_output.write_text('')
        env = dict(
            os.environ,
            PATH=f'{self.bin}:{os.environ["PATH"]}',
            GITHUB_REF_NAME=tag or self.tag,
            GITHUB_SHA=github_sha or self.commit_sha,
            GITHUB_REPOSITORY='owner/repo',
            GITHUB_OUTPUT=str(github_output),
            RESOLVE_FIXTURE=str(fixture_path),
        )
        script = step_script('Verify beta tag commit matches nightly shape')
        result = subprocess.run(['bash', '-c', script], cwd=self.root, env=env, capture_output=True, text=True)
        return result, github_output.read_text()

    def test_valid_beta_tag_verifies_github_sha_without_reading_mutable_ref(self):
        result, outputs = self.run_verify(self.make_fixture())
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn(f'parent={self.parent_sha}', outputs)

    def test_valid_beta_tag_peels_annotated_tag_github_sha(self):
        result, outputs = self.run_verify(self.make_fixture(), github_sha=self.tag_obj_sha)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn(f'parent={self.parent_sha}', outputs)

    def test_rejects_modified_workflow_or_source_tree(self):
        fixture = self.make_fixture(tag_tree_entries=[
            {'path': '.github', 'mode': '040000', 'type': 'tree', 'sha': '9' * 40},
            {'path': 'Cargo.lock', 'mode': '100644', 'type': 'blob', 'sha': self.tag_lock_blob},
            {'path': 'Cargo.toml', 'mode': '100644', 'type': 'blob', 'sha': self.tag_toml_blob},
            {'path': 'crates', 'mode': '040000', 'type': 'tree', 'sha': 'd' * 40},
        ])
        result, _ = self.run_verify(fixture)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn('modifies paths outside Cargo.toml/Cargo.lock: .github', result.stdout + result.stderr)

    def test_rejects_cargo_toml_changes_beyond_version_row(self):
        tampered_toml = self.tag_toml + '\n[patch.crates-io]\nserde = { path = "evil" }\n'
        result, _ = self.run_verify(self.make_fixture(tag_toml=tampered_toml))
        self.assertNotEqual(result.returncode, 0)
        self.assertIn('Cargo.toml differs from parent', result.stdout + result.stderr)

    def test_rejects_cargo_lock_changes_beyond_member_versions(self):
        tampered_lock = self.tag_lock.replace('1.0.0', '9.9.9')
        result, _ = self.run_verify(self.make_fixture(tag_lock=tampered_lock))
        self.assertNotEqual(result.returncode, 0)
        self.assertIn('Cargo.lock differs from parent', result.stdout + result.stderr)

    def test_rejects_parent_not_on_main_multi_parent_and_malformed_tag(self):
        result, _ = self.run_verify(self.make_fixture(main_status='diverged'))
        self.assertNotEqual(result.returncode, 0)
        self.assertIn('is not on main', result.stdout + result.stderr)

        result, _ = self.run_verify(self.make_fixture(parents=[self.parent_sha, '7' * 40]))
        self.assertNotEqual(result.returncode, 0)
        self.assertIn('has 2 parents', result.stdout + result.stderr)

        result, _ = self.run_verify(self.make_fixture(), tag='v0.10.9-beta\\1')
        self.assertNotEqual(result.returncode, 0)
        self.assertIn('invalid beta tag format', result.stdout + result.stderr)


if __name__ == '__main__':
    unittest.main()
