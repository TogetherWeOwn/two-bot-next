#!/usr/bin/env python3
"""Pool capacity-contract acceptance: provisioning warning + floor/lease pins.

A-tests define the startup warning contract (run_cargo, after load_policy,
before the floor check): if floor + slots*budget > fs_size or hard_limit >
fs_size (statvfs on the pool path), print a structured stderr JSON finding
and continue unchanged (warning, never refusal).

Positive A-cases (A1, A4-A8) are RED on current code (no warning exists yet)
and go green when the Builder implements the finding. A2/A3/A9 are no-finding
negative controls: green before and after by design. A10 pins frsize scaling:
24 GiB stays silent, 20 GiB warns with the exact byte size.

B-tests pin current behavior and must stay green before and after.

Finding shape (adopted exactly as recommended, no deviation):
  {"finding": "pool_provisioning_mismatch",
   "floor_plus_budgets_bytes": int, "hard_limit_bytes": int,
   "filesystem_size_bytes": int, "slots": int,
   "slot_budget_bytes": int, "min_available_bytes": int}

Offline only: tmp fixture pools, `true` stub or tiny Python stubs, mocked
os.statvfs / cache.available. No network, no live pool, no compiling Cargo.
"""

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
HOST_BUDGET = 6442450944  # 6 GiB
HOST_FLOOR = 10737418240  # 10 GiB (min_available_bytes)
HOST_HARD = 17179869184  # 16 GiB
HOST_SIZE = 16729894912  # host loop fs size (~15.58 GiB)
HOST_AVAIL = 10735038464  # host avail < floor (floor symptom)
HOST_FLOOR_PLUS = HOST_FLOOR + HOST_SLOTS * HOST_BUDGET  # 22 GiB

class FakeStatvfs:
    """Minimal statvfs double: exact byte sizes via frsize=1 by default."""

    def __init__(self, size_bytes, avail_bytes, frsize=1):
        self.f_frsize = frsize
        self.f_blocks = size_bytes // frsize
        self.f_bavail = avail_bytes // frsize
        self.f_bfree = self.f_bavail

def provisioning_findings(stderr_text):
    """All pool_provisioning_mismatch JSON objects on stderr."""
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
    """All JSON findings on stderr, in order (for precedence checks)."""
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
    """B-suite: behavior pins that hold before and after the warning."""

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
