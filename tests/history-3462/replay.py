#!/usr/bin/env python3
"""Run every property against the bug it is for, the repaired code and unrelated bugs.

  replay.py --work DIR [--pin SHA] [--seeds 3462,1,2,3,4] [--only FIX,FIX] > replay.tsv

DIR becomes a private clone, so this checkout is never touched. Trees, in order:
  main          the pinned revision. Every property must pass.
  main+FIX      the pinned revision with one old bug put back. Only that bug's property may fail.
  FIX^ and FIX  the real faulty and repaired revisions. The property must fail, then pass.
CONTROLS are reversed fixes that belong to no property, so nothing may fail.
Exits 1 when a result differs from that. `no-build` is reported as unknown, never as a detection.
"""
import argparse
import os
import re
import shutil
import subprocess
import sys
import time
import tomllib
from itertools import groupby
from pathlib import Path

import reintroduce

HERE = Path(__file__).resolve().parent
PIN = '8110ad0bb32121f2327debb3cb2e1b23f9cb24bd'
CONTROLS = ['051ba017d']
OUTSIDE = [test['name'] for test in tomllib.loads((HERE / 'Cargo.toml').read_text())['test']]
# Properties for private code. The clone's copy of the file gets one test-only `mod` line for inside/<case>.rs.
INSIDE = {
    'c99ad7f68c': ('crates/bot/src/voice_rooms_limit_tests.rs', ('-p', 'two-bot', '--lib')),
    'cc9adfd5b5': ('crates/bot/src/gateway_tests/onboarding.rs', ('-p', 'two-bot', '--bin', 'two-bot')),
    'ca1fbf50db': ('crates/bot/src/voice_rooms_limit_tests.rs', ('-p', 'two-bot', '--lib')),
    'c18bde75ab': ('crates/bot/src/logging.rs', ('-p', 'two-bot', '--bin', 'two-bot')),
    'cbe21f00b0': ('crates/bot/src/music_commands.rs', ('-p', 'two-bot', '--lib')),
}


def run(*command, cwd, **env):
    return subprocess.run(command, cwd=cwd, env={**os.environ, **env}, capture_output=True, text=True)


def checkout(work, revision):
    subprocess.run(['git', 'checkout', '-q', '-f', '--detach', revision], cwd=work, check=True)


def manifest(cases):
    """Cargo.toml without the other cases and the crates only they need."""
    others = [case for case in OUTSIDE if case not in cases]
    blocks = [block for block in (HERE / 'Cargo.toml').read_text().split('\n\n')
              if not (block.startswith('[[test]]') and any(f'"{case}"' in block for case in others))]
    lines = [line for line in '\n\n'.join(blocks).split('\n') if not line.startswith(tuple(f'{c} =' for c in others))]
    used = set(re.findall(r'"dep:([^"]+)"', '\n'.join(lines)))
    return '\n'.join(line for line in lines if 'optional = true' not in line or line.split(' =')[0] in used)


def mount(work, cases):
    """Yield (folder, cargo arguments, {case: its arguments}) for each build."""
    outside = [case for case in cases if case in OUTSIDE]
    if outside:
        crate = work / 'tests/history-3462'
        for name in ('src', 'cases'):
            shutil.copytree(HERE / name, crate / name, dirs_exist_ok=True)
        (crate / 'Cargo.toml').write_text(manifest(outside))
        shutil.copy(work / 'Cargo.lock', crate / 'Cargo.lock')
        yield crate, ('--all-features',), {case: ('--test', case) for case in outside}
    inside = [case for case in cases if case in INSIDE]
    for case in inside:
        host = work / INSIDE[case][0]
        host.write_text(f'{host.read_text()}\n#[cfg(test)]\n#[path = "{HERE}/inside/{case}.rs"]\nmod {case};\n')
    for target, group in groupby(sorted(inside, key=lambda case: INSIDE[case][1]), key=lambda case: INSIDE[case][1]):
        yield work, (*target, '--features', 'two-bot-core/db', '--locked'), {case: (f'{case}::',) for case in group}


def measure(work, tree, cases, seeds, want):
    unexpected = 0
    for folder, target, arguments in mount(work, cases):
        build = run('cargo', 'test', *target, '--no-run', cwd=folder)
        for case, extra in arguments.items():
            for seed in seeds:
                start = time.monotonic()
                if build.returncode:
                    output = build.stderr
                    failed = '; '.join(re.findall(r'^error.*', output, re.M))[:200]
                    result = 'no-build' if failed else 'error'
                else:
                    test = run('cargo', 'test', *target, *extra, cwd=folder, HISTORY_3462_SEED=seed)
                    output = test.stdout + test.stderr
                    failed = ','.join(re.findall(r'^test (\S+) \.\.\. FAILED', test.stdout, re.M))
                    ran = re.search(r'^test \S+ \.\.\. ok', test.stdout, re.M)
                    result = 'fail' if failed else 'pass' if ran and test.returncode == 0 else 'error'
                expected = result in want(case)
                unexpected += not expected
                print(tree, case, seed, result, 'as-expected' if expected else 'UNEXPECTED', failed,
                      f'{time.monotonic() - start:.1f}', sep='\t', flush=True)
                if not expected:
                    print(tree, case, seed, output[-4000:], file=sys.stderr, flush=True)
    return unexpected


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument('--work', type=Path, required=True)
    parser.add_argument('--pin', default=PIN)
    parser.add_argument('--seeds', default='3462,1,2,3,4')
    parser.add_argument('--only', default='')
    args = parser.parse_args()
    seeds = args.seeds.split(',')
    cases = [case for case in (*OUTSIDE, *INSIDE) if not args.only or case[1:] in args.only.split(',')]
    if not args.work.exists():
        subprocess.run(['git', 'clone', '-q', '--shared', '--no-checkout', HERE.parents[1], args.work], check=True)
    os.chdir(args.work)
    work = Path.cwd()
    print('tree\tproperty\tseed\tresult\texpectation\tfailed\tseconds')
    checkout(work, args.pin)
    unexpected = measure(work, 'main', cases, seeds, lambda _: ['pass'])
    for fix in [*(case[1:] for case in cases), *CONTROLS]:
        checkout(work, args.pin)
        status, files, _ = reintroduce.put_back(fix, args.pin)
        if status != 'ok':
            raise SystemExit(f'{fix} no longer reverses onto {args.pin}: {status}')
        reintroduce.write(files, work)
        unexpected += measure(work, f'main+{fix}', cases, seeds, lambda case: ['fail' if case == f'c{fix}' else 'pass'])
    for case in cases:
        for revision, want in ((f'{case[1:]}^', 'fail'), (case[1:], 'pass')):
            checkout(work, revision)
            unexpected += measure(work, revision, [case], seeds, lambda _: [want, 'no-build'])
    sys.exit(unexpected > 0)


if __name__ == '__main__':
    main()
