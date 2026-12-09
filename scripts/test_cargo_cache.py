#!/usr/bin/env python3
"""Offline regressions: no Cargo, network, services, or large fixtures."""

import contextlib
import errno
import fcntl
import io
import json
import os
from pathlib import Path
import random
import select
import shutil
import signal
import subprocess
import sys
import tempfile
import time
import unittest
from unittest.mock import patch

import cargo_cache as cache

SCRIPT = Path(cache.__file__).resolve()

class CacheTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(dir=os.environ.get('PAPERCLIP_RUN_SCRATCH_DIR'))
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name).resolve()
        self.pool = self.root / 'pool'
        self.pool.mkdir()
        self.policy = {'version': 1, 'slots': 2, 'slot_budget_bytes': 256 * 1024,
                       'min_available_bytes': 1, 'hard_limit_bytes': 1024 * 1024,
                       'quota_receipt': 'synthetic fixture; not a real quota receipt',
                       'scratch_coverage_receipt': 'synthetic fixture; not host coverage'}
        self.save_policy()
        for number in range(2):
            slot = self.pool / f'slot-{number}'
            slot.mkdir()
            (slot / 'target').mkdir()
            (slot / 'scratch').mkdir()
            (slot / 'lock').touch()
        self.fake = self.root / 'fake-cargo'
        self.fake.write_text('#!' + sys.executable + '\n'
                             'import os,time,pathlib\n'
                             'target=pathlib.Path(os.environ["CARGO_TARGET_DIR"])\n'
                             '(target/"debug").mkdir(exist_ok=True)\n'
                             '(target/"debug"/"fixture").write_bytes(b"x"*4096)\n'
                             'scratch=pathlib.Path(os.environ["TMPDIR"])\n'
                             'assert scratch.name == target.name\n'
                             'assert scratch.parent.name == "scratch"\n'
                             'assert target.parent.name == "target"\n'
                             'assert scratch.parent.parent == target.parent.parent\n'
                             'assert os.environ["TMP"] == os.environ["TEMP"] == str(scratch)\n'
                             '(scratch/"fixture").write_bytes(b"x"*4096)\n'
                             'assert os.environ["CARGO_INCREMENTAL"] == "0"\n'
                             'assert os.environ["CARGO_PROFILE_DEV_DEBUG"] == "0"\n'
                             'assert os.environ["CARGO_PROFILE_TEST_DEBUG"] == "0"\n'
                             '(target/"debug"/"ready").write_text("ready")\n'
                             'while not (target/"debug"/"release").exists(): time.sleep(.01)\n')
        self.fake.chmod(0o700)

    def save_policy(self):
        (self.pool / 'policy.json').write_text(json.dumps(self.policy))

    def start_fake(self, workspace=None):
        driver = ('import cargo_cache as c; from pathlib import Path; '
                  'c.run_cargo(Path(__import__("sys").argv[1]), ["check"], '
                  'cargo=__import__("sys").argv[2], interval=.02)')
        env = os.environ.copy()
        env['PYTHONPATH'] = str(SCRIPT.parent)
        child = subprocess.Popen([sys.executable, '-c', driver, str(self.pool), str(self.fake)],
                                 env=env, cwd=workspace or self.root,
                                 stdout=subprocess.PIPE, stderr=subprocess.PIPE)

        def finish():
            for parent in self.pool.glob('slot-*/target/*'):
                if parent.is_dir():
                    (parent / 'debug').mkdir(exist_ok=True)
                    (parent / 'debug' / 'release').touch()
            if child.poll() is None:
                child.terminate()
            child.communicate(timeout=5)

        self.addCleanup(finish)
        return child

    def wait_ready(self, count):
        deadline = time.monotonic() + 5
        while len(list(self.pool.glob('slot-*/target/*/debug/ready'))) < count:
            if time.monotonic() > deadline:
                self.fail('fixture child did not become ready')
            time.sleep(.01)

    def test_legacy_foreign_material_blocks_migration(self):
        # Foreign/evidence material in a legacy slot must not be
        # auto-deleted: the slot is skipped for Operator inspection.
        slot = self.pool / 'slot-0'
        (slot / 'target' / 'debug').mkdir(parents=True)
        (slot / 'target' / 'debug' / 'stashed-source.rs').write_bytes(b'x' * 16)
        err = io.StringIO()
        with contextlib.redirect_stderr(err):
            got, _, fd = cache.acquire(self.pool, self.policy, self.root)
        try:
            self.assertEqual(got.name, 'slot-1')
        finally:
            os.close(fd)
        self.assertIn('slot_worktree_unpreparable', err.getvalue())
        self.assertTrue((slot / 'target' / 'debug' / 'stashed-source.rs').exists())

    def test_evict_refuses_worktree_subdir_with_protected_content(self):
        # Eviction runs the preservation veto first: another worktree's
        # subdir holding protected material is left for Operator
        # inspection instead of being deleted as build output.
        work_a = self.root / 'work-a'
        work_b = self.root / 'work-b'
        work_a.mkdir()
        work_b.mkdir()
        ws_a = cache.workspace_subdir_name(work_a)
        slot = self.pool / 'slot-0'
        (slot / 'target' / ws_a / 'debug').mkdir(parents=True)
        stashed = slot / 'target' / ws_a / 'debug' / 'stashed-source.rs'
        stashed.write_bytes(b'x' * 16)
        (slot / 'scratch' / ws_a).mkdir(parents=True)
        err = io.StringIO()
        with contextlib.redirect_stderr(err):
            got, _, fd = cache.acquire(self.pool, self.policy, work_b)
        try:
            self.assertEqual(got.name, 'slot-1')
        finally:
            os.close(fd)
        self.assertIn('slot_worktree_unpreparable', err.getvalue())
        self.assertTrue(stashed.exists())
        self.assertEqual(list((slot / 'target').iterdir()), [slot / 'target' / ws_a])

    def test_over_budget_other_worktree_output_reuses_slot_after_eviction(self):
        # The post-eviction re-measure restores a slot that was over
        # budget only because of another worktree's subdirs: eviction
        # frees the bytes, then acquire re-measures before the budget
        # gate instead of refusing until Operator inspection.
        work_other = self.root / 'work-other'
        work_new = self.root / 'work-new'
        work_other.mkdir()
        work_new.mkdir()
        ws_other = cache.workspace_subdir_name(work_other)
        slot = self.pool / 'slot-0'
        big = slot / 'target' / ws_other / 'debug' / 'libbig.rlib'
        big.parent.mkdir(parents=True)
        big.write_bytes(b'x' * (512 * 1024))
        (slot / 'scratch' / ws_other).mkdir(parents=True)
        self.assertGreaterEqual(cache.usage(slot), self.policy['slot_budget_bytes'])
        got, target, fd = cache.acquire(self.pool, self.policy, work_new)
        try:
            self.assertEqual(got.name, 'slot-0')
            ws_new = cache.workspace_subdir_name(work_new)
            self.assertEqual(target, slot / 'target' / ws_new)
            self.assertEqual(list(target.iterdir()), [])
        finally:
            os.close(fd)

    def test_eviction_io_error_skips_slot_instead_of_aborting(self):
        # A filesystem error while evicting one slot refuses that slot
        # so acquire tries the next one instead of aborting the pool
        # scan with a raw OSError.
        work_a = self.root / 'work-a'
        work_b = self.root / 'work-b'
        work_a.mkdir()
        work_b.mkdir()
        ws_a = cache.workspace_subdir_name(work_a)
        slot = self.pool / 'slot-0'
        (slot / 'target' / ws_a / 'debug').mkdir(parents=True)
        (slot / 'target' / ws_a / 'debug' / 'libfixture.rlib').write_bytes(b'x' * 64)
        (slot / 'scratch' / ws_a).mkdir(parents=True)
        real_rmtree = shutil.rmtree

        def fail_slot0(path, *args, **kwargs):
            if slot in Path(path).parents:
                raise PermissionError('injected eviction failure')
            return real_rmtree(path, *args, **kwargs)

        err = io.StringIO()
        with contextlib.redirect_stderr(err):
            with patch.object(cache.shutil, 'rmtree', side_effect=fail_slot0):
                got, _, fd = cache.acquire(self.pool, self.policy, work_b)
        try:
            self.assertEqual(got.name, 'slot-1')
        finally:
            os.close(fd)
        self.assertIn('slot_worktree_unpreparable', err.getvalue())

    def test_symlinked_own_subdir_refuses_without_evicting_others(self):
        # The requester's own ws-* entry being a symlink must refuse the
        # slot in preflight, before another worktree's subdir is evicted.
        work_a = self.root / 'work-a'
        work_b = self.root / 'work-b'
        work_a.mkdir()
        work_b.mkdir()
        ws_a = cache.workspace_subdir_name(work_a)
        ws_b = cache.workspace_subdir_name(work_b)
        slot = self.pool / 'slot-0'
        other = slot / 'target' / ws_a / 'debug' / 'libfixture.rlib'
        other.parent.mkdir(parents=True)
        other.write_bytes(b'x' * 64)
        (slot / 'target' / ws_b).symlink_to(self.root)
        (slot / 'scratch' / ws_a).mkdir(parents=True)
        err = io.StringIO()
        with contextlib.redirect_stderr(err):
            got, _, fd = cache.acquire(self.pool, self.policy, work_b)
        try:
            self.assertEqual(got.name, 'slot-1')
        finally:
            os.close(fd)
        self.assertIn('slot_worktree_unpreparable', err.getvalue())
        self.assertEqual(other.read_bytes(), b'x' * 64)

    def test_guard_stops_growth_and_retains_lease(self):
        self.assert_growth_stopped('target', sampler_delay=0)

    def test_crash_sentinel_is_not_stolen(self):
        for slot in self.pool.glob('slot-*'):
            (slot / 'lease.json').write_text('{"wrapper_pid": 99999999}')
        with self.assertRaisesRegex(cache.Refusal, 'no idle'):
            cache.acquire(self.pool, self.policy, self.root)

    def dead_pgid(self):
        terminated = subprocess.Popen(['true'])
        terminated.wait()
        self.assertFalse(cache.group_alive(terminated.pid))
        return terminated.pid

    def test_stale_lease_with_free_lock_is_recovered(self):
        slot = self.pool / 'slot-0'
        lease = {'workspace': str(self.root), 'wrapper_pid': 99999999,
                 'started_at': 0, 'cargo_pgid': self.dead_pgid()}
        (slot / 'lease.json').write_text(json.dumps(lease))
        out = io.StringIO()
        with contextlib.redirect_stderr(out):
            got, _, fd = cache.acquire(self.pool, self.policy, self.root)
        os.close(fd)
        self.assertEqual(got.name, 'slot-0')
        self.assertFalse((slot / 'lease.json').exists())
        line = json.loads(out.getvalue().strip().splitlines()[-1])
        self.assertEqual(line['finding'], 'stale_lease_recovered')
        self.assertEqual(line['cargo_pgid'], lease['cargo_pgid'])
        print(f"stale recovery receipt: slot-0 lease with dead pgid "
              f"{lease['cargo_pgid']} admitted, sentinel unlinked")

    def test_held_lock_is_skipped_not_recovered(self):
        slot = self.pool / 'slot-0'
        (slot / 'lease.json').write_text(json.dumps(
            {'workspace': str(self.root), 'wrapper_pid': 99999999,
             'started_at': 0, 'cargo_pgid': self.dead_pgid()}))
        held = os.open(slot / 'lock', os.O_RDWR | os.O_NOFOLLOW)
        self.addCleanup(os.close, held)
        fcntl.flock(held, fcntl.LOCK_EX | fcntl.LOCK_NB)
        got, _, fd = cache.acquire(self.pool, self.policy, self.root)
        os.close(fd)
        self.assertEqual(got.name, 'slot-1')
        self.assertTrue((slot / 'lease.json').exists())

    def test_absent_quota_attestation_refuses_admission(self):
        del self.policy['quota_receipt']
        self.save_policy()
        with self.assertRaisesRegex(cache.Refusal, 'quota receipt'):
            cache.load_policy(self.pool)

    def assert_growth_stopped(self, growth_area, sampler_delay):
        # Catch missing target/scratch accounting, refusal and full-group stop.
        # Each case grows only one tree, independently of the other's accounting.
        # The writer grants one bounded burst, not a scheduler-dependent rate:
        # a sampled guard promises termination, not a hard overshoot ceiling.
        growth_env = {'target': 'CARGO_TARGET_DIR', 'scratch': 'TMPDIR'}[growth_area]
        idle_area = 'scratch' if growth_area == 'target' else 'target'
        # Seeded noise stays reproducible without compressing to a few blocks.
        payload = random.Random(0).randbytes(65536)
        self.policy['slot_budget_bytes'] = 32 * 1024
        self.save_policy()
        self.fake.write_text('#!' + sys.executable + '\n'
                             'import os,pathlib,random,select,signal,subprocess,sys\n'
                             'if "--writer" not in sys.argv:\n'
                             ' signal.signal(signal.SIGTERM, lambda *_: None)\n'
                             ' writer=subprocess.Popen([sys.executable,__file__,"--writer"])\n'
                             ' sys.exit(writer.wait(timeout=40))\n'
                             f'p=pathlib.Path(os.environ[{growth_env!r}])/"growing"\n'
                             'print("ready", flush=True)\n'
                             'for _ in range(3):\n'
                             ' if not select.select([sys.stdin],[],[],10)[0]: break\n'
                             ' command=sys.stdin.readline().strip()\n'
                             ' if command == "grow":\n'
                             '  with p.open("wb", buffering=0) as f:\n'
                             '   f.write(random.Random(0).randbytes(65536)); os.fsync(f.fileno())\n'
                             '  print("grown", flush=True)\n'
                             ' elif command == "after-stop":\n'
                             '  with p.open("ab", buffering=0) as f:\n'
                             '   f.write(b"y"*4096); os.fsync(f.fileno())\n'
                             '  print("wrote-after-stop", flush=True)\n'
                             ' else: break\n'
                             'print("writer-exited", flush=True)\n')
        children = []
        real_popen, real_sleep = subprocess.Popen, time.sleep

        def launch(*args, **kwargs):
            child = real_popen(*args, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                               **kwargs)
            children.append(child)
            return child

        def finish():
            for child in children:
                try:
                    os.killpg(child.pid, signal.SIGKILL)
                except ProcessLookupError:
                    pass
                child.communicate(timeout=5)

        self.addCleanup(finish)

        def read_reply(child):
            self.assertTrue(select.select([child.stdout], [], [], 10)[0],
                            f'{growth_area} writer did not acknowledge the command')
            return child.stdout.readline()

        grew = False

        def sample_sleep(seconds):
            nonlocal grew
            if seconds != .01:
                return real_sleep(seconds)
            child = children[0]
            if not grew:
                self.assertEqual(read_reply(child), b'ready\n')
                child.stdin.write(b'grow\n')
                child.stdin.flush()
                self.assertEqual(read_reply(child), b'grown\n')
                grew = True
                real_sleep(sampler_delay)
            else:
                # Missing accounting/refusal must fail, not hang. Let the
                # bounded writer exit normally if the next sample missed it.
                child.stdin.write(b'finish\n')
                child.stdin.flush()
                child.wait(timeout=10)

        with patch.object(cache.subprocess, 'Popen', launch), \
                patch.object(cache.time, 'sleep', sample_sleep):
            with self.assertRaisesRegex(cache.Refusal, 'sampled byte budget'):
                cache.run_cargo(self.pool, ['check'], cargo=str(self.fake), interval=.01)
        slot = self.pool / 'slot-0'
        ws_name = cache.workspace_subdir_name(Path.cwd())
        growth_dir = slot / growth_area / ws_name
        idle_dir = slot / idle_area / ws_name
        self.assertEqual(list((slot / growth_area).iterdir()), [growth_dir])
        self.assertEqual(list((slot / idle_area).iterdir()), [idle_dir])
        self.assertTrue(cache.WS_DIR_RE.fullmatch(ws_name))
        growing = growth_dir / 'growing'
        self.assertTrue(grew, f'refusal must follow real {growth_area} growth, not admission')
        self.assertEqual(growing.read_bytes(), payload)
        allocated = growing.stat().st_blocks * 512
        self.assertGreaterEqual(allocated, 65536)
        self.assertGreaterEqual(cache.usage(growth_dir), allocated)
        self.assertGreaterEqual(cache.usage(slot / growth_area), allocated)
        self.assertGreaterEqual(cache.usage(slot), allocated)
        self.assertGreater(cache.usage(slot), self.policy['slot_budget_bytes'] - 1)
        self.assertTrue((slot / 'lease.json').exists())
        self.assertEqual(list(idle_dir.iterdir()), [])
        child = children[0]
        # Both leader and descendant hold these pipes. Wait for bounded EOF
        # before probing stdin: KILL can reap the leader before the writer exits.
        # A surviving writer fails EOF rather than accepting another append.
        self.assertEqual(read_reply(child), b'')
        with self.assertRaises(BrokenPipeError):
            child.stdin.write(b'after-stop\n')
            child.stdin.flush()
        self.assertIsNotNone(child.poll(), 'Cargo leader survived budget refusal')
        self.assertEqual(growing.read_bytes(), payload)
        self.assertEqual(growing.stat().st_blocks * 512, allocated)

    def test_missing_or_symlink_scratch_refuses_admission(self):
        scratch = self.pool / 'slot-0' / 'scratch'
        scratch.rmdir()
        with self.assertRaisesRegex(cache.Refusal, 'real directory'):
            cache.acquire(self.pool, self.policy, self.root)
        scratch.symlink_to(self.root)
        with self.assertRaisesRegex(cache.Refusal, 'real directory'):
            cache.acquire(self.pool, self.policy, self.root)

    def test_low_disk_prevents_launch(self):
        with patch.object(cache, 'available', return_value=0):
            with self.assertRaisesRegex(cache.Refusal, 'insufficient'):
                cache.run_cargo(self.pool, ['check'], cargo=str(self.fake))
        self.assertEqual(list(self.pool.glob('slot-*/lease.json')), [])

    def no_cargo_environment(self):
        # PATH, CARGO_HOME and HOME all point at empty directories.
        empty = self.root / 'no-cargo'
        empty.mkdir(exist_ok=True)
        return patch.dict(os.environ, PATH=str(empty), CARGO_HOME=str(empty), HOME=str(empty))

    def assert_slots_reusable(self):
        self.assertEqual(list(self.pool.glob('slot-*/lease.json')), [])
        slot, _, fd = cache.acquire(self.pool, self.policy, self.root)
        os.close(fd)
        self.assertEqual(slot.name, 'slot-0')

    def test_missing_cargo_is_refused_before_leasing(self):
        # TOG-11995: agent PATH had no cargo, so every run wedged a slot.
        with self.no_cargo_environment():
            with patch.object(cache, 'acquire', side_effect=AssertionError('pool touched')):
                with self.assertRaisesRegex(cache.Refusal, 'not found on PATH'):
                    cache.run_cargo(self.pool, ['check'])
            err = io.StringIO()
            with patch.object(sys, 'argv', ['cargo_cache.py', 'run', '--pool', str(self.pool),
                                           '--', 'check']):
                with contextlib.redirect_stderr(err):
                    self.assertEqual(cache.main(), 75)
            self.assertIn('not found on PATH', err.getvalue())
        self.assert_slots_reusable()

    def test_failed_spawn_releases_its_own_lease(self):
        # Popen raising OSError means exec/fork failed and no writer ever
        # existed, while this process still holds the slot flock: the
        # wrapper removes its own sentinel. Covers a mocked FileNotFoundError
        # and a real exec failure (executable with a missing interpreter).
        import signal as sigmod
        lease = self.pool / 'slot-0' / 'lease.json'

        def failing_popen(*args, **kwargs):
            self.assertTrue(lease.exists(), 'lease must exist before spawn')
            raise FileNotFoundError(2, 'No such file or directory', args[0][0])

        broken = self.root / 'broken-cargo'
        broken.write_text('#!' + str(self.root / 'missing-interpreter') + '\n')
        broken.chmod(0o700)
        before = sigmod.getsignal(sigmod.SIGTERM)
        for name, popen in (('mocked', failing_popen), ('real', subprocess.Popen)):
            with self.subTest(name), patch.object(subprocess, 'Popen', popen):
                with self.assertRaises(FileNotFoundError):
                    cache.run_cargo(self.pool, ['check'], cargo=str(broken))
                self.assertIs(sigmod.getsignal(sigmod.SIGTERM), before)
                self.assert_slots_reusable()

    def test_budget_escape_arguments_refused(self):
        for args in (['clean'], ['run'], ['check', '--target-dir=/tmp/other'],
                     ['check', '--config', 'build.target-dir="/tmp/other"'],
                     ['check', '--build-dir=/tmp/other'], ['check', '-Zunstable-options'],
                     ['check', '--manifest-path', '../Cargo.toml']):
            with self.subTest(args=args), self.assertRaises(cache.Refusal):
                cache.validate_cargo_args(args, Path.cwd())

    def test_ambiguous_pool_policy_and_symlink_rejected(self):
        (self.pool / 'extra').mkdir()
        with self.assertRaisesRegex(cache.Refusal, 'immutable policy'):
            cache.load_policy(self.pool)
        alias = self.root / 'alias'
        alias.symlink_to(self.pool)
        with self.assertRaisesRegex(cache.Refusal, 'real directory'):
            cache.real_directory(alias)

class RetentionTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(dir=os.environ.get('PAPERCLIP_RUN_SCRATCH_DIR'))
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name).resolve()
        self.worktrees = self.root / 'worktrees'
        self.worktrees.mkdir()
        self.workspace = self.worktrees / 'terminal-card'
        self.workspace.mkdir()
        subprocess.run(['git', 'init', '-q', str(self.workspace)], check=True)
        (self.workspace / '.gitignore').write_text('/target/\n')
        self.target = self.workspace / 'target'
        (self.target / 'debug').mkdir(parents=True)
        (self.target / 'debug' / 'fixture').write_bytes(b'x' * 4096)
        (self.workspace / 'evidence.md').write_text('preserve me')
        self.proc = self.root / 'proc'
        self.proc.mkdir()
        self.now = time.time()
        self.row = {'path': str(self.workspace), 'issue_id': 'fixture-terminal',
                    'status': 'done', 'live_run': False, 'referenced': False,
                    'target_provenance': 'build_output_only'}
        self.inventory = {'version': 1, 'complete': True, 'process_scope': 'host',
                          'captured_at_unix': self.now, 'workspaces': [self.row]}

    def audit(self):
        return cache.retention_audit(self.worktrees, self.inventory, self.proc, now=self.now)

    def reason(self):
        return self.audit()['candidates'][0]['reason']

    def make_workspace(self, name):
        # A second ignored-target workspace that reaches every gate the
        # fixture workspace reaches, so multi-row tests use one row per
        # distinct canonical path.
        workspace = self.worktrees / name
        workspace.mkdir()
        subprocess.run(['git', 'init', '-q', str(workspace)], check=True)
        (workspace / '.gitignore').write_text('/target/\n')
        target = workspace / 'target'
        (target / 'debug').mkdir(parents=True)
        (target / 'debug' / 'fixture').write_bytes(b'x' * 4096)
        return workspace

    def by_target(self):
        return {row['target']: row for row in self.audit()['candidates']}

    def fake_pid(self):
        pid = self.proc / '123'
        pid.mkdir()
        (pid / 'fd').mkdir()
        (pid / 'stat').write_text('123 (fixture) S 1 123 123 0 -1 0\n')
        (pid / 'cwd').symlink_to(self.root)
        (pid / 'exe').symlink_to(sys.executable)
        (pid / 'maps').write_text('')
        return pid

    def test_terminal_ignored_target_is_audit_only(self):
        receipt = self.audit()
        self.assertTrue(receipt['audit_only'])
        self.assertTrue(receipt['candidates'][0]['eligible'])
        self.assertTrue((self.target / 'debug' / 'fixture').exists())
        self.assertEqual((self.workspace / 'evidence.md').read_text(), 'preserve me')

    def test_unclassified_or_foreign_target_is_ineligible(self):
        # P1: filename heuristics cannot mint provenance. An attested
        # Operator build-output-only classification is required; these three
        # foreign files all pass the name checks (debug subtree, no
        # protected stem/suffix), so without the classification gate they
        # would be reported eligible.
        (self.target / 'debug' / 'incident-20260930.json').write_bytes(b'x' * 64)
        (self.target / 'debug' / 'snapshot.tar.gz').write_bytes(b'x' * 64)
        (self.target / 'debug' / 'src').mkdir()
        (self.target / 'debug' / 'src' / 'main.py').write_bytes(b'x' * 64)
        extras = [self.make_workspace(f'provenance-{provenance}')
                  for provenance in ('unclassified', 'mixed', 'unknown')]
        self.inventory['workspaces'] = [self.row] + [
            dict(self.row, path=str(workspace), target_provenance=provenance)
            for workspace, provenance in
            zip(extras, ('unclassified', 'mixed', 'unknown'))]
        by_target = self.by_target()
        for workspace in extras:
            candidate = by_target[str(workspace / 'target')]
            self.assertFalse(candidate['eligible'])
            self.assertIn('provenance', candidate['reason'])
        self.assertTrue(by_target[str(self.target)]['eligible'])
        self.inventory['workspaces'] = [self.row]
        for workspace in extras:
            shutil.rmtree(workspace)
        key = str(self.target)
        self.assertTrue(self.by_target()[key]['eligible'])

        def primary_reason():
            return self.by_target()[key]['reason']

        # Build-output-only heuristics remain as a backstop: material the
        # heuristics do catch still vetoes even with a classification.
        (self.target / 'evidence').mkdir()
        (self.target / 'evidence' / 'incident.md').write_bytes(b'x' * 64)
        self.assertIn('preserved', primary_reason())
        (self.target / 'evidence' / 'incident.md').unlink()
        (self.target / 'evidence').rmdir()
        (self.target / 'debug' / 'stashed-source.rs').write_bytes(b'x' * 64)
        self.assertIn('preserved', primary_reason())
        (self.target / 'debug' / 'stashed-source.rs').unlink()
        (self.target / 'incident-report.md').write_bytes(b'x' * 64)
        self.assertIn('preserved', primary_reason())
        (self.target / 'incident-report.md').unlink()
        self.assertTrue(self.by_target()[key]['eligible'])

    def test_live_runs_and_referenced_terminal_workspaces_preserved(self):
        for key in ('live_run', 'referenced'):
            with self.subTest(key=key):
                self.row[key] = True
                self.assertIn('live run', self.reason())
                self.row[key] = False
        self.row['status'] = 'blocked'
        self.assertIn('nonterminal', self.reason())

    def test_missing_stale_ambiguous_and_incomplete_inventory_refused(self):
        for update in ({'complete': False}, {'process_scope': 'container'},
                       {'captured_at_unix': self.now - 61},
                       {'captured_at_unix': self.now + 1},
                       {'workspaces': [self.row, self.row]}):
            with self.subTest(update=update), self.assertRaises(cache.Refusal):
                cache.retention_audit(self.worktrees, self.inventory | update, self.proc, now=self.now)
        self.inventory['workspaces'] = []
        self.assertEqual(self.reason(), 'unattributed')

    def test_conflicting_symlink_inventory_rows_refused(self):
        # Symlink/bind-mount aliases share (st_dev, st_ino) with the real
        # workspace. A terminal row under the real path and a live/queued row
        # under the alias — with no process entry — must refuse the whole
        # audit, not select only the terminal row.
        alias_dir = self.root / 'alias-worktrees'
        alias_dir.mkdir()
        link = alias_dir / 'terminal-card'
        link.symlink_to(self.workspace, target_is_directory=True)
        live = self.row | {'path': str(link), 'live_run': True,
                           'referenced': True, 'status': 'in_progress'}
        self.inventory['workspaces'] = [self.row, live]
        with self.assertRaisesRegex(cache.Refusal, 'ambiguous'):
            self.audit()
        # Symlink spellings are refused outright.
        self.inventory['workspaces'] = [self.row | {'path': str(link)}]
        with self.assertRaisesRegex(cache.Refusal, 'ambiguous'):
            self.audit()

    def test_tracked_target_preserved(self):
        subprocess.run(['git', '-C', str(self.workspace), 'add', '-f', 'target/debug/fixture'], check=True)
        self.assertEqual(self.reason(), 'tracked or not ignored')

    def test_bind_aliased_target_reconciled_across_rows(self):
        # Two distinct canonical roots sharing one bind-aliased target: a
        # terminal row under A and a live row under B. Without target
        # reconciliation the shared output would be offered as a retention
        # candidate; with it the whole audit refuses. A symlink stands in
        # for the bind mount: os.stat follows it, so both inventory rows
        # report the same target identity while the workspace roots stay
        # distinct and canonical.
        other = self.make_workspace('live-alias-root')
        shutil.rmtree(other / 'target')
        (other / 'target').symlink_to(self.target, target_is_directory=True)
        live = self.row | {'path': str(other), 'live_run': True,
                           'referenced': True, 'status': 'in_progress'}
        self.inventory['workspaces'] = [self.row, live]
        with self.assertRaisesRegex(cache.Refusal, 'ambiguous target'):
            self.audit()

    def test_deleted_container_reference_vetoes_or_refuses(self):
        # An unlinked artifact opened under a container spelling matches
        # neither the host path nor a live workspace inode. When the path
        # reads inside the candidate workspace it vetoes that candidate;
        # when it is attributable to nothing, the whole audit refuses.
        # A dangling fixture symlink would be skipped by the exit-race
        # guard, so simulate the kernel's ' (deleted)' readlink suffix
        # with a live target (real /proc fd stat succeeds on unlinked
        # open files too) and exercise the attribution branches exactly.
        pid = self.fake_pid()
        gone = self.target / 'debug' / 'replaced.so'
        gone.write_bytes(b'x' * 64)
        (pid / 'fd' / '7').symlink_to(gone)
        real_readlink = os.readlink

        def deleted_readlink(link):
            if str(link).endswith('fd/7'):
                return str(gone) + ' (deleted)'
            return real_readlink(link)

        with patch.object(cache.os, 'readlink', side_effect=deleted_readlink):
            self.assertIn('deleted', self.reason())
        stale = self.proc / '999'
        stale.mkdir()
        (stale / 'fd').mkdir()
        (stale / 'stat').write_text('999 (fixture) S 1 999 999 0 -1 0\n')
        (stale / 'cwd').symlink_to(self.root)
        (stale / 'exe').symlink_to(sys.executable)
        (stale / 'maps').write_text('100-200 r--p 00000000 00:01 999999991 '
                                    '/different/container/mount/stale.so (deleted)\n')
        with self.assertRaisesRegex(cache.Refusal, 'unresolved deleted'):
            self.audit()

    def test_open_fd_and_mmap_veto_retention(self):
        pid = self.fake_pid()
        (pid / 'fd' / '7').symlink_to(self.target / 'debug' / 'fixture')
        self.assertIn('actual process', self.reason())
        (pid / 'fd' / '7').unlink()
        info = (self.target / 'debug' / 'fixture').stat()
        # Container path differs from host; dev/inode identity must still veto.
        (pid / 'maps').write_text(f'100-200 r--p 00000000 '
                                 f'{os.major(info.st_dev):x}:{os.minor(info.st_dev):x} '
                                 f'{info.st_ino} /different/container/mount/cache\n')
        self.assertIn('actual process', self.reason())

    def test_denied_process_scan_refuses_all_reclamation(self):
        self.fake_pid()
        with patch.object(os, 'readlink', side_effect=PermissionError('denied')):
            with self.assertRaisesRegex(cache.Refusal, 'visibility'):
                self.audit()

    def test_multithreaded_zombie_group_refuses_audit(self):
        # A Z leader with surviving worker tasks may still hold workspace
        # references through its workers; the leader state alone must not
        # establish group death.
        pid = self.proc / '123'
        pid.mkdir()
        (pid / 'task').mkdir()
        (pid / 'task' / '1').mkdir()
        (pid / 'task' / '2').mkdir()
        (pid / 'stat').write_text('123 (fixture) Z 1 1 1 0 -1 0')
        with self.assertRaisesRegex(cache.Refusal, 'zombie pid 123'):
            self.audit()

    def test_shared_cache_outside_worktrees_is_never_a_candidate(self):
        shared = self.root / 'cargo-target-two-bot-next'
        shared.mkdir()
        (shared / 'keep').write_text('shared')
        self.assertEqual(len(self.audit()['candidates']), 1)
        self.assertEqual((shared / 'keep').read_text(), 'shared')

