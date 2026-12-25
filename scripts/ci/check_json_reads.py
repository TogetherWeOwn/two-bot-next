#!/usr/bin/env python3
"""Check Python release and CI scripts for unchecked JSON dict field reads.

Catches subscript reads like ``row["last_value"]`` on JSON-decoded values when
key presence has not been proven first, including reads after existing decoder
assignments, reads through local or imported wrapper functions, and same-column
replacements.
"""

from __future__ import annotations

import argparse
import ast
from collections import Counter
from collections.abc import Iterable, Iterator, Sequence
import json
import os
from pathlib import Path
import sys
from typing import NamedTuple

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from script_intake import (
    expect_list,
    expect_object,
    optional_value,
    parse_json,
    require_int,
    require_str,
)
sys.path.pop(0)

SKIP_DIRS = frozenset({
    ".git",
    ".venv",
    ".t3",
    ".wrangler",
    ".idea",
    "node_modules",
    "target",
    "__pycache__",
    ".pytest_cache",
    ".ruff_cache",
    "build",
    "dist",
})

EXCLUDED_FILES = frozenset({
    "scripts/script_intake.py",
    "scripts/ci/check-python-intake.py",
    "scripts/ci/check_json_reads.py",
})

DIRECT_JSON_FUNCS = frozenset({"decode_json", "decode_legacy_json", "parse_json"})
DIRECT_JSON_ATTRS = frozenset({
    ("json", "loads"),
    ("json", "load"),
    ("json", "JSONDecoder"),
    ("script_intake", "decode_json"),
    ("script_intake", "decode_legacy_json"),
    ("script_intake", "parse_json"),
    ("scripts.script_intake", "decode_json"),
    ("scripts.script_intake", "decode_legacy_json"),
    ("scripts.script_intake", "parse_json"),
})
CONCRETE_NON_NONE_TYPES = frozenset({
    "bool",
    "bytes",
    "bytearray",
    "dict",
    "float",
    "frozenset",
    "int",
    "list",
    "set",
    "str",
    "tuple",
})
TAINT_METHODS = frozenset({"get", "pop", "setdefault", "copy", "values", "items"})
TAINT_TRANSFORMS = frozenset({
    "expect_list",
    "expect_object",
    "list",
    "iter",
    "reversed",
    "sorted",
})


class Finding(NamedTuple):
    path: str
    scope: str
    line: int
    col: int
    target: str
    key: str


class BaselineKey(NamedTuple):
    path: str
    scope: str
    target: str
    key: str


class FileImports(NamedTuple):
    from_imports: dict[str, tuple[str, str]]
    mod_aliases: dict[str, str]


def is_checked_script(rel_path: str) -> bool:
    if rel_path in EXCLUDED_FILES or not rel_path.endswith(".py"):
        return False
    path = Path(rel_path)
    if path.name == "test_site_sweep.py":
        return True
    if path.name.startswith(("test_", "test-")):
        return False
    return "tests" not in path.parts


def discover_python_files(root: Path) -> list[str]:
    found: list[str] = []
    for dirpath, dirnames, filenames in os.walk(root):
        dirnames[:] = [d for d in dirnames if d not in SKIP_DIRS]
        rel_dir = Path(dirpath).relative_to(root)
        for name in filenames:
            if name.endswith(".py"):
                rel = (rel_dir / name).as_posix()
                found.append(rel.removeprefix("./"))
    found.sort()
    return found


def collect_imports(tree: ast.AST) -> FileImports:
    from_imports: dict[str, tuple[str, str]] = {}
    mod_aliases: dict[str, str] = {}
    for node in ast.walk(tree):
        if isinstance(node, ast.Import):
            for alias in node.names:
                local = alias.asname or alias.name.split(".", 1)[0]
                mod_aliases[local] = alias.name
        elif isinstance(node, ast.ImportFrom) and node.module:
            for alias in node.names:
                if alias.name == "*":
                    continue
                from_imports[alias.asname or alias.name] = (node.module, alias.name)
    return FileImports(from_imports, mod_aliases)


def extract_names(target: ast.AST) -> set[str]:
    if isinstance(target, ast.Name):
        return {target.id}
    if isinstance(target, (ast.Tuple, ast.List)):
        out: set[str] = set()
        for elt in target.elts:
            out |= extract_names(elt)
        return out
    if isinstance(target, ast.Starred):
        return extract_names(target.value)
    return set()


def key_repr(node: ast.AST) -> str | None:
    if isinstance(node, ast.Constant) and isinstance(node.value, str):
        return repr(node.value)
    if isinstance(node, ast.Name):
        return node.id
    return None


def is_safe_index_slice(node: ast.AST) -> bool:
    if isinstance(node, ast.Slice):
        return True
    if isinstance(node, ast.Constant) and isinstance(node.value, int) and not isinstance(node.value, bool):
        return True
    if (
        isinstance(node, ast.UnaryOp)
        and isinstance(node.op, ast.USub)
        and isinstance(node.operand, ast.Constant)
        and isinstance(node.operand.value, int)
        and not isinstance(node.operand.value, bool)
    ):
        return True
    return False


