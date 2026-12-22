#!/usr/bin/env python3
"""Rebuild the inventory of historical fixes from git history alone.

  inventory.py [--pin SHA] > evidence/inventory.tsv

Frame: first-parent commits up to the pin whose subject has the conventional type `fix`. The first
matching rule in `classify` decides each row, and every row is kept with its reason.
"""
import argparse
import re
import sys
from concurrent.futures import ThreadPoolExecutor

from reintroduce import git, is_rust, production, put_back

PIN = '8110ad0bb32121f2327debb3cb2e1b23f9cb24bd'
NOT_PRODUCT = re.compile(r'^(tests?|docs?|ci|deps|build-cache|fuzz|testsupport|qa)$')
# Issue #3462 leaves out security, access, credentials, exploits, abuse and vulnerabilities.
SECURITY_SCOPE = re.compile(
    r'^(privacy|permissions?|internal-actions|containment|raid|join-risk|automod|admin|mcp|db-roles|roles|'
    r'admission|assistant|ownership)$')
SECURITY_SUBJECT = re.compile(
    r'secret|credential|bearer|\bauth\b|authenti|authori[tz]|authority|permission|privile|\baccess\b|dual-gate|'
    r'(api|access|scoped|bot|admin|read|key) token|token (authority|bod)|hostile|malicious|inject|mass mention|'
    r'mention-safe|masked-link|sanitiz|neutrali[sz]e|\bforged?\b|untrusted|spoof|RUSTSEC|signed (post|expiry)|'
    r'account key|key ids|everyone role|manage roles|overwrite|lockdown|unlock|room owner|'
    r'owner (grant|cleanup|repair)|guild admin|read-only (role|plan)|login|ambiguous redirect|[:;,] cap |and cap |'
    r'\bcap (untrusted|operator)|quota|flood|hidden fallback|hide /setup|private creation|opt-?(out|in)\b|erasure|'
    r'erase|identity tables', re.I)


def fixes(pin):
    log = git('log', '--first-parent', '--no-renames', '--name-only', '--date=short',
              '--format=%x01%H%x02%ad%x02%s%x02', pin)
    for block in log.split('\x01')[1:]:
        commit, date, subject, files = block.split('\x02', 3)
        if re.match(r'fix(\(|!|:)', subject):
            yield commit, date, subject, files.split()


def classify(fix, pin):
    commit, _, subject, files = fix
    code = production(files)
    scopes = (re.match(r'fix\(([^)]*)\)', subject) or [None, ''])[1]
    if NOT_PRODUCT.match(scopes):
        return 'excluded', 'not-product-scope', ''
    if not code:
        return 'excluded', 'no-bot-or-worker-code', ''
    if any(SECURITY_SCOPE.match(scope.strip()) for scope in scopes.split(',')):
        return 'excluded', 'security-or-access-scope', scopes
    if word := SECURITY_SUBJECT.search(subject):
        return 'excluded', 'security-or-access-subject', word.group(0)
    language = 'rust' if is_rust(code[0]) else 'worker'
    status, _, detail = put_back(commit, pin)
    if status == 'no-production-hunk':
        return 'excluded', 'no-production-line-changed', ''
    if status == 'ok':
        return 'replay', language, detail
    return 'unknown', f'{language}-code-moved-on:{status}', detail


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument('--pin', default=PIN)
    pin = parser.parse_args().pin
    rows = list(fixes(pin))
    with ThreadPoolExecutor(12) as pool:
        results = list(pool.map(lambda fix: classify(fix, pin), rows))
    print('commit', 'date', 'disposition', 'reason', 'detail', 'subject', sep='\t')
    for (commit, date, subject, _), result in zip(rows, results):
        print(commit[:12], date, *result, subject, sep='\t')
    print(f'{len(rows)} fixes at {pin}', file=sys.stderr)