class SharedPoolRetainTests(unittest.TestCase):
    """Shared-pool lock-through-mutation retention: exact slot paths only."""

    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(dir=os.environ.get('PAPERCLIP_RUN_SCRATCH_DIR'))
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name).resolve()
        self.pool = self.root / 'pool'
        self.pool.mkdir()
        self.policy = {'version': 1, 'slots': 2, 'slot_budget_bytes': 256 * 1024,
                       'min_available_bytes': 1, 'hard_limit_bytes': 1024 * 1024,
                       'quota_receipt': 'synthetic fixture; not a real quota receipt',
                       'scratch_coverage_receipt': 'synthetic fixture; not host coverage'}
        (self.pool / 'policy.json').write_text(json.dumps(self.policy))
        for number in range(2):
            slot = self.pool / f'slot-{number}'
            slot.mkdir()
            target = slot / 'target'
            target.mkdir()
            (target / 'debug').mkdir()
            (target / 'debug' / 'fixture').write_bytes(b'x' * 4096)
            (target / '.rustc_info.json').write_text('{}')
            scratch = slot / 'scratch'
            scratch.mkdir()
            (scratch / 'tmp-out').write_bytes(b'x' * 4096)
            (slot / 'lock').touch()
            (slot / 'lease.json').write_text(json.dumps(
                {'workspace': str(self.root), 'wrapper_pid': 99999999,
                 'started_at': 0, 'cargo_pgid': 99999998}))
        self.proc = self.root / 'proc'
        self.proc.mkdir()
        self.now = time.time()
        self.inventory = {'version': 1, 'complete': True, 'process_scope': 'host',
                          'captured_at_unix': self.now,
                          'slots': [self.row(f'slot-{n}') for n in range(2)]}

    def row(self, name):
        return {'path': str(self.pool / name), 'issue_id': 'fixture-terminal',
                'status': 'done', 'live_run': False, 'referenced': False,
                'target_provenance': 'build_output_only'}

    def retain(self, **kwargs):
        kwargs.setdefault('proc_root', self.proc)
        kwargs.setdefault('now', self.now)
        return cache.shared_pool_retain(self.pool, self.inventory, **kwargs)

    def by_slot(self, receipt):
        return {row['slot']: row for row in receipt['slots']}

    def fake_pid(self):
        pid = self.proc / '123'
        if not pid.exists():
            pid.mkdir()
            (pid / 'fd').mkdir()
            (pid / 'stat').write_text('123 (fixture) S 1 123 123 0 -1 0\n')
            (pid / 'cwd').symlink_to(self.root)
            (pid / 'exe').symlink_to(sys.executable)
            (pid / 'maps').write_text('')
        return pid

    def test_eligible_slots_reclaimed_lock_inode_preserved(self):
        locks_before = {n: (self.pool / f'slot-{n}' / 'lock').stat()
                        for n in range(2)}
        policy_before = (self.pool / 'policy.json').read_bytes()
        receipt = self.retain()
        self.assertTrue(receipt['retain'])
        by_slot = self.by_slot(receipt)
        for number in range(2):
            row = by_slot[f'slot-{number}']
            self.assertTrue(row['eligible'], row)
            self.assertGreater(row['reclaimed_bytes'], 0)
            self.assertTrue(row['lock_held_through_mutation'])
            slot = self.pool / f'slot-{number}'
            self.assertFalse((slot / 'lease.json').exists())
            self.assertEqual(list((slot / 'target').iterdir()), [])
            self.assertEqual(list((slot / 'scratch').iterdir()), [])
            after = (slot / 'lock').stat()
            self.assertEqual((after.st_dev, after.st_ino),
                             (locks_before[number].st_dev, locks_before[number].st_ino))
        self.assertEqual((self.pool / 'policy.json').read_bytes(), policy_before)

    def test_blocked_idle_stale_exact_slot_preserves_excluded_slot_and_lease_evidence(self):
        slot = self.pool / 'slot-1'
        (slot / 'scratch' / 'retained').write_bytes(b'x' * self.policy['slot_budget_bytes'])
        self.assertGreater(cache.usage(slot), self.policy['slot_budget_bytes'])
        row = self.row('slot-1') | {'status': 'blocked', 'idle_stale': True}
        self.inventory['slots'] = [row]
        excluded = self.pool / 'slot-0'
        excluded_lease = (excluded / 'lease.json').read_bytes()
        excluded_bytes = cache.usage(excluded)
        original = (slot / 'lease.json').read_bytes()
        archive = self.root / 'original-lease.json'
        archive.write_bytes(original)
        digest = cache.hashlib.sha256(original).hexdigest()
        evidence = self.root / 'receipt.json'
        receipt = cache.retain_with_evidence(self.pool, self.inventory, self.proc, evidence)
        self.assertTrue(self.by_slot(receipt)['slot-1']['eligible'])
        self.assertFalse(self.by_slot(receipt)['slot-0']['eligible'])
        self.assertEqual(row['status'], 'blocked')
        self.assertEqual((excluded / 'lease.json').read_bytes(), excluded_lease)
        self.assertEqual(cache.usage(excluded), excluded_bytes)
        self.assertFalse((slot / 'lease.json').exists())
        self.assertEqual(archive.read_bytes(), original)
        self.assertEqual(cache.hashlib.sha256(archive.read_bytes()).hexdigest(), digest)
        self.assertEqual(json.loads(evidence.read_text()), receipt)

    def test_blocked_idle_stale_still_vetoes_live_references_and_foreign_output(self):
        slot = self.pool / 'slot-1'
        (slot / 'scratch' / 'retained').write_bytes(b'x' * self.policy['slot_budget_bytes'])
        row = self.row('slot-1') | {'status': 'blocked', 'idle_stale': True}
        self.inventory['slots'] = [row]
        original = (slot / 'lease.json').read_bytes()
        for kind in ('running', 'queued', 'retry', 'exact-slot-alias'):
            with self.subTest(kind=kind):
                key = 'referenced' if kind == 'exact-slot-alias' else 'live_run'
                row[key] = True
                try:
                    self.assertFalse(self.by_slot(self.retain())['slot-1']['eligible'])
                finally:
                    row[key] = False
                self.assertEqual((slot / 'lease.json').read_bytes(), original)
        for name in ('target', 'scratch'):
            with self.subTest(name=name):
                foreign = slot / name / 'source.rs'
                foreign.write_text('preserve this source')
                try:
                    self.assertFalse(self.by_slot(self.retain())['slot-1']['eligible'])
                    self.assertEqual(foreign.read_text(), 'preserve this source')
                    self.assertEqual((slot / 'lease.json').read_bytes(), original)
                finally:
                    foreign.unlink()
        row['target_provenance'] = 'mixed'
        self.assertFalse(self.by_slot(self.retain())['slot-1']['eligible'])
        self.assertEqual((slot / 'lease.json').read_bytes(), original)

    def test_unrestorable_owner_or_group_refuses_before_either_removal(self):
        real_metadata = cache.directory_metadata
        originals = {name: (self.pool / name / 'lease.json').read_bytes()
                     for name in ('slot-0', 'slot-1')}
        for root in ('target', 'scratch'):
            for failure in ('owner', 'group'):
                with self.subTest(root=root, failure=failure):
                    def metadata(path):
                        _uid, _gid, mode = real_metadata(path)
                        uid = 1002 if path.name == root and failure == 'owner' else 1001
                        gid = 1004 if path.name == root and failure == 'group' else 1003
                        return uid, gid, mode

                    with patch.object(cache.os, 'geteuid', return_value=1001), \
                            patch.object(cache.os, 'getegid', return_value=1003), \
                            patch.object(cache.os, 'getgroups', return_value=[]), \
                            patch.object(cache, 'directory_metadata', side_effect=metadata), \
                            patch.object(cache.shutil, 'rmtree') as remove:
                        receipt = self.retain()
                    remove.assert_not_called()
                    row = self.by_slot(receipt)['slot-0']
                    self.assertFalse(row['eligible'])
                    self.assertTrue(row['mutation_failed'])
                    self.assertFalse(row['mutation_started'])
                    self.assertEqual(row['completed_steps'], [])
                    self.assertFalse(row['lease_removed'])
                    self.assertIn(f'cannot restore {failure}', row['reason'])
                    self.assertIn('no mutation; lease kept', row['reason'])
                    for name, original in originals.items():
                        slot = self.pool / name
                        self.assertEqual((slot / 'lease.json').read_bytes(), original)
                        self.assertTrue((slot / 'target' / 'debug' / 'fixture').exists())
                        self.assertTrue((slot / 'scratch').is_dir())

    def test_restore_failure_reports_partial_mutation_and_keeps_lease(self):
        slot = self.pool / 'slot-0'
        original = (slot / 'lease.json').read_bytes()
        with patch.object(cache.os, 'fchmod', side_effect=PermissionError('synthetic chmod denial')):
            receipt = self.retain()
        row = self.by_slot(receipt)['slot-0']
        self.assertFalse(row['eligible'])
        self.assertTrue(row['mutation_started'])
        self.assertTrue(row['mutation_failed'])
        self.assertIn('partially mutated', row['reason'])
        self.assertEqual(row['completed_steps'], ['target_removed', 'scratch_removed'])
        self.assertFalse(row['lease_removed'])
        self.assertEqual((slot / 'lease.json').read_bytes(), original)
        self.assertFalse((slot / 'target' / 'debug' / 'fixture').exists())
        self.assertFalse(self.by_slot(receipt)['slot-1']['eligible'])
        self.assertTrue((self.pool / 'slot-1' / 'target' / 'debug' / 'fixture').exists())

    def test_final_evidence_failure_does_not_claim_no_mutation(self):
        evidence = self.root / 'receipt.json'
        calls = 0

        def fsync(_fd):
            nonlocal calls
            calls += 1
            if calls == 3:
                raise OSError('synthetic final evidence failure')

        stderr = io.StringIO()
        with patch.object(cache.os, 'fsync', side_effect=fsync), \
                contextlib.redirect_stderr(stderr):
            with self.assertRaisesRegex(cache.Refusal, 'may have mutated') as raised:
                cache.retain_with_evidence(self.pool, self.inventory, self.proc, evidence)
        self.assertIsInstance(raised.exception.__cause__, OSError)
        self.assertEqual(str(raised.exception.__cause__), 'synthetic final evidence failure')
        receipt = json.loads(stderr.getvalue())
        self.assertEqual(receipt, json.loads(evidence.read_text()))
        self.assertTrue(self.by_slot(receipt)['slot-0']['eligible'])
        self.assertTrue(self.by_slot(receipt)['slot-0']['directory_metadata_preserved'])
        self.assertFalse((self.pool / 'slot-0' / 'lease.json').exists())

    def test_lock_held_through_mutation(self):
        seen = {}

        def hook(slot, fd):
            fd_stat = os.fstat(fd)
            path_stat = os.stat(slot / 'lock')
            seen[slot.name] = ((fd_stat.st_dev, fd_stat.st_ino)
                               == (path_stat.st_dev, path_stat.st_ino))
            probe = os.open(slot / 'lock', os.O_RDWR | os.O_NOFOLLOW)
            try:
                with self.assertRaises(BlockingIOError):
                    fcntl.flock(probe, fcntl.LOCK_EX | fcntl.LOCK_NB)
            finally:
                os.close(probe)

        receipt = cache.shared_pool_retain(self.pool, self.inventory, self.proc,
                                           now=self.now, _before_mutation=hook)
        self.assertEqual(seen, {'slot-0': True, 'slot-1': True})
        self.assertTrue(all(row['eligible'] for row in receipt['slots']))

    def test_lock_replaced_before_mutation_skips_without_deletion(self):
        def hook(slot, fd):
            if slot.name == 'slot-0':
                (slot / 'lock').unlink()
                (slot / 'lock').touch()

        receipt = cache.shared_pool_retain(self.pool, self.inventory, self.proc,
                                           now=self.now, _before_mutation=hook)
        by_slot = self.by_slot(receipt)
        self.assertFalse(by_slot['slot-0']['eligible'])
        self.assertIn('lock', by_slot['slot-0']['reason'])
        self.assertTrue((self.pool / 'slot-0' / 'target' / 'debug' / 'fixture').exists())
        self.assertTrue(by_slot['slot-1']['eligible'])

    def test_target_and_scratch_provenance_vetoes_skip(self):
        slot = self.pool / 'slot-0'
        target = slot / 'target'
        (target / 'evidence').mkdir()
        (target / 'evidence' / 'incident.md').write_bytes(b'x' * 64)
        receipt = self.retain()
        by_slot = self.by_slot(receipt)
        self.assertFalse(by_slot['slot-0']['eligible'])
        self.assertIn('preserved', by_slot['slot-0']['reason'])
        self.assertTrue((slot / 'lease.json').exists())
        self.assertTrue(by_slot['slot-1']['eligible'])
        shutil.rmtree(target / 'evidence')
        (target / 'debug' / 'stashed-source.rs').write_bytes(b'x' * 64)
        receipt = self.retain()
        self.assertIn('preserved', self.by_slot(receipt)['slot-0']['reason'])
        (target / 'debug' / 'stashed-source.rs').unlink()
        (target / 'foreign-top').write_text('foreign')
        receipt = self.retain()
        self.assertIn('foreign', self.by_slot(receipt)['slot-0']['reason'])
        (target / 'foreign-top').unlink()
        scratch = slot / 'scratch'
        (scratch / 'stashed-source.rs').write_bytes(b'x' * 64)
        receipt = self.retain()
        self.assertIn('preserved', self.by_slot(receipt)['slot-0']['reason'])
        (scratch / 'stashed-source.rs').unlink()
        (scratch / 'evidence').mkdir()
        receipt = self.retain()
        self.assertIn('preserved', self.by_slot(receipt)['slot-0']['reason'])

    def test_maps_deleted_never_device_excluded(self):
        # Maps devices are kernel-printed superblock numbers, which need not
        # equal the stat device for the same file (btrfs per-subvolume
        # anon_dev, pre-6.8 overlayfs). A maps deleted entry whose device is
        # in no slot output therefore proves nothing -- e.g. a replaced slot
        # proc-macro .so still mapped by a live process -- so it stays
        # fail-closed and refuses the whole run with no mutation.
        target = self.pool / 'slot-0' / 'target'
        observed = {os.stat(self.pool / f'slot-{n}' / sub).st_dev
                    for n in range(2) for sub in ('target', 'scratch')}
        foreign = os.makedev(0xAB, 0xCD)
        self.assertNotIn(foreign, observed)
        with patch.object(cache, 'process_references',
                          return_value=([], [('/other/tenant/stale.so', foreign, 999999991, False)])):
            with self.assertRaisesRegex(cache.Refusal, 'unresolved deleted'):
                self.retain()
        self.assertTrue((target / 'debug' / 'fixture').exists())
        self.assertTrue((self.pool / 'slot-0' / 'lease.json').exists())

    def test_non_file_maps_deleted_excluded_by_identity(self):
        # Shared-host shape: PostgreSQL backends map SYSV IPC segments and
        # /dev/zero, shown deleted on device 00:01. Those paths denote kernel
        # objects that can never be regular files, so they cannot alias slot
        # output and are excluded (and counted) by identity -- never by
        # device comparison. Real-path maps entries still refuse (above).
        shm = os.makedev(0x00, 0x01)
        with patch.object(cache, 'process_references',
                          return_value=([], [('/SYSV00000000', shm, 1, False),
                                             ('/dev/zero', shm, 2, False)])):
            receipt = self.retain()
        self.assertTrue(all(row['eligible'] for row in receipt['slots']))
        self.assertEqual(receipt['excluded_deleted_references'], 2)
        self.assertFalse((self.pool / 'slot-0' / 'lease.json').exists())

    def test_map_files_missing_stays_fail_closed(self):
        # No map_files entry (anonymous object without one, hidepid, or an
        # exit/munmap race): the kernel-printed identity is kept and stays
        # fail-closed -- the whole run refuses with no mutation.
        pid = self.fake_pid()
        target = self.pool / 'slot-0' / 'target'
        pool_dev = os.stat(target).st_dev
        (pid / 'maps').write_text(
            f'100-200 r--p 00000000 {os.major(pool_dev):x}:{os.minor(pool_dev):x} '
            f'999999991 /different/container/mount/stale.so (deleted)\n')
        with self.assertRaisesRegex(cache.Refusal, 'unresolved deleted'):
            self.retain()
        self.assertTrue((target / 'debug' / 'fixture').exists())
        self.assertTrue((self.pool / 'slot-0' / 'lease.json').exists())

    @contextlib.contextmanager
    def map_files_denied(self):
        real_stat = Path.stat

        def stat(path, *args, **kwargs):
            if 'map_files' in path.parts:
                raise PermissionError('map_files needs CAP_SYS_ADMIN or CAP_CHECKPOINT_RESTORE')
            return real_stat(path, *args, **kwargs)

        with patch.object(Path, 'stat', stat):
            yield

    def test_device_unknown_deleted_refuses_whole(self):
        # A deleted entry with no usable device identity cannot prove
        # non-aliasing, so it stays fail-closed and refuses the whole run.
        with patch.object(cache, 'process_references',
                          return_value=([], [('/elsewhere/stale.so', None, 7, True)])):
            with self.assertRaisesRegex(cache.Refusal, 'unresolved deleted'):
                self.retain()
        self.assertTrue((self.pool / 'slot-0' / 'lease.json').exists())

    def test_unexpected_slot_contents_and_symlink_skip(self):
        slot = self.pool / 'slot-0'
        (slot / 'extra').mkdir()
        row = self.by_slot(self.retain())['slot-0']
        self.assertFalse(row['eligible'])
        self.assertIn('unexpected', row['reason'])
        shutil.rmtree(slot / 'extra')
        (slot / 'target' / 'debug' / 'link').symlink_to(self.root)
        row = self.by_slot(self.retain())['slot-0']
        self.assertFalse(row['eligible'])
        self.assertIn('incomplete slot scan', row['reason'])
        self.assertTrue((slot / 'lease.json').exists())
        (slot / 'target' / 'debug' / 'link').unlink()
        # A symlinked target directory itself must skip only that slot (with
        # a receipt for the healthy slot), never refuse the whole run: the
        # name check above passes while real_directory raises Refusal.
        shutil.rmtree(slot / 'target')
        (slot / 'target').symlink_to(self.root, target_is_directory=True)
        receipt = self.retain()
        by_slot = self.by_slot(receipt)
        self.assertFalse(by_slot['slot-0']['eligible'])
        self.assertIn('real slot directory', by_slot['slot-0']['reason'])
        self.assertTrue((slot / 'lease.json').exists())
        # The healthy slot is still processed (earlier retains in this test
        # already emptied it, so bytes need not move here).
        self.assertTrue(by_slot['slot-1']['eligible'])