def is_concrete_non_none_type(node: ast.AST) -> bool:
    if isinstance(node, ast.Name):
        return node.id in CONCRETE_NON_NONE_TYPES
    if isinstance(node, ast.Tuple) and node.elts:
        return all(is_concrete_non_none_type(elt) for elt in node.elts)
    return False


def is_non_none_constant(node: ast.AST) -> bool:
    return isinstance(node, ast.Constant) and node.value is not None


def is_collection_without_none(node: ast.AST) -> bool:
    if isinstance(node, (ast.Tuple, ast.List, ast.Set)) and node.elts:
        return all(is_non_none_constant(elt) for elt in node.elts)
    return False


def get_call_target(expr: ast.AST) -> tuple[str, str] | None:
    if (
        isinstance(expr, ast.Call)
        and isinstance(expr.func, ast.Attribute)
        and expr.func.attr == "get"
        and isinstance(expr.func.value, ast.Name)
        and len(expr.args) == 1
        and not expr.keywords
    ):
        key = key_repr(expr.args[0])
        if key is not None:
            return (expr.func.value.id, key)
    return None


def guards_in_expr(expr: ast.AST) -> tuple[set[tuple[str, str]], set[tuple[str, str]]]:
    """Return (positive_guards, negative_guards) proven when expr is True or False."""
    pos: set[tuple[str, str]] = set()
    neg: set[tuple[str, str]] = set()

    if isinstance(expr, ast.Compare) and len(expr.ops) == 1 and len(expr.comparators) == 1:
        op = expr.ops[0]
        left = expr.left
        right = expr.comparators[0]

        if isinstance(op, ast.In) and isinstance(right, ast.Name):
            key = key_repr(left)
            if key is not None:
                pos.add((right.id, key))
        elif isinstance(op, ast.NotIn) and isinstance(right, ast.Name):
            key = key_repr(left)
            if key is not None:
                neg.add((right.id, key))
        elif isinstance(op, (ast.LtE, ast.Lt)) and isinstance(left, ast.Set):
            target_name: str | None = None
            if (
                isinstance(right, ast.Call)
                and isinstance(right.func, ast.Attribute)
                and right.func.attr == "keys"
                and isinstance(right.func.value, ast.Name)
            ):
                target_name = right.func.value.id
            elif (
                isinstance(right, ast.Call)
                and isinstance(right.func, ast.Name)
                and right.func.id == "set"
                and len(right.args) == 1
                and isinstance(right.args[0], ast.Name)
            ):
                target_name = right.args[0].id
            if target_name is not None:
                for elt in left.elts:
                    key = key_repr(elt)
                    if key is not None:
                        pos.add((target_name, key))

        # type(x.get("k")) is int / is not int
        if (
            isinstance(left, ast.Call)
            and isinstance(left.func, ast.Name)
            and left.func.id == "type"
            and len(left.args) == 1
            and is_concrete_non_none_type(right)
        ):
            got = get_call_target(left.args[0])
            if got is not None:
                if isinstance(op, (ast.Is, ast.Eq)):
                    pos.add(got)
                elif isinstance(op, (ast.IsNot, ast.NotEq)):
                    neg.add(got)

        # x.get("k") comparisons against None or non-None constants
        got = get_call_target(left)
        if got is not None:
            if isinstance(op, ast.Is) and isinstance(right, ast.Constant) and right.value is None:
                neg.add(got)
            elif isinstance(op, ast.IsNot) and isinstance(right, ast.Constant) and right.value is None:
                pos.add(got)
            elif isinstance(op, (ast.Eq, ast.Is)) and is_non_none_constant(right):
                pos.add(got)
            elif isinstance(op, ast.In) and is_collection_without_none(right):
                pos.add(got)
        return pos, neg

    if isinstance(expr, ast.Call) and isinstance(expr.func, ast.Name):
        if expr.func.id == "isinstance" and len(expr.args) == 2:
            got = get_call_target(expr.args[0])
            if got is not None and is_concrete_non_none_type(expr.args[1]):
                pos.add(got)
            return pos, neg
        if expr.func.id == "all" and len(expr.args) == 1 and isinstance(expr.args[0], ast.GeneratorExp):
            gen = expr.args[0]
            if (
                len(gen.generators) == 1
                and isinstance(gen.elt, ast.Compare)
                and len(gen.elt.ops) == 1
                and isinstance(gen.elt.ops[0], ast.In)
                and isinstance(gen.elt.left, ast.Name)
                and isinstance(gen.elt.comparators[0], ast.Name)
                and isinstance(gen.generators[0].target, ast.Name)
                and gen.generators[0].target.id == gen.elt.left.id
                and isinstance(gen.generators[0].iter, (ast.Tuple, ast.List, ast.Set))
            ):
                var = gen.elt.comparators[0].id
                for elt in gen.generators[0].iter.elts:
                    key = key_repr(elt)
                    if key is not None:
                        pos.add((var, key))
            return pos, neg

    if isinstance(expr, ast.UnaryOp) and isinstance(expr.op, ast.Not):
        inner_pos, inner_neg = guards_in_expr(expr.operand)
        return inner_neg, inner_pos

    if isinstance(expr, ast.BoolOp):
        if isinstance(expr.op, ast.And):
            for value in expr.values:
                val_pos, _ = guards_in_expr(value)
                pos |= val_pos
        elif isinstance(expr.op, ast.Or):
            for value in expr.values:
                _, val_neg = guards_in_expr(value)
                neg |= val_neg
        return pos, neg

    return pos, neg


