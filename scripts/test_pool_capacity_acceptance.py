#!/usr/bin/env python3

import contextlib
import io
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import time
import unittest
from unittest.mock import patch

import cargo_cache as cache

GIB = 1024 ** 3

HOST_SLOTS = 2
HOST_BUDGET = 6442450944
HOST_FLOOR = 10737418240
HOST_HARD = 17179869184
HOST_SIZE = 16729894912
HOST_AVAIL = 10735038464
HOST_FLOOR_PLUS = HOST_FLOOR + HOST_SLOTS * HOST_BUDGET

class FakeStatvfs:

    def __init__(self, size_bytes, avail_bytes, frsize=1):
        self.f_frsize = frsize
        self.f_blocks = size_bytes // frsize
        self.f_bavail = avail_bytes // frsize
        self.f_bfree = self.f_bavail

def provisioning_findings(stderr_text):
    out = []
    for line in stderr_text.strip().splitlines():
        line = line.strip()
        if not line:
            continue
        try:
            obj = json.loads(line)
        except ValueError:
            continue
        if isinstance(obj, dict) and obj.get('finding') == 'pool_provisioning_mismatch':
            out.append(obj)
    return out

def stderr_json_findings(stderr_text):
    out = []
    for line in stderr_text.strip().splitlines():
        line = line.strip()
        if not line:
            continue
        try:
            obj = json.loads(line)
        except ValueError:
            continue
        if isinstance(obj, dict) and 'finding' in obj:
            out.append(obj)
    return out

class PoolFixture(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(dir=os.environ.get('PAPERCLIP_RUN_SCRATCH_DIR'))
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name).resolve()
        self.pool = self.root / 'pool'
        self.pool.mkdir()
        self.true_bin = shutil.which('true') or '/bin/true'

    def save_policy(self, policy):
        self.policy = policy
        (self.pool / 'policy.json').write_text(json.dumps(policy))

    def make_slots(self, count=2):
        for number in range(count):
            slot = self.pool / f'slot-{number}'
            slot.mkdir(exist_ok=True)
            (slot / 'target').mkdir(exist_ok=True)
            (slot / 'scratch').mkdir(exist_ok=True)
            (slot / 'lock').touch(exist_ok=True)

    def host_policy(self):
        return {'version': 1, 'slots': HOST_SLOTS,
                'slot_budget_bytes': HOST_BUDGET,
                'min_available_bytes': HOST_FLOOR,
                'hard_limit_bytes': HOST_HARD,
                'quota_receipt': 'synthetic fixture; not a real quota receipt',
                'scratch_coverage_receipt': 'synthetic fixture; not host coverage'}

    def small_policy(self, floor=4096, budget=256 * 1024, hard=1024 * 1024):
        return {'version': 1, 'slots': 2, 'slot_budget_bytes': budget,
                'min_available_bytes': floor, 'hard_limit_bytes': hard,
                'quota_receipt': 'synthetic fixture; not a real quota receipt',
                'scratch_coverage_receipt': 'synthetic fixture; not host coverage'}

    def dead_pgid(self):
        terminated = subprocess.Popen([self.true_bin])
        terminated.wait()
        self.assertFalse(cache.group_alive(terminated.pid))
        return terminated.pid

    def leases(self):
        return list(self.pool.glob('slot-*/lease.json'))


class BehaviorPinTests(PoolFixture):

    def test_b7_statvfs_error_fails_closed(self):
        self.save_policy(self.small_policy())
        self.make_slots()
        err = io.StringIO()
        argv = ['cargo_cache.py', 'run', '--pool', str(self.pool), '--', 'check']
        with patch.object(os, 'statvfs', side_effect=OSError('denied')):
            with patch.object(cache, 'resolve_cargo', return_value='/bin/true'):
                with patch.object(sys, 'argv', argv):
                    with contextlib.redirect_stderr(err):
                        self.assertEqual(cache.main(), 75)
        self.assertEqual(self.leases(), [])
        self.assertIn('refused', err.getvalue())

if __name__ == '__main__':
    unittest.main()