class RetainIdleStaleAcceptanceTests(unittest.TestCase):
    """Retain survives long cmdline tokens and reclaims idle_stale slots.

    Incident: the host retain timer exited 75 on every tick because
    process_references() stat every absolute cmdline token, and headless
    Chrome rewrites its argv into one long title. os.stat then fails with
    ENAMETOOLONG, which refused the whole run, so no over-budget slot was
    ever reclaimed.

    RED (fail before the fix, pass after):
    - a cmdline token longer than PATH_MAX is kept as a lexical reference
    - an over-budget in_review slot with idle_stale is reclaimed
    Guards (green before and after):
    - PermissionError and other OSErrors on a cmdline stat still refuse
    - in_review without idle_stale is still skipped
    - idle_stale with live_run or referenced is still skipped
    - idle_stale with a held slot lock is still skipped
    """

    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(dir=os.environ.get('PAPERCLIP_RUN_SCRATCH_DIR'))
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name).resolve()
        self.pool = self.root / 'pool'
        self.pool.mkdir()
        self.policy = {'version': 1, 'slots': 2, 'slot_budget_bytes': 256 * 1024,
                       'min_available_bytes': 1, 'hard_limit_bytes': 1024 * 1024,
                       'quota_receipt': 'synthetic fixture; not a real quota receipt',
                       'scratch_coverage_receipt': 'synthetic fixture; not host coverage'}
        (self.pool / 'policy.json').write_text(json.dumps(self.policy))
        for number in range(2):
            slot = self.pool / f'slot-{number}'
            slot.mkdir()
            target = slot / 'target'
            target.mkdir()
            (target / 'debug').mkdir()
            (target / 'debug' / 'fixture').write_bytes(b'x' * 4096)
            (target / '.rustc_info.json').write_text('{}')
            scratch = slot / 'scratch'
            scratch.mkdir()
            (scratch / 'tmp-out').write_bytes(b'x' * 4096)
            (slot / 'lock').touch()
            (slot / 'lease.json').write_text(json.dumps(
                {'workspace': str(self.root), 'wrapper_pid': 99999999,
                 'started_at': 0, 'cargo_pgid': 99999998}))
        self.proc = self.root / 'proc'
        self.proc.mkdir()
        self.now = time.time()
        self.inventory = {'version': 1, 'complete': True, 'process_scope': 'host',
                          'captured_at_unix': self.now,
                          'slots': [self.row(f'slot-{n}') for n in range(2)]}

    def row(self, name):
        return {'path': str(self.pool / name), 'issue_id': 'fixture-terminal',
                'status': 'done', 'live_run': False, 'referenced': False,
                'target_provenance': 'build_output_only'}

    def retain(self, **kwargs):
        kwargs.setdefault('proc_root', self.proc)
        kwargs.setdefault('now', self.now)
        return cache.shared_pool_retain(self.pool, self.inventory, **kwargs)

    def by_slot(self, receipt):
        return {row['slot']: row for row in receipt['slots']}

    def fake_pid(self):
        pid = self.proc / '123'
        if not pid.exists():
            pid.mkdir()
            (pid / 'fd').mkdir()
            (pid / 'stat').write_text('123 (fixture) S 1 123 123 0 -1 0\n')
            (pid / 'cwd').symlink_to(self.root)
            (pid / 'exe').symlink_to(sys.executable)
            (pid / 'maps').write_text('')
        return pid

    def test_long_cmdline_token_is_kept_as_lexical_reference(self):
        # RED: headless-Chrome argv shape -- one absolute token longer than
        # PATH_MAX. Must survive as (text, None, None) like a missing path,
        # not refuse the whole scan with exit 75.
        pid = self.fake_pid()
        token = '/' + 'x' * 5000
        try:
            os.stat(token)
        except OSError as error:
            self.assertEqual(error.errno, errno.ENAMETOOLONG,
                             f'fixture token must fail with ENAMETOOLONG: {error}')
        else:
            self.fail('fixture token unexpectedly stats; ENAMETOOLONG shape lost')
        (pid / 'cmdline').write_bytes(token.encode() + b'\0')
        refs, _deleted = cache.process_references(self.proc)
        self.assertIn((token, None, None), refs)

    def test_idle_stale_in_review_over_budget_slot_is_reclaimed(self):
        # RED: an over-budget slot is never handed out by acquire() again,
        # so its retained output helps nobody. An in_review row that is
        # idle_stale (and otherwise clean) must be reclaimed.
        slot = self.pool / 'slot-0'
        (slot / 'scratch' / 'retained').write_bytes(
            b'x' * self.policy['slot_budget_bytes'])
        self.assertGreater(cache.usage(slot), self.policy['slot_budget_bytes'])
        row = self.inventory['slots'][0]
        row['status'] = 'in_review'
        row['idle_stale'] = True
        self.assertFalse(row['live_run'])
        self.assertFalse(row['referenced'])
        self.assertEqual(row['target_provenance'], 'build_output_only')
        receipt = self.retain()
        result = self.by_slot(receipt)['slot-0']
        self.assertTrue(result['eligible'], result)
        self.assertGreater(result['reclaimed_bytes'], 0)
        self.assertTrue(result['lock_held_through_mutation'])
        self.assertFalse((slot / 'lease.json').exists())
        self.assertEqual(list((slot / 'target').iterdir()), [])
        self.assertEqual(list((slot / 'scratch').iterdir()), [])

    def test_idle_stale_with_live_run_or_referenced_still_skipped(self):
        # Guard: idle_stale opens only the nonterminal gate. Live and
        # referenced rows stay skipped.
        for key in ('live_run', 'referenced'):
            with self.subTest(key=key):
                row = self.inventory['slots'][0]
                row['status'] = 'in_review'
                row['idle_stale'] = True
                row[key] = True
                try:
                    result = self.by_slot(self.retain())['slot-0']
                finally:
                    row[key] = False
                self.assertFalse(result['eligible'])
                self.assertTrue((self.pool / 'slot-0' / 'lease.json').exists())

if __name__ == '__main__':
    unittest.main()