def stmt_exits(stmt: ast.stmt) -> bool:
    if isinstance(stmt, (ast.Return, ast.Raise, ast.Continue, ast.Break)):
        return True
    if isinstance(stmt, ast.Expr) and isinstance(stmt.value, ast.Call):
        fn = stmt.value.func
        if isinstance(fn, ast.Attribute) and isinstance(fn.value, ast.Name):
            if (fn.value.id == "sys" and fn.attr == "exit") or (fn.value.id == "parser" and fn.attr == "error"):
                return True
    if isinstance(stmt, ast.If) and stmt.orelse:
        return block_exits(stmt.body) and block_exits(stmt.orelse)
    return False


def block_exits(stmts: Sequence[ast.stmt]) -> bool:
    return bool(stmts) and stmt_exits(stmts[-1])


def walk_shallow(nodes: Iterable[ast.AST]) -> Iterator[ast.AST]:
    stack: list[ast.AST] = list(reversed(list(nodes)))
    while stack:
        node = stack.pop()
        if isinstance(node, (ast.FunctionDef, ast.AsyncFunctionDef, ast.ClassDef)):
            continue
        yield node
        children = list(ast.iter_child_nodes(node))
        for child in reversed(children):
            stack.append(child)


class RepoAnalyzer:
    def __init__(self, root: Path, candidate_files: Sequence[str], target_files: Sequence[str]) -> None:
        self.root = root
        self.trees: dict[str, ast.Module] = {}
        self.imports: dict[str, FileImports] = {}
        self.module_by_stem: dict[str, str] = {}
        self.decoders_in_file: dict[str, set[str]] = {}
        self.methods_in_file: dict[str, set[str]] = {}
        self.funcs_in_file: dict[str, dict[str, ast.FunctionDef | ast.AsyncFunctionDef]] = {}
        self.tainted_params: dict[str, dict[str, set[str]]] = {}
        self._shallow_cache: dict[int, list[ast.AST]] = {}

        checked_candidates = [rel for rel in candidate_files if is_checked_script(rel)]
        by_stem: dict[str, str] = {}
        for rel in checked_candidates:
            stem = Path(rel).stem
            if stem not in by_stem or rel.startswith("scripts/"):
                by_stem[stem] = rel

        # Parse only requested target files plus their transitive intra-repo imports (or all checked scripts in full mode).
        needed: list[str] = []
        seen_needed: set[str] = set()
        queue: list[str] = [rel for rel in target_files if is_checked_script(rel)]
        while queue:
            rel = queue.pop()
            if rel in seen_needed:
                continue
            full_path = root / rel
            if not full_path.is_file():
                continue
            seen_needed.add(rel)
            src = full_path.read_text(encoding="utf-8")
            tree = ast.parse(src, filename=rel)
            self.trees[rel] = tree
            file_imp = collect_imports(tree)
            self.imports[rel] = file_imp
            self.decoders_in_file[rel] = set()
            self.methods_in_file[rel] = set()
            self.funcs_in_file[rel] = {}
            self.tainted_params[rel] = {}
            stem = Path(rel).stem
            if stem not in self.module_by_stem or rel.startswith("scripts/"):
                self.module_by_stem[stem] = rel
            for node in tree.body:
                if isinstance(node, (ast.FunctionDef, ast.AsyncFunctionDef)):
                    self.funcs_in_file[rel][node.name] = node
            needed.append(rel)
            for mod, _ in file_imp.from_imports.values():
                dep = by_stem.get(mod.rsplit(".", 1)[-1])
                if dep is not None and dep not in seen_needed:
                    queue.append(dep)
            for mod in file_imp.mod_aliases.values():
                dep = by_stem.get(mod.rsplit(".", 1)[-1])
                if dep is not None and dep not in seen_needed:
                    queue.append(dep)

        self._compute_decoder_wrappers()
        self._compute_tainted_params()

    def _call_is_decoder(
        self,
        call: ast.Call,
        rel: str,
        local_decoders: set[str],
    ) -> bool:
        file_imp = self.imports[rel]
        fn = call.func
        if isinstance(fn, ast.Name):
            if fn.id in local_decoders or fn.id in self.decoders_in_file[rel]:
                return True
            if fn.id in file_imp.from_imports:
                mod, orig = file_imp.from_imports[fn.id]
                if mod in {"script_intake", "scripts.script_intake"} and orig in DIRECT_JSON_FUNCS:
                    return True
                if mod == "json" and orig in {"loads", "load", "JSONDecoder"}:
                    return True
                target_rel = self.module_by_stem.get(mod.rsplit(".", 1)[-1])
                if target_rel is not None and orig in self.decoders_in_file.get(target_rel, ()):
                    return True
        elif isinstance(fn, ast.Attribute):
            if isinstance(fn.value, ast.Name):
                mod = file_imp.mod_aliases.get(fn.value.id, fn.value.id)
                if (mod, fn.attr) in DIRECT_JSON_ATTRS:
                    return True
                target_rel = self.module_by_stem.get(mod.rsplit(".", 1)[-1])
                if target_rel is not None and fn.attr in self.decoders_in_file.get(target_rel, ()):
                    return True
                if fn.attr in self.methods_in_file[rel]:
                    return True
            elif isinstance(fn.value, ast.Call):
                if fn.attr in {"decode", "raw_decode"} and self._call_is_decoder(fn.value, rel, local_decoders):
                    return True
        return False

    def _expr_is_tainted(
        self,
        expr: ast.AST,
        rel: str,
        tainted_vars: set[str],
        local_decoders: set[str],
    ) -> bool:
        if isinstance(expr, ast.Name):
            return expr.id in tainted_vars
        if isinstance(expr, ast.Call):
            if self._call_is_decoder(expr, rel, local_decoders):
                return True
            if isinstance(expr.func, ast.Attribute) and expr.func.attr in TAINT_METHODS:
                return self._expr_is_tainted(expr.func.value, rel, tainted_vars, local_decoders)
            if isinstance(expr.func, ast.Name) and expr.func.id in TAINT_TRANSFORMS:
                return any(self._expr_is_tainted(arg, rel, tainted_vars, local_decoders) for arg in expr.args)
            return False
        if isinstance(expr, ast.Subscript):
            return self._expr_is_tainted(expr.value, rel, tainted_vars, local_decoders)
        if isinstance(expr, ast.BoolOp):
            return any(self._expr_is_tainted(val, rel, tainted_vars, local_decoders) for val in expr.values)
        if isinstance(expr, ast.IfExp):
            return (
                self._expr_is_tainted(expr.body, rel, tainted_vars, local_decoders)
                or self._expr_is_tainted(expr.orelse, rel, tainted_vars, local_decoders)
            )
        if isinstance(expr, ast.NamedExpr):
            return self._expr_is_tainted(expr.value, rel, tainted_vars, local_decoders)
        if isinstance(expr, (ast.ListComp, ast.GeneratorExp)):
            return any(self._expr_is_tainted(gen.iter, rel, tainted_vars, local_decoders) for gen in expr.generators)
        if isinstance(expr, ast.Tuple):
            return any(self._expr_is_tainted(elt, rel, tainted_vars, local_decoders) for elt in expr.elts)
        return False

    def _expr_is_decoder_ref(self, expr: ast.AST, rel: str, local_decoders: set[str]) -> bool:
        file_imp = self.imports[rel]
        if isinstance(expr, ast.Name):
            if expr.id in local_decoders or expr.id in self.decoders_in_file[rel]:
                return True
            if expr.id in file_imp.from_imports:
                mod, orig = file_imp.from_imports[expr.id]
                if mod in {"script_intake", "scripts.script_intake"} and orig in DIRECT_JSON_FUNCS:
                    return True
                if mod == "json" and orig in {"loads", "load", "JSONDecoder"}:
                    return True
                target_rel = self.module_by_stem.get(mod.rsplit(".", 1)[-1])
                if target_rel is not None and orig in self.decoders_in_file.get(target_rel, ()):
                    return True
        elif isinstance(expr, ast.Attribute) and isinstance(expr.value, ast.Name):
            mod = file_imp.mod_aliases.get(expr.value.id, expr.value.id)
            if (mod, expr.attr) in DIRECT_JSON_ATTRS:
                return True
            target_rel = self.module_by_stem.get(mod.rsplit(".", 1)[-1])
            if target_rel is not None and expr.attr in self.decoders_in_file.get(target_rel, ()):
                return True
        elif isinstance(expr, ast.Lambda):
            return self._expr_is_tainted(expr.body, rel, set(), local_decoders)
        return False

    def _shallow(self, stmts: Sequence[ast.stmt]) -> list[ast.AST]:
        key = id(stmts)
        cached = self._shallow_cache.get(key)
        if cached is None:
            cached = list(walk_shallow(stmts))
            self._shallow_cache[key] = cached
        return cached

    def _collect_scope_taint(
        self,
        stmts: Sequence[ast.stmt],
        rel: str,
        init_tainted: set[str],
        init_decoders: set[str],
        *,
        is_module: bool = False,
    ) -> tuple[set[str], set[str]]:
        tainted = set(init_tainted)
        local_decoders = set(init_decoders)
        shallow = self._shallow(stmts)
        nested_fns = (
            []
            if is_module
            else [n for n in stmts if isinstance(n, (ast.FunctionDef, ast.AsyncFunctionDef))]
        )
        changed = True
        while changed:
            changed = False
            for node in nested_fns:
                if node.name not in local_decoders and self._func_returns_tainted(node, rel, local_decoders):
                    local_decoders.add(node.name)
                    changed = True
            for node in shallow:
                if isinstance(node, ast.Assign):
                    if self._expr_is_decoder_ref(node.value, rel, local_decoders):
                        for target in node.targets:
                            names = extract_names(target)
                            if not names <= local_decoders:
                                local_decoders |= names
                                changed = True
                    if self._expr_is_tainted(node.value, rel, tainted, local_decoders):
                        for target in node.targets:
                            if isinstance(target, ast.Subscript) and isinstance(target.value, ast.Name):
                                if target.value.id not in tainted:
                                    tainted.add(target.value.id)
                                    changed = True
                            else:
                                names = extract_names(target)
                                if not names <= tainted:
                                    tainted |= names
                                    changed = True
                elif isinstance(node, ast.AnnAssign) and node.value is not None:
                    if self._expr_is_decoder_ref(node.value, rel, local_decoders):
                        names = extract_names(node.target)
                        if not names <= local_decoders:
                            local_decoders |= names
                            changed = True
                    if self._expr_is_tainted(node.value, rel, tainted, local_decoders):
                        names = extract_names(node.target)
                        if not names <= tainted:
                            tainted |= names
                            changed = True
                elif isinstance(node, ast.NamedExpr):
                    if self._expr_is_tainted(node.value, rel, tainted, local_decoders):
                        if node.target.id not in tainted:
                            tainted.add(node.target.id)
                            changed = True
                elif isinstance(node, (ast.For, ast.AsyncFor)):
                    if self._expr_is_tainted(node.iter, rel, tainted, local_decoders):
                        names = extract_names(node.target)
                        if not names <= tainted:
                            tainted |= names
                            changed = True
                elif isinstance(node, ast.Match):
                    if self._expr_is_tainted(node.subject, rel, tainted, local_decoders):
                        for case in node.cases:
                            for sub in ast.walk(case.pattern):
                                if isinstance(sub, ast.MatchAs) and sub.name is not None:
                                    if sub.name not in tainted:
                                        tainted.add(sub.name)
                                        changed = True
                elif isinstance(node, ast.Call) and isinstance(node.func, ast.Attribute):
                    if (
                        node.func.attr in {"append", "extend"}
                        and isinstance(node.func.value, ast.Name)
                        and any(self._expr_is_tainted(arg, rel, tainted, local_decoders) for arg in node.args)
                    ):
                        if node.func.value.id not in tainted:
                            tainted.add(node.func.value.id)
                            changed = True
        return tainted, local_decoders

    def _func_returns_tainted(
        self,
        func: ast.FunctionDef | ast.AsyncFunctionDef,
        rel: str,
        enclosing_decoders: set[str],
    ) -> bool:
        tainted, local_decoders = self._collect_scope_taint(func.body, rel, set(), enclosing_decoders)
        for node in self._shallow(func.body):
            if isinstance(node, ast.Return) and node.value is not None:
                if self._expr_is_tainted(node.value, rel, tainted, local_decoders):
                    return True
        return False

    def _compute_decoder_wrappers(self) -> None:
        changed = True
        while changed:
            changed = False
            for rel, tree in self.trees.items():
                decoders = self.decoders_in_file[rel]
                methods = self.methods_in_file[rel]
                for node in tree.body:
                    if isinstance(node, (ast.FunctionDef, ast.AsyncFunctionDef)):
                        if node.name not in decoders and self._func_returns_tainted(node, rel, decoders):
                            decoders.add(node.name)
                            changed = True
                    elif isinstance(node, ast.ClassDef):
                        for item in node.body:
                            if isinstance(item, (ast.FunctionDef, ast.AsyncFunctionDef)):
                                if item.name not in methods and self._func_returns_tainted(item, rel, decoders):
                                    methods.add(item.name)
                                    changed = True

    def _compute_tainted_params(self) -> None:
        for rel, tree in self.trees.items():
            funcs = self.funcs_in_file[rel]
            if not funcs:
                continue
            scope_entries: list[tuple[str | None, Sequence[ast.stmt], list[ast.Call]]] = [
                (
                    None,
                    tree.body,
                    [
                        n
                        for n in walk_shallow(tree.body)
                        if isinstance(n, ast.Call) and isinstance(n.func, ast.Name) and n.func.id in funcs
                    ],
                )
            ]
            for name, fn in funcs.items():
                calls = [
                    n
                    for n in walk_shallow(fn.body)
                    if isinstance(n, ast.Call) and isinstance(n.func, ast.Name) and n.func.id in funcs
                ]
                scope_entries.append((name, fn.body, calls))
            changed = True
            while changed:
                changed = False
                for scope_name, stmts, calls in scope_entries:
                    if not calls:
                        continue
                    init_tainted: set[str] = (
                        self.tainted_params[rel].get(scope_name, set()) if scope_name is not None else set()
                    )
                    tainted, local_decoders = self._collect_scope_taint(
                        stmts, rel, init_tainted, set(), is_module=scope_name is None
                    )
                    for node in calls:
                        if not isinstance(node.func, ast.Name):
                            continue
                        callee = funcs[node.func.id]
                        pos_args = [a.arg for a in callee.args.posonlyargs] + [a.arg for a in callee.args.args]
                        callee_taint = self.tainted_params[rel].setdefault(callee.name, set())
                        for idx, arg in enumerate(node.args):
                            if idx < len(pos_args) and self._expr_is_tainted(arg, rel, tainted, local_decoders):
                                if pos_args[idx] not in callee_taint:
                                    callee_taint.add(pos_args[idx])
                                    changed = True
                        for kw in node.keywords:
                            if kw.arg is not None and self._expr_is_tainted(kw.value, rel, tainted, local_decoders):
                                if kw.arg not in callee_taint:
                                    callee_taint.add(kw.arg)
                                    changed = True

    def check_file(self, rel: str) -> list[Finding]:
        tree = self.trees.get(rel)
        if tree is None:
            return []
        findings: list[Finding] = []
        self._check_scope(tree.body, rel, "<module>", set(), set(), set(), findings)
        return findings

    def _check_scope(
        self,
        stmts: Sequence[ast.stmt],
        rel: str,
        scope_name: str,
        init_tainted: set[str],
        init_decoders: set[str],
        init_guarded: set[tuple[str, str]],
        findings: list[Finding],
    ) -> None:
        tainted, local_decoders = self._collect_scope_taint(
            stmts, rel, init_tainted, init_decoders, is_module=scope_name == "<module>"
        )

        def check_expr(expr: ast.AST, guarded: set[tuple[str, str]], scope_tainted: set[str]) -> None:
            if isinstance(expr, ast.BoolOp) and isinstance(expr.op, ast.And):
                cur = set(guarded)
                for val in expr.values:
                    check_expr(val, cur, scope_tainted)
                    pos, _ = guards_in_expr(val)
                    cur |= pos
                return
            if isinstance(expr, ast.BoolOp) and isinstance(expr.op, ast.Or):
                cur = set(guarded)
                for val in expr.values:
                    check_expr(val, cur, scope_tainted)
                    _, neg = guards_in_expr(val)
                    cur |= neg
                return
            if isinstance(expr, ast.IfExp):
                check_expr(expr.test, guarded, scope_tainted)
                pos, neg = guards_in_expr(expr.test)
                check_expr(expr.body, guarded | pos, scope_tainted)
                check_expr(expr.orelse, guarded | neg, scope_tainted)
                return
            if isinstance(expr, (ast.ListComp, ast.SetComp, ast.GeneratorExp, ast.DictComp)):
                comp_tainted = set(scope_tainted)
                comp_guarded = set(guarded)
                for gen in expr.generators:
                    check_expr(gen.iter, comp_guarded, comp_tainted)
                    if self._expr_is_tainted(gen.iter, rel, comp_tainted, local_decoders):
                        comp_tainted |= extract_names(gen.target)
                    if isinstance(gen.target, ast.Name):
                        if isinstance(gen.iter, ast.Name):
                            comp_guarded.add((gen.iter.id, gen.target.id))
                        elif (
                            isinstance(gen.iter, ast.Call)
                            and isinstance(gen.iter.func, ast.Attribute)
                            and gen.iter.func.attr == "keys"
                            and isinstance(gen.iter.func.value, ast.Name)
                        ):
                            comp_guarded.add((gen.iter.func.value.id, gen.target.id))
                    for if_clause in gen.ifs:
                        check_expr(if_clause, comp_guarded, comp_tainted)
                        pos, _ = guards_in_expr(if_clause)
                        comp_guarded |= pos
                if isinstance(expr, ast.DictComp):
                    check_expr(expr.key, comp_guarded, comp_tainted)
                    check_expr(expr.value, comp_guarded, comp_tainted)
                else:
                    check_expr(expr.elt, comp_guarded, comp_tainted)
                return
            if isinstance(expr, ast.Subscript) and isinstance(expr.ctx, ast.Load):
                check_expr(expr.value, guarded, scope_tainted)
                check_expr(expr.slice, guarded, scope_tainted)
                if (
                    not is_safe_index_slice(expr.slice)
                    and self._expr_is_tainted(expr.value, rel, scope_tainted, local_decoders)
                ):
                    key = key_repr(expr.slice)
                    is_guarded = (
                        isinstance(expr.value, ast.Name)
                        and key is not None
                        and (expr.value.id, key) in guarded
                    )
                    if not is_guarded:
                        target_str = expr.value.id if isinstance(expr.value, ast.Name) else ast.unparse(expr.value)
                        findings.append(
                            Finding(
                                path=rel,
                                scope=scope_name,
                                line=expr.lineno,
                                col=expr.col_offset + 1,
                                target=target_str,
                                key=key or ast.unparse(expr.slice),
                            )
                        )
                return
            for child in ast.iter_child_nodes(expr):
                if not isinstance(child, (ast.FunctionDef, ast.AsyncFunctionDef, ast.ClassDef)):
                    check_expr(child, guarded, scope_tainted)

        def invalidate(guarded: set[tuple[str, str]], assigned: set[str]) -> set[tuple[str, str]]:
            if not assigned:
                return guarded
            return {pair for pair in guarded if pair[0] not in assigned}

        def check_block(block: Sequence[ast.stmt], guarded: set[tuple[str, str]]) -> None:
            cur = set(guarded)
            for st in block:
                if isinstance(st, (ast.FunctionDef, ast.AsyncFunctionDef)):
                    nested_scope = st.name if scope_name == "<module>" else f"{scope_name}.{st.name}"
                    param_taint: set[str] = (
                        self.tainted_params[rel].get(st.name, set()) if scope_name == "<module>" else set()
                    )
                    # Nested functions can read enclosing tainted variables and guards.
                    nested_init_taint: set[str] = (tainted | param_taint) - {
                        a.arg
                        for a in (
                            *st.args.posonlyargs,
                            *st.args.args,
                            *st.args.kwonlyargs,
                        )
                        if a.arg not in param_taint
                    }
                    self._check_scope(st.body, rel, nested_scope, nested_init_taint, local_decoders, cur, findings)
                    continue
                if isinstance(st, ast.ClassDef):
                    for item in st.body:
                        if isinstance(item, (ast.FunctionDef, ast.AsyncFunctionDef)):
                            method_scope = f"{st.name}.{item.name}"
                            self._check_scope(item.body, rel, method_scope, set(), local_decoders, set(), findings)
                    continue
                if isinstance(st, ast.If):
                    check_expr(st.test, cur, tainted)
                    pos, neg = guards_in_expr(st.test)
                    check_block(st.body, cur | pos)
                    check_block(st.orelse, cur | neg)
                    if block_exits(st.body) and not st.orelse:
                        cur |= neg
                    elif block_exits(st.orelse) and not block_exits(st.body):
                        cur |= pos
                    continue
                if isinstance(st, ast.Try):
                    check_block(st.body, cur)
                    for handler in st.handlers:
                        check_block(handler.body, cur)
                    check_block(st.orelse, cur)
                    check_block(st.finalbody, cur)
                    continue
                if isinstance(st, (ast.For, ast.AsyncFor)):
                    check_expr(st.iter, cur, tainted)
                    loop_guarded = set(cur)
                    if isinstance(st.target, ast.Name):
                        if isinstance(st.iter, ast.Name):
                            loop_guarded.add((st.iter.id, st.target.id))
                        elif (
                            isinstance(st.iter, ast.Call)
                            and isinstance(st.iter.func, ast.Attribute)
                            and st.iter.func.attr == "keys"
                            and isinstance(st.iter.func.value, ast.Name)
                        ):
                            loop_guarded.add((st.iter.func.value.id, st.target.id))
                    check_block(st.body, loop_guarded)
                    check_block(st.orelse, cur)
                    # Propagate field validation loops: for field in ("a", "b"): if ...: raise
                    if (
                        isinstance(st.target, ast.Name)
                        and isinstance(st.iter, (ast.Tuple, ast.List, ast.Set))
                        and not any(isinstance(node, ast.Break) for node in walk_shallow(st.body))
                    ):
                        validated_vars: set[str] = set()
                        for body_stmt in st.body:
                            if isinstance(body_stmt, ast.If) and block_exits(body_stmt.body) and not body_stmt.orelse:
                                _, neg = guards_in_expr(body_stmt.test)
                                for var_name, key_name in neg:
                                    if key_name == st.target.id:
                                        validated_vars.add(var_name)
                        for var_name in validated_vars:
                            for elt in st.iter.elts:
                                key = key_repr(elt)
                                if key is not None:
                                    cur.add((var_name, key))
                    continue
                if isinstance(st, ast.With):
                    for item in st.items:
                        check_expr(item.context_expr, cur, tainted)
                    check_block(st.body, cur)
                    continue
                if isinstance(st, ast.While):
                    check_expr(st.test, cur, tainted)
                    pos, _ = guards_in_expr(st.test)
                    check_block(st.body, cur | pos)
                    check_block(st.orelse, cur)
                    continue
                if isinstance(st, ast.Match):
                    check_expr(st.subject, cur, tainted)
                    for case in st.cases:
                        case_guarded = set(cur)
                        if case.guard is not None:
                            check_expr(case.guard, case_guarded, tainted)
                            pos, _ = guards_in_expr(case.guard)
                            case_guarded |= pos
                        check_block(case.body, case_guarded)
                    continue
                if isinstance(st, ast.Assert):
                    check_expr(st.test, cur, tainted)
                    if st.msg is not None:
                        check_expr(st.msg, cur, tainted)
                    pos, _ = guards_in_expr(st.test)
                    cur |= pos
                    continue
                if (
                    isinstance(st, ast.Expr)
                    and isinstance(st.value, ast.Call)
                    and isinstance(st.value.func, ast.Name)
                    and st.value.func.id == "require"
                    and st.value.args
                ):
                    check_expr(st.value, cur, tainted)
                    pos, _ = guards_in_expr(st.value.args[0])
                    cur |= pos
                    continue
                if isinstance(st, ast.Assign):
                    check_expr(st.value, cur, tainted)
                    assigned: set[str] = set()
                    for target in st.targets:
                        check_expr(target, cur, tainted)
                        assigned |= extract_names(target)
                    cur = invalidate(cur, assigned)
                    continue
                if isinstance(st, ast.AnnAssign):
                    if st.value is not None:
                        check_expr(st.value, cur, tainted)
                        cur = invalidate(cur, extract_names(st.target))
                    continue
                for child in ast.iter_child_nodes(st):
                    check_expr(child, cur, tainted)

        check_block(stmts, init_guarded)


