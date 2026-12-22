#!/usr/bin/env python3
"""Put one old bug back: undo only a fix commit's production lines on a target revision.

  reintroduce.py FIX TARGET DEST    write the faulty files into the checkout DEST
  reintroduce.py FIX TARGET -       only report whether the fix still reverses

Tests are never undone: neither test files nor `#[cfg(test)]` items inside production files. A fix
with Rust production code is undone in Rust only. Any other fix is undone in the Worker's code.
"""
import os
import re
import subprocess
import sys
import tempfile

TEST_PATH = re.compile(r'(^|/)(tests?|test_[^/]*|[^/]*_tests?)(\.rs|/)|(^|/)test-|[-.]test\.')


def git(*args, ok=False):
    done = subprocess.run(['git', *args], capture_output=True)
    if done.returncode and not ok:
        raise SystemExit(done.stderr.decode())
    return done.stdout.decode('utf-8', 'surrogateescape') if done.returncode == 0 else None


def is_rust(path):
    return bool(re.match(r'(crates/[^/]+/)?src/.*\.rs$', path)) and not TEST_PATH.search(path) \
        and not path.startswith(('crates/testsupport/', 'crates/voice-probe/'))


def is_worker(path):
    return bool(re.match(r'wrangler/.*\.(ts|js|mjs)$', path)) and not TEST_PATH.search(path)


def production(files):
    return [f for f in files if is_rust(f)] or [f for f in files if is_worker(f)]


def test_spans(text):
    """1-based line ranges of `#[cfg(test)]` items."""
    lines = text.split('\n')
    spans = []
    i = 0
    while i < len(lines):
        attribute = re.match(r'^(\s*)#\[cfg\((test|all\(test.*|any\(test.*)\)\]', lines[i])
        if attribute:
            j = i + 1
            while j < len(lines) and lines[j].lstrip().startswith(('#[', '//')):
                j += 1
            if j < len(lines) and lines[j].rstrip().endswith('{'):
                close = attribute.group(1) + '}'
                k = j + 1
                while k < len(lines) and lines[k] not in (close, close + ';'):
                    k += 1
                spans.append((i + 1, k + 1))
                i = k
            else:
                spans.append((i + 1, j + 1))
                i = j
        i += 1
    return spans


def only_tests(spans, lines, first):
    """Checked per line: git can start a hunk in one test item and end it in the next."""
    return all(not line.strip() or any(a <= first + i <= b for a, b in spans) for i, line in enumerate(lines))


def undo(fix, parent, path):
    """(text at FIX, the same text with its production hunks undone or None, the undone hunks)"""
    new = git('show', f'{fix}:{path}', ok=True)
    old = git('show', f'{parent}:{path}', ok=True)
    if new is None or old is None:
        return new, None, []
    new_tests, old_tests = test_spans(new), test_spans(old)
    new_lines, old_lines = new.split('\n'), old.split('\n')
    hunks = []
    diff = git('diff', '-U0', '--no-renames', parent, fix, '--', ':/' + path)
    for m in re.finditer(r'^@@ -(\d+)(?:,(\d+))? \+(\d+)(?:,(\d+))? @@', diff, re.M):
        a, a_len, b, b_len = int(m[1]), int(m[2] or 1), int(m[3]), int(m[4] or 1)
        added = new_lines[b - 1:b - 1 + b_len] if b_len else []
        removed = old_lines[a - 1:a - 1 + a_len] if a_len else []
        if only_tests(new_tests, added, b) and only_tests(old_tests, removed, a):
            continue
        if any(line.strip() and not line.strip().startswith('//') for line in added + removed):
            hunks.append((b if b_len == 0 else b - 1, b_len, removed))
    if not hunks:
        return new, None, []
    faulty = list(new_lines)
    for at, length, removed in reversed(hunks):
        faulty[at:at + length] = removed
    return new, '\n'.join(faulty), hunks


def merge(target, base, faulty):
    with tempfile.TemporaryDirectory() as scratch:
        names = [os.path.join(scratch, name) for name in ('target', 'base', 'faulty')]
        for name, text in zip(names, (target, base, faulty)):
            with open(name, 'w', encoding='utf-8', errors='surrogateescape') as file:
                file.write(text)
        done = subprocess.run(['git', 'merge-file', '-p', '-q', *names], capture_output=True)
        return done.stdout.decode('utf-8', 'surrogateescape') if done.returncode == 0 else None


def replace_blocks(target, base, hunks):
    """Fallback when only the lines around the fix moved: every line it wrote must still be there once."""
    lines, base_lines = target.split('\n'), base.split('\n')
    for at, length, removed in reversed(hunks):
        for up, down in ((3, 3), (2, 2), (1, 1), (2, 0), (0, 2), (1, 0), (0, 1), (0, 0)):
            if not length and 0 in (up, down):
                continue
            before = base_lines[max(0, at - up):at]
            block = before + base_lines[at:at + length + down]
            if sum(len(line.strip()) > 3 for line in block) < 2:
                continue
            found = [i for i in range(len(lines) - len(block) + 1) if lines[i:i + len(block)] == block]
            if len(found) > 1:
                return None
            if found:
                start = found[0] + len(before)
                lines[start:start + length] = removed
                break
        else:
            return None
    return '\n'.join(lines)


def put_back(fix, target):
    """(status, {path: faulty text}, detail). Only status `ok` has files."""
    parent = git('rev-parse', fix + '^').strip()
    files, count = {}, 0
    for path in production(git('diff', '--name-only', '--no-renames', parent, fix).split('\n')):
        base, faulty, hunks = undo(fix, parent, path)
        if faulty is None:
            if base is None or git('cat-file', '-e', f'{parent}:{path}', ok=True) is None:
                return 'file-added-or-removed', {}, path
            continue
        current = git('show', f'{target}:{path}', ok=True)
        if current is None:
            return 'file-gone', {}, path
        text = merge(current, base, faulty)
        if text is None:
            text = replace_blocks(current, base, hunks)
        if text is None:
            return 'conflict', {}, path
        count += len(hunks)
        if text != current:
            files[path] = text
    if not count:
        return 'no-production-hunk', {}, ''
    return ('ok' if files else 'superseded'), files, str(count)


def write(files, dest):
    for path, text in files.items():
        with open(os.path.join(dest, path), 'w', encoding='utf-8', errors='surrogateescape') as file:
            file.write(text)


if __name__ == '__main__':
    if len(sys.argv) != 4:
        raise SystemExit(__doc__)
    status, files, detail = put_back(sys.argv[1], sys.argv[2])
    if sys.argv[3] != '-':
        write(files, sys.argv[3])
    print(status, detail, *files)
    sys.exit(status != 'ok')