def load_baseline_entries(path: Path) -> dict[BaselineKey, int]:
    if not path.is_file():
        return {}
    raw = path.read_text(encoding="utf-8")
    root_obj = expect_object(parse_json(raw), label="json-reads baseline")
    entries = expect_list(optional_value(root_obj, "entries"), label="json-reads baseline.entries")
    counts: dict[BaselineKey, int] = {}
    for item in entries:
        entry = expect_object(item, label="json-reads baseline entry")
        key = BaselineKey(
            path=require_str(entry, "path", label="baseline entry", non_empty=True),
            scope=require_str(entry, "scope", label="baseline entry", non_empty=True),
            target=require_str(entry, "target", label="baseline entry", non_empty=True),
            key=require_str(entry, "key", label="baseline entry", non_empty=True),
        )
        counts[key] = require_int(entry, "count", label="baseline entry", low=1)
    return counts


def write_baseline_entries(path: Path, findings: Sequence[Finding]) -> int:
    counts = Counter(
        BaselineKey(f.path, f.scope, f.target, f.key)
        for f in findings
    )
    rows: list[dict[str, object]] = [
        {"path": k.path, "scope": k.scope, "target": k.target, "key": k.key, "count": count}
        for k, count in sorted(counts.items())
    ]
    lines = ['{"entries":[']
    for idx, row in enumerate(rows):
        comma = "," if idx + 1 < len(rows) else ""
        lines.append(json.dumps(row, separators=(",", ":")) + comma)
    lines.append("]}")
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text("\n".join(lines) + "\n", encoding="utf-8")
    return sum(counts.values())


class _CliArgs(argparse.Namespace):
    root: str = "."
    baseline: str = ".basedpyright/json-reads-baseline.json"
    write_baseline: bool = False
    paths: list[str] = []


def main(argv: Sequence[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--root", default=".")
    parser.add_argument("--baseline", default=".basedpyright/json-reads-baseline.json")
    parser.add_argument("--write-baseline", action="store_true")
    parser.add_argument("paths", nargs="*")
    args = parser.parse_args(argv, namespace=_CliArgs())

    root = Path(args.root).resolve()
    baseline_path = Path(args.baseline)
    if not baseline_path.is_absolute():
        baseline_path = root / baseline_path

    all_files = discover_python_files(root)

    if args.write_baseline or not args.paths or args.paths == ["."]:
        target_files: list[str] = [rel for rel in all_files if is_checked_script(rel)]
    else:
        target_files = []
        for raw_path in args.paths:
            candidate = Path(raw_path)
            rel = (
                candidate.resolve().relative_to(root).as_posix()
                if candidate.is_absolute()
                else candidate.as_posix().removeprefix("./")
            )
            if is_checked_script(rel):
                target_files.append(rel)

    analyzer = RepoAnalyzer(root, all_files, target_files)

    if args.write_baseline:
        all_findings: list[Finding] = []
        for rel in target_files:
            all_findings.extend(analyzer.check_file(rel))
        total = write_baseline_entries(baseline_path, all_findings)
        print(f"json-reads: wrote {total} legacy read entries to {baseline_path}")
        return 0

    allowed = load_baseline_entries(baseline_path)
    seen: Counter[BaselineKey] = Counter()
    errors: list[Finding] = []
    for rel in target_files:
        for finding in analyzer.check_file(rel):
            bkey = BaselineKey(finding.path, finding.scope, finding.target, finding.key)
            seen[bkey] += 1
            if seen[bkey] > allowed.get(bkey, 0):
                errors.append(finding)

    for err in errors:
        print(
            f"{err.path}:{err.line}:{err.col} - error: unchecked JSON field read "
            f"{err.target}[{err.key}] in {err.scope}; validate key presence or use "
            "scripts/script_intake.py parse_json with typed accessors (unsafe-json-read)",
            file=sys.stderr,
        )
    return 1 if errors else 0


if __name__ == "__main__":
    raise SystemExit(main())
