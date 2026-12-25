#!/usr/bin/env python3
"""Check Python release and CI scripts for unchecked JSON dict field reads.

Catches subscript reads like ``row["last_value"]`` on JSON-decoded values when
key presence has not been proven first, including reads after existing decoder
assignments, reads through local or imported wrappers and forwarding helpers,
comprehensions, ``map`` calls, and same-column replacements.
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
    "require_field",
    "require_list",
    "require_object",
    "optional_object",
    "optional_value",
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


def canonical_expr(node: ast.AST) -> str:
    """Version-independent canonical string representation of an AST expression."""
    if isinstance(node, ast.Name):
        return node.id
    if isinstance(node, ast.Constant):
        if isinstance(node.value, str):
            return json.dumps(node.value, ensure_ascii=True)
        if isinstance(node.value, bytes):
            return f"b{json.dumps(node.value.decode('latin1'), ensure_ascii=True)}"
        return repr(node.value)
    if isinstance(node, ast.Attribute):
        return f"{canonical_expr(node.value)}.{node.attr}"
    if isinstance(node, ast.Subscript):
        return f"{canonical_expr(node.value)}[{canonical_expr(node.slice)}]"
    if isinstance(node, ast.Call):
        parts = [canonical_expr(arg) for arg in node.args]
        for kw in node.keywords:
            if kw.arg is None:
                parts.append(f"**{canonical_expr(kw.value)}")
            else:
                parts.append(f"{kw.arg}={canonical_expr(kw.value)}")
        return f"{canonical_expr(node.func)}({', '.join(parts)})"
    if isinstance(node, ast.JoinedStr):
        parts = [canonical_expr(val) for val in node.values]
        return f"f({'+'.join(parts)})"
    if isinstance(node, ast.FormattedValue):
        inner = canonical_expr(node.value)
        conv = f"!{chr(node.conversion)}" if node.conversion in (97, 114, 115) else ""
        spec = f":{canonical_expr(node.format_spec)}" if node.format_spec is not None else ""
        return "{" + inner + conv + spec + "}"
    if isinstance(node, ast.Tuple):
        return "(" + ", ".join(canonical_expr(e) for e in node.elts) + ")"
    if isinstance(node, ast.List):
        return "[" + ", ".join(canonical_expr(e) for e in node.elts) + "]"
    if isinstance(node, ast.Set):
        return "{" + ", ".join(canonical_expr(e) for e in node.elts) + "}"
    if isinstance(node, ast.Slice):
        lo = canonical_expr(node.lower) if node.lower is not None else ""
        hi = canonical_expr(node.upper) if node.upper is not None else ""
        step = f":{canonical_expr(node.step)}" if node.step is not None else ""
        return f"{lo}:{hi}{step}"
    if isinstance(node, ast.UnaryOp):
        return f"({type(node.op).__name__} {canonical_expr(node.operand)})"
    if isinstance(node, ast.BinOp):
        return f"({canonical_expr(node.left)} {type(node.op).__name__} {canonical_expr(node.right)})"
    if isinstance(node, ast.Starred):
        return f"*{canonical_expr(node.value)}"
    children = [canonical_expr(c) for c in ast.iter_child_nodes(node)]
    return f"{type(node).__name__}({', '.join(children)})"


def key_repr(node: ast.AST) -> str | None:
    if isinstance(node, ast.Constant) and isinstance(node.value, str):
        return json.dumps(node.value, ensure_ascii=True)
    if isinstance(node, ast.Name):
        return node.id
    return None


def _is_str_expr(node: ast.AST) -> bool:
    return (isinstance(node, ast.Constant) and isinstance(node.value, str)) or isinstance(node, ast.JoinedStr)


def is_safe_index_slice(node: ast.AST) -> bool:
    if isinstance(node, ast.Slice):
        return True
    if isinstance(node, ast.Constant) and isinstance(node.value, int) and not isinstance(node.value, bool):
        return True
    if isinstance(node, ast.UnaryOp) and isinstance(node.op, (ast.USub, ast.UAdd)):
        return is_safe_index_slice(node.operand)
    if isinstance(node, ast.BinOp) and isinstance(node.op, (ast.Add, ast.Sub, ast.Mult, ast.FloorDiv, ast.Mod)):
        if _is_str_expr(node.left) or _is_str_expr(node.right):
            return False
        if isinstance(node.op, (ast.Sub, ast.FloorDiv)):
            return True
        return is_safe_index_slice(node.left) or is_safe_index_slice(node.right)
    if isinstance(node, ast.Call) and isinstance(node.func, ast.Name) and node.func.id in {"len", "int"}:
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


def dict_key_view_var(expr: ast.AST) -> str | None:
    if isinstance(expr, ast.Name):
        return expr.id
    if (
        isinstance(expr, ast.Call)
        and isinstance(expr.func, ast.Attribute)
        and expr.func.attr == "keys"
        and isinstance(expr.func.value, ast.Name)
        and not expr.args
        and not expr.keywords
    ):
        return expr.func.value.id
    if (
        isinstance(expr, ast.Call)
        and isinstance(expr.func, ast.Name)
        and expr.func.id == "set"
        and len(expr.args) == 1
        and not expr.keywords
        and isinstance(expr.args[0], ast.Name)
    ):
        return expr.args[0].id
    return None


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


def type_of_get_target(expr: ast.AST) -> tuple[str, str] | None:
    if (
        isinstance(expr, ast.Call)
        and isinstance(expr.func, ast.Name)
        and expr.func.id == "type"
        and len(expr.args) == 1
        and not expr.keywords
    ):
        return get_call_target(expr.args[0])
    return None


def _add_set_literal_keys(target_var: str, literal_set: ast.Set | ast.Tuple | ast.List, dest: set[tuple[str, str]]) -> None:
    for elt in literal_set.elts:
        key = key_repr(elt)
        if key is not None:
            dest.add((target_var, key))


def guards_in_expr(expr: ast.AST) -> tuple[set[tuple[str, str]], set[tuple[str, str]]]:
    """Return (positive_guards, negative_guards) proven when expr is True or False."""
    pos: set[tuple[str, str]] = set()
    neg: set[tuple[str, str]] = set()

    # Direct truthiness of row.get("k") proves "k" is present when True.
    direct_get = get_call_target(expr)
    if direct_get is not None:
        pos.add(direct_get)
        return pos, neg

    if isinstance(expr, ast.Compare) and len(expr.ops) == 1 and len(expr.comparators) == 1:
        op = expr.ops[0]
        left = expr.left
        right = expr.comparators[0]

        # "k" in row / "k" in row.keys() / "k" not in row / "k" not in row.keys()
        if isinstance(op, (ast.In, ast.NotIn)):
            right_var = dict_key_view_var(right)
            key = key_repr(left)
            if right_var is not None and key is not None:
                if isinstance(op, ast.In):
                    pos.add((right_var, key))
                else:
                    neg.add((right_var, key))

        # {"a", "b"} <= row.keys() / set(row) == {"a", "b"} / row.keys() >= {"a", "b"}
        if isinstance(op, (ast.LtE, ast.Lt, ast.Eq)) and isinstance(left, ast.Set):
            right_var = dict_key_view_var(right)
            if right_var is not None and not isinstance(right, ast.Name):
                _add_set_literal_keys(right_var, left, pos)
        if isinstance(op, (ast.GtE, ast.Gt, ast.Eq)) and isinstance(right, ast.Set):
            left_var = dict_key_view_var(left)
            if left_var is not None and not isinstance(left, ast.Name):
                _add_set_literal_keys(left_var, right, pos)

        # type(x.get("k")) is int / int is type(x.get("k")) (and is not / == / !=)
        for lhs, rhs in ((left, right), (right, left)):
            tget = type_of_get_target(lhs)
            if tget is not None and is_concrete_non_none_type(rhs):
                if isinstance(op, (ast.Is, ast.Eq)):
                    pos.add(tget)
                elif isinstance(op, (ast.IsNot, ast.NotEq)):
                    neg.add(tget)

        # x.get("k") comparisons against None or non-None constants (either operand order)
        for lhs, rhs in ((left, right), (right, left)):
            got = get_call_target(lhs)
            if got is None:
                continue
            if isinstance(op, ast.Is) and isinstance(rhs, ast.Constant) and rhs.value is None:
                neg.add(got)
            elif isinstance(op, (ast.IsNot, ast.NotEq)) and isinstance(rhs, ast.Constant) and rhs.value is None:
                pos.add(got)
            elif isinstance(op, (ast.Eq, ast.Is)) and is_non_none_constant(rhs):
                pos.add(got)
        got_left = get_call_target(left)
        if got_left is not None and isinstance(op, ast.In) and is_collection_without_none(right):
            pos.add(got_left)
        return pos, neg

    if isinstance(expr, ast.Call):
        # {"a", "b"}.issubset(row) / {"a", "b"}.issubset(row.keys())
        if (
            isinstance(expr.func, ast.Attribute)
            and expr.func.attr == "issubset"
            and isinstance(expr.func.value, ast.Set)
            and len(expr.args) == 1
        ):
            target_var = dict_key_view_var(expr.args[0])
            if target_var is not None:
                _add_set_literal_keys(target_var, expr.func.value, pos)
            return pos, neg
        # row.keys().issuperset({"a", "b"}) / set(row).issuperset({"a", "b"})
        if (
            isinstance(expr.func, ast.Attribute)
            and expr.func.attr == "issuperset"
            and len(expr.args) == 1
            and isinstance(expr.args[0], (ast.Set, ast.Tuple, ast.List))
        ):
            target_var = dict_key_view_var(expr.func.value)
            if target_var is not None and not isinstance(expr.func.value, ast.Name):
                _add_set_literal_keys(target_var, expr.args[0], pos)
            return pos, neg

        if isinstance(expr.func, ast.Name):
            if expr.func.id == "bool" and len(expr.args) == 1:
                got = get_call_target(expr.args[0])
                if got is not None:
                    pos.add(got)
                return pos, neg
            if expr.func.id == "isinstance" and len(expr.args) == 2:
                got = get_call_target(expr.args[0])
                if got is not None and is_concrete_non_none_type(expr.args[1]):
                    pos.add(got)
                return pos, neg
            if expr.func.id in {"all", "any"} and len(expr.args) == 1 and isinstance(expr.args[0], ast.GeneratorExp):
                gen = expr.args[0]
                if (
                    len(gen.generators) == 1
                    and isinstance(gen.elt, ast.Compare)
                    and len(gen.elt.ops) == 1
                    and isinstance(gen.elt.left, ast.Name)
                    and isinstance(gen.generators[0].target, ast.Name)
                    and gen.generators[0].target.id == gen.elt.left.id
                    and isinstance(gen.generators[0].iter, (ast.Tuple, ast.List, ast.Set))
                ):
                    target_var = dict_key_view_var(gen.elt.comparators[0])
                    if target_var is not None:
                        if expr.func.id == "all" and isinstance(gen.elt.ops[0], ast.In):
                            _add_set_literal_keys(target_var, gen.generators[0].iter, pos)
                        elif expr.func.id == "any" and isinstance(gen.elt.ops[0], ast.NotIn):
                            _add_set_literal_keys(target_var, gen.generators[0].iter, neg)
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


def is_focused_keyerror_try(stmt: ast.Try) -> bool:
    """True only for focused KeyError/LookupError EAFP guards, not broad catch-alls."""
    if not stmt.handlers:
        return False
    for handler in stmt.handlers:
        if handler.type is None:
            return False
        if isinstance(handler.type, ast.Name):
            if handler.type.id in {"KeyError", "LookupError"}:
                return True
        elif isinstance(handler.type, ast.Tuple) and handler.type.elts:
            names = [e.id for e in handler.type.elts if isinstance(e, ast.Name)]
            if len(names) == len(handler.type.elts) and set(names) <= {"KeyError", "LookupError"}:
                return True
    return False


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


def func_param_names(fn: ast.FunctionDef | ast.AsyncFunctionDef, *, drop_first: bool = False) -> list[str]:
    pos = [a.arg for a in fn.args.posonlyargs] + [a.arg for a in fn.args.args]
    if drop_first and pos:
        pos = pos[1:]
    return pos


class RepoAnalyzer:
    def __init__(self, root: Path, candidate_files: Sequence[str], target_files: Sequence[str]) -> None:
        self.root = root
        self.trees: dict[str, ast.Module] = {}
        self.imports: dict[str, FileImports] = {}
        self.module_by_stem: dict[str, str] = {}
        self.decoders_in_file: dict[str, set[str]] = {}
        self.methods_in_file: dict[str, set[str]] = {}
        self.funcs_in_file: dict[str, dict[str, ast.FunctionDef | ast.AsyncFunctionDef]] = {}
        self.class_methods: dict[str, dict[str, list[ast.FunctionDef | ast.AsyncFunctionDef]]] = {}
        self.forwarding_funcs: dict[str, dict[str, set[str]]] = {}
        self.forwarding_methods: dict[str, dict[str, set[str]]] = {}
        self.tainted_params: dict[str, dict[str, set[str]]] = {}
        self.tainted_method_params: dict[str, dict[tuple[str, str], set[str]]] = {}
        self._shallow_cache: dict[int, list[ast.AST]] = {}

        checked_candidates = [rel for rel in candidate_files if is_checked_script(rel)]
        by_stem: dict[str, str] = {}
        for rel in checked_candidates:
            stem = Path(rel).stem
            if stem not in by_stem or rel.startswith("scripts/"):
                by_stem[stem] = rel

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
            self.class_methods[rel] = {}
            self.forwarding_funcs[rel] = {}
            self.forwarding_methods[rel] = {}
            self.tainted_params[rel] = {}
            self.tainted_method_params[rel] = {}
            stem = Path(rel).stem
            if stem not in self.module_by_stem or rel.startswith("scripts/"):
                self.module_by_stem[stem] = rel
            for node in tree.body:
                if isinstance(node, (ast.FunctionDef, ast.AsyncFunctionDef)):
                    self.funcs_in_file[rel][node.name] = node
            for node in ast.walk(tree):
                if isinstance(node, ast.ClassDef):
                    for item in node.body:
                        if isinstance(item, (ast.FunctionDef, ast.AsyncFunctionDef)):
                            self.class_methods[rel].setdefault(item.name, []).append(item)
            for mod, _ in file_imp.from_imports.values():
                dep = by_stem.get(mod.rsplit(".", 1)[-1])
                if dep is not None and dep not in seen_needed:
                    queue.append(dep)
            for mod in file_imp.mod_aliases.values():
                dep = by_stem.get(mod.rsplit(".", 1)[-1])
                if dep is not None and dep not in seen_needed:
                    queue.append(dep)

        self._compute_wrappers_and_forwarders()
        self._compute_tainted_params()

    def _shallow(self, stmts: Sequence[ast.stmt]) -> list[ast.AST]:
        key = id(stmts)
        cached = self._shallow_cache.get(key)
        if cached is None:
            cached = list(walk_shallow(stmts))
            self._shallow_cache[key] = cached
        return cached

    def _resolve_callee(
        self, call: ast.Call, rel: str
    ) -> tuple[str | None, ast.FunctionDef | ast.AsyncFunctionDef | None, bool]:
        """Resolve a call to (target_rel, fn_node, is_method) if defined in analyzed files."""
        file_imp = self.imports[rel]
        fn = call.func
        if isinstance(fn, ast.Name):
            local_fn = self.funcs_in_file[rel].get(fn.id)
            if local_fn is not None:
                return rel, local_fn, False
            if fn.id in file_imp.from_imports:
                mod, orig = file_imp.from_imports[fn.id]
                target_rel = self.module_by_stem.get(mod.rsplit(".", 1)[-1])
                if target_rel is not None:
                    ext_fn = self.funcs_in_file.get(target_rel, {}).get(orig)
                    if ext_fn is not None:
                        return target_rel, ext_fn, False
        elif isinstance(fn, ast.Attribute) and isinstance(fn.value, ast.Name):
            mod = file_imp.mod_aliases.get(fn.value.id, fn.value.id)
            target_rel = self.module_by_stem.get(mod.rsplit(".", 1)[-1])
            if target_rel is not None:
                ext_fn = self.funcs_in_file.get(target_rel, {}).get(fn.attr)
                if ext_fn is not None:
                    return target_rel, ext_fn, False
            methods = self.class_methods[rel].get(fn.attr)
            if methods and len(methods) == 1:
                return rel, methods[0], True
        return None, None, False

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

    def _call_forwards_taint(
        self,
        call: ast.Call,
        rel: str,
        tainted_vars: set[str],
        local_decoders: set[str],
    ) -> bool:
        target_rel, callee, is_method = self._resolve_callee(call, rel)
        if target_rel is None or callee is None:
            return False
        fwd_map = self.forwarding_methods[target_rel] if is_method else self.forwarding_funcs[target_rel]
        fwd_params = fwd_map.get(callee.name)
        if not fwd_params:
            return False
        pos_names = func_param_names(callee, drop_first=is_method)
        for idx, arg in enumerate(call.args):
            if idx < len(pos_names) and pos_names[idx] in fwd_params:
                if self._expr_is_tainted(arg, rel, tainted_vars, local_decoders):
                    return True
        for kw in call.keywords:
            if kw.arg is not None and kw.arg in fwd_params:
                if self._expr_is_tainted(kw.value, rel, tainted_vars, local_decoders):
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
            if isinstance(expr.func, ast.Name):
                if expr.func.id in TAINT_TRANSFORMS:
                    return any(self._expr_is_tainted(arg, rel, tainted_vars, local_decoders) for arg in expr.args)
                if expr.func.id == "map" and len(expr.args) >= 2:
                    if self._expr_is_decoder_ref(expr.args[0], rel, local_decoders):
                        return True
                    return any(self._expr_is_tainted(arg, rel, tainted_vars, local_decoders) for arg in expr.args[1:])
                if expr.func.id == "filter" and len(expr.args) >= 2:
                    return self._expr_is_tainted(expr.args[1], rel, tainted_vars, local_decoders)
            return self._call_forwards_taint(expr, rel, tainted_vars, local_decoders)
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
        if isinstance(expr, (ast.ListComp, ast.SetComp, ast.GeneratorExp)):
            comp_tainted = set(tainted_vars)
            iter_tainted = False
            for gen in expr.generators:
                target_names = extract_names(gen.target)
                if self._expr_is_tainted(gen.iter, rel, comp_tainted, local_decoders):
                    iter_tainted = True
                    comp_tainted |= target_names
                else:
                    comp_tainted -= target_names
            return iter_tainted or self._expr_is_tainted(expr.elt, rel, comp_tainted, local_decoders)
        if isinstance(expr, ast.DictComp):
            comp_tainted = set(tainted_vars)
            iter_tainted = False
            for gen in expr.generators:
                target_names = extract_names(gen.target)
                if self._expr_is_tainted(gen.iter, rel, comp_tainted, local_decoders):
                    iter_tainted = True
                    comp_tainted |= target_names
                else:
                    comp_tainted -= target_names
            return (
                iter_tainted
                or self._expr_is_tainted(expr.value, rel, comp_tainted, local_decoders)
                or self._expr_is_tainted(expr.key, rel, comp_tainted, local_decoders)
            )
        if isinstance(expr, (ast.Tuple, ast.List, ast.Set)):
            return any(self._expr_is_tainted(elt, rel, tainted_vars, local_decoders) for elt in expr.elts)
        if isinstance(expr, ast.Dict):
            for key, val in zip(expr.keys, expr.values):
                if key is None and self._expr_is_tainted(val, rel, tainted_vars, local_decoders):
                    return True
                if isinstance(val, (ast.Call, ast.List, ast.Tuple, ast.Dict, ast.ListComp, ast.DictComp, ast.Name)) and self._expr_is_tainted(
                    val, rel, tainted_vars, local_decoders
                ):
                    return True
            return False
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
                if node.name not in local_decoders and self._func_returns_tainted(node, rel, local_decoders, set()):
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
        init_tainted: set[str],
    ) -> bool:
        returns = [n for n in self._shallow(func.body) if isinstance(n, ast.Return) and n.value is not None]
        if not returns:
            return False
        tainted, local_decoders = self._collect_scope_taint(func.body, rel, init_tainted, enclosing_decoders)
        for node in returns:
            if node.value is not None and self._expr_is_tainted(node.value, rel, tainted, local_decoders):
                return True
        return False

    def _func_param_forwards(
        self,
        func: ast.FunctionDef | ast.AsyncFunctionDef,
        rel: str,
        param_name: str,
    ) -> bool:
        """True if tainting param_name causes func to return a value derived from it."""
        returns = [n for n in self._shallow(func.body) if isinstance(n, ast.Return) and n.value is not None]
        if not returns:
            return False
        # Exclude trivial boolean/numeric predicates or formatted-string builders that return non-container types.
        tainted, local_decoders = self._collect_scope_taint(func.body, rel, {param_name}, set())
        for node in returns:
            val = node.value
            if val is None or isinstance(val, (ast.Compare, ast.Constant, ast.JoinedStr)):
                continue
            if isinstance(val, ast.UnaryOp) and isinstance(val.op, ast.Not):
                continue
            # A newly constructed dict literal with fixed keys (no `**tainted` unpack) is a structured return, not a raw passthrough.
            if isinstance(val, ast.Dict) and all(k is not None for k in val.keys):
                continue
            if self._expr_is_tainted(val, rel, tainted, local_decoders):
                return True
        return False

    def _compute_wrappers_and_forwarders(self) -> None:
        # First precompute functions that have at least one value-returning return statement.
        changed = True
        while changed:
            changed = False
            for rel, tree in self.trees.items():
                decoders = self.decoders_in_file[rel]
                methods = self.methods_in_file[rel]
                fwd_funcs = self.forwarding_funcs[rel]
                fwd_methods = self.forwarding_methods[rel]
                for node in tree.body:
                    if isinstance(node, (ast.FunctionDef, ast.AsyncFunctionDef)):
                        if node.name not in decoders and self._func_returns_tainted(node, rel, decoders, set()):
                            decoders.add(node.name)
                            changed = True
                        if node.name not in decoders:
                            known_fwd = fwd_funcs.setdefault(node.name, set())
                            all_params = func_param_names(node) + [a.arg for a in node.args.kwonlyargs]
                            for param in all_params:
                                if param not in known_fwd and self._func_param_forwards(node, rel, param):
                                    known_fwd.add(param)
                                    changed = True
                for cls_node in ast.walk(tree):
                    if isinstance(cls_node, ast.ClassDef):
                        for item in cls_node.body:
                            if isinstance(item, (ast.FunctionDef, ast.AsyncFunctionDef)):
                                if item.name not in methods and self._func_returns_tainted(item, rel, decoders, set()):
                                    methods.add(item.name)
                                    changed = True
                                if item.name not in methods:
                                    known_fwd = fwd_methods.setdefault(item.name, set())
                                    is_static = any(
                                        isinstance(d, ast.Name) and d.id == "staticmethod" for d in item.decorator_list
                                    )
                                    all_params = func_param_names(item, drop_first=not is_static) + [
                                        a.arg for a in item.args.kwonlyargs
                                    ]
                                    for param in all_params:
                                        if param not in known_fwd and self._func_param_forwards(item, rel, param):
                                            known_fwd.add(param)
                                            changed = True

    def _compute_tainted_params(self) -> None:
        for rel, tree in self.trees.items():
            funcs = self.funcs_in_file[rel]
            class_defs = [n for n in ast.walk(tree) if isinstance(n, ast.ClassDef)]
            methods_by_cls: dict[str, dict[str, ast.FunctionDef | ast.AsyncFunctionDef]] = {}
            all_methods_by_name: dict[str, list[tuple[str, ast.FunctionDef | ast.AsyncFunctionDef]]] = {}
            for cls in class_defs:
                cls_map: dict[str, ast.FunctionDef | ast.AsyncFunctionDef] = {}
                for item in cls.body:
                    if isinstance(item, (ast.FunctionDef, ast.AsyncFunctionDef)):
                        cls_map[item.name] = item
                        all_methods_by_name.setdefault(item.name, []).append((cls.name, item))
                methods_by_cls[cls.name] = cls_map

            scope_entries: list[tuple[str | None, str | None, Sequence[ast.stmt], list[ast.Call]]] = [
                (
                    None,
                    None,
                    tree.body,
                    [n for n in self._shallow(tree.body) if isinstance(n, ast.Call)],
                )
            ]
            for name, fn in funcs.items():
                scope_entries.append((None, name, fn.body, [n for n in self._shallow(fn.body) if isinstance(n, ast.Call)]))
            for cls_name, cls_map in methods_by_cls.items():
                for mname, mfn in cls_map.items():
                    scope_entries.append((cls_name, mname, mfn.body, [n for n in self._shallow(mfn.body) if isinstance(n, ast.Call)]))

            changed = True
            while changed:
                changed = False
                for cls_name, scope_name, stmts, calls in scope_entries:
                    if not calls:
                        continue
                    init_tainted: set[str]
                    if cls_name is not None and scope_name is not None:
                        init_tainted = self.tainted_method_params[rel].get((cls_name, scope_name), set())
                    elif scope_name is not None:
                        init_tainted = self.tainted_params[rel].get(scope_name, set())
                    else:
                        init_tainted = set()
                    tainted, local_decoders = self._collect_scope_taint(
                        stmts, rel, init_tainted, set(), is_module=cls_name is None and scope_name is None
                    )
                    for node in calls:
                        if isinstance(node.func, ast.Name) and node.func.id in funcs:
                            callee = funcs[node.func.id]
                            pos_args = func_param_names(callee)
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
                        elif isinstance(node.func, ast.Attribute) and node.func.attr in all_methods_by_name:
                            targets = all_methods_by_name[node.func.attr]
                            if cls_name is not None and isinstance(node.func.value, ast.Name) and node.func.value.id in {"self", "cls"}:
                                own = methods_by_cls.get(cls_name, {}).get(node.func.attr)
                                targets = [(cls_name, own)] if own is not None else []
                            for target_cls, mcallee in targets:
                                is_static = any(
                                    isinstance(d, ast.Name) and d.id == "staticmethod" for d in mcallee.decorator_list
                                )
                                pos_args = func_param_names(mcallee, drop_first=not is_static)
                                m_taint = self.tainted_method_params[rel].setdefault((target_cls, mcallee.name), set())
                                for idx, arg in enumerate(node.args):
                                    if idx < len(pos_args) and self._expr_is_tainted(arg, rel, tainted, local_decoders):
                                        if pos_args[idx] not in m_taint:
                                            m_taint.add(pos_args[idx])
                                            changed = True
                                for kw in node.keywords:
                                    if kw.arg is not None and self._expr_is_tainted(kw.value, rel, tainted, local_decoders):
                                        if kw.arg not in m_taint:
                                            m_taint.add(kw.arg)
                                            changed = True

    def _block_has_decoder_call(self, stmts: Sequence[ast.stmt], rel: str, local_decoders: set[str]) -> bool:
        for node in self._shallow(stmts):
            if isinstance(node, ast.Call) and self._call_is_decoder(node, rel, local_decoders):
                return True
        return False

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

        def check_expr(
            expr: ast.AST,
            guarded: set[tuple[str, str]],
            in_focused_keyerr: bool,
            scope_tainted: set[str],
        ) -> None:
            if isinstance(expr, ast.BoolOp) and isinstance(expr.op, ast.And):
                cur = set(guarded)
                for val in expr.values:
                    check_expr(val, cur, in_focused_keyerr, scope_tainted)
                    pos, _ = guards_in_expr(val)
                    cur |= pos
                return
            if isinstance(expr, ast.BoolOp) and isinstance(expr.op, ast.Or):
                cur = set(guarded)
                for val in expr.values:
                    check_expr(val, cur, in_focused_keyerr, scope_tainted)
                    _, neg = guards_in_expr(val)
                    cur |= neg
                return
            if isinstance(expr, ast.IfExp):
                check_expr(expr.test, guarded, in_focused_keyerr, scope_tainted)
                pos, neg = guards_in_expr(expr.test)
                check_expr(expr.body, guarded | pos, in_focused_keyerr, scope_tainted)
                check_expr(expr.orelse, guarded | neg, in_focused_keyerr, scope_tainted)
                return
            if isinstance(expr, (ast.ListComp, ast.SetComp, ast.GeneratorExp, ast.DictComp)):
                comp_tainted = set(scope_tainted)
                comp_guarded = set(guarded)
                for gen in expr.generators:
                    check_expr(gen.iter, comp_guarded, in_focused_keyerr, comp_tainted)
                    target_names = extract_names(gen.target)
                    if self._expr_is_tainted(gen.iter, rel, comp_tainted, local_decoders):
                        comp_tainted |= target_names
                    else:
                        comp_tainted -= target_names
                    comp_guarded = {pair for pair in comp_guarded if pair[0] not in target_names}
                    if isinstance(gen.target, ast.Name):
                        iter_var = dict_key_view_var(gen.iter)
                        if iter_var is not None:
                            comp_guarded.add((iter_var, gen.target.id))
                    elif (
                        isinstance(gen.target, ast.Tuple)
                        and len(gen.target.elts) == 2
                        and isinstance(gen.target.elts[0], ast.Name)
                        and isinstance(gen.iter, ast.Call)
                        and isinstance(gen.iter.func, ast.Attribute)
                        and gen.iter.func.attr == "items"
                        and isinstance(gen.iter.func.value, ast.Name)
                    ):
                        comp_guarded.add((gen.iter.func.value.id, gen.target.elts[0].id))
                    for if_clause in gen.ifs:
                        check_expr(if_clause, comp_guarded, in_focused_keyerr, comp_tainted)
                        pos, _ = guards_in_expr(if_clause)
                        comp_guarded |= pos
                if isinstance(expr, ast.DictComp):
                    check_expr(expr.key, comp_guarded, in_focused_keyerr, comp_tainted)
                    check_expr(expr.value, comp_guarded, in_focused_keyerr, comp_tainted)
                else:
                    check_expr(expr.elt, comp_guarded, in_focused_keyerr, comp_tainted)
                return
            if isinstance(expr, ast.Subscript) and isinstance(expr.ctx, ast.Load):
                check_expr(expr.value, guarded, in_focused_keyerr, scope_tainted)
                check_expr(expr.slice, guarded, in_focused_keyerr, scope_tainted)
                if (
                    not in_focused_keyerr
                    and not is_safe_index_slice(expr.slice)
                    and self._expr_is_tainted(expr.value, rel, scope_tainted, local_decoders)
                ):
                    key = key_repr(expr.slice)
                    is_guarded = (
                        isinstance(expr.value, ast.Name)
                        and key is not None
                        and (expr.value.id, key) in guarded
                    )
                    if not is_guarded:
                        target_str = canonical_expr(expr.value)
                        key_str = key if key is not None else canonical_expr(expr.slice)
                        findings.append(
                            Finding(
                                path=rel,
                                scope=scope_name,
                                line=expr.lineno,
                                col=expr.col_offset + 1,
                                target=target_str,
                                key=key_str,
                            )
                        )
                return
            for child in ast.iter_child_nodes(expr):
                if not isinstance(child, (ast.FunctionDef, ast.AsyncFunctionDef, ast.ClassDef)):
                    check_expr(child, guarded, in_focused_keyerr, scope_tainted)

        def invalidate(guarded: set[tuple[str, str]], assigned: set[str]) -> set[tuple[str, str]]:
            if not assigned:
                return guarded
            return {pair for pair in guarded if pair[0] not in assigned}

        def check_block(
            block: Sequence[ast.stmt],
            guarded: set[tuple[str, str]],
            in_focused_keyerr: bool,
        ) -> None:
            cur = set(guarded)
            for st in block:
                if isinstance(st, (ast.FunctionDef, ast.AsyncFunctionDef)):
                    nested_scope = st.name if scope_name == "<module>" else f"{scope_name}.{st.name}"
                    param_taint: set[str] = (
                        self.tainted_params[rel].get(st.name, set()) if scope_name == "<module>" else set()
                    )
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
                            m_param_taint: set[str] = self.tainted_method_params[rel].get((st.name, item.name), set())
                            self._check_scope(
                                item.body, rel, method_scope, m_param_taint, local_decoders, set(), findings
                            )
                    continue
                if isinstance(st, ast.If):
                    check_expr(st.test, cur, in_focused_keyerr, tainted)
                    pos, neg = guards_in_expr(st.test)
                    check_block(st.body, cur | pos, in_focused_keyerr)
                    check_block(st.orelse, cur | neg, in_focused_keyerr)
                    if block_exits(st.body) and not st.orelse:
                        cur |= neg
                    elif block_exits(st.orelse) and not block_exits(st.body):
                        cur |= pos
                    continue
                if isinstance(st, ast.Try):
                    focused = (
                        is_focused_keyerror_try(st)
                        and not self._block_has_decoder_call(st.body, rel, local_decoders)
                    )
                    check_block(st.body, cur, in_focused_keyerr or focused)
                    for handler in st.handlers:
                        check_block(handler.body, cur, in_focused_keyerr)
                    check_block(st.orelse, cur, in_focused_keyerr)
                    check_block(st.finalbody, cur, in_focused_keyerr)
                    continue
                if isinstance(st, (ast.For, ast.AsyncFor)):
                    check_expr(st.iter, cur, in_focused_keyerr, tainted)
                    loop_guarded = set(cur)
                    if isinstance(st.target, ast.Name):
                        iter_var = dict_key_view_var(st.iter)
                        if iter_var is not None:
                            loop_guarded.add((iter_var, st.target.id))
                    elif (
                        isinstance(st.target, ast.Tuple)
                        and len(st.target.elts) == 2
                        and isinstance(st.target.elts[0], ast.Name)
                        and isinstance(st.iter, ast.Call)
                        and isinstance(st.iter.func, ast.Attribute)
                        and st.iter.func.attr == "items"
                        and isinstance(st.iter.func.value, ast.Name)
                    ):
                        loop_guarded.add((st.iter.func.value.id, st.target.elts[0].id))
                    check_block(st.body, loop_guarded, in_focused_keyerr)
                    check_block(st.orelse, cur, in_focused_keyerr)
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
                            _add_set_literal_keys(var_name, st.iter, cur)
                    continue
                if isinstance(st, ast.With):
                    for item in st.items:
                        check_expr(item.context_expr, cur, in_focused_keyerr, tainted)
                    check_block(st.body, cur, in_focused_keyerr)
                    continue
                if isinstance(st, ast.While):
                    check_expr(st.test, cur, in_focused_keyerr, tainted)
                    pos, _ = guards_in_expr(st.test)
                    check_block(st.body, cur | pos, in_focused_keyerr)
                    check_block(st.orelse, cur, in_focused_keyerr)
                    continue
                if isinstance(st, ast.Match):
                    check_expr(st.subject, cur, in_focused_keyerr, tainted)
                    for case in st.cases:
                        case_guarded = set(cur)
                        if case.guard is not None:
                            check_expr(case.guard, case_guarded, in_focused_keyerr, tainted)
                            pos, _ = guards_in_expr(case.guard)
                            case_guarded |= pos
                        check_block(case.body, case_guarded, in_focused_keyerr)
                    continue
                if isinstance(st, ast.Assert):
                    check_expr(st.test, cur, in_focused_keyerr, tainted)
                    if st.msg is not None:
                        check_expr(st.msg, cur, in_focused_keyerr, tainted)
                    pos, _ = guards_in_expr(st.test)
                    cur |= pos
                    continue
                if isinstance(st, ast.Expr) and isinstance(st.value, ast.Call):
                    if isinstance(st.value.func, ast.Name) and st.value.func.id == "require" and st.value.args:
                        check_expr(st.value, cur, in_focused_keyerr, tainted)
                        pos, _ = guards_in_expr(st.value.args[0])
                        cur |= pos
                        continue
                    if (
                        isinstance(st.value.func, ast.Attribute)
                        and st.value.func.attr == "setdefault"
                        and isinstance(st.value.func.value, ast.Name)
                        and st.value.args
                    ):
                        check_expr(st.value, cur, in_focused_keyerr, tainted)
                        key = key_repr(st.value.args[0])
                        if key is not None:
                            cur.add((st.value.func.value.id, key))
                        continue
                if isinstance(st, ast.Assign):
                    check_expr(st.value, cur, in_focused_keyerr, tainted)
                    assigned: set[str] = set()
                    added_keys: set[tuple[str, str]] = set()
                    for target in st.targets:
                        check_expr(target, cur, in_focused_keyerr, tainted)
                        if isinstance(target, ast.Subscript) and isinstance(target.value, ast.Name):
                            key = key_repr(target.slice)
                            if key is not None:
                                added_keys.add((target.value.id, key))
                        else:
                            assigned |= extract_names(target)
                            if isinstance(target, ast.Name) and isinstance(st.value, ast.Dict):
                                for lit_key in st.value.keys:
                                    if lit_key is not None:
                                        kr = key_repr(lit_key)
                                        if kr is not None:
                                            added_keys.add((target.id, kr))
                    cur = invalidate(cur, assigned) | added_keys
                    continue
                if isinstance(st, ast.AnnAssign):
                    if st.value is not None:
                        check_expr(st.value, cur, in_focused_keyerr, tainted)
                        assigned = extract_names(st.target)
                        added_keys = set()
                        if isinstance(st.target, ast.Name) and isinstance(st.value, ast.Dict):
                            for lit_key in st.value.keys:
                                if lit_key is not None:
                                    kr = key_repr(lit_key)
                                    if kr is not None:
                                        added_keys.add((st.target.id, kr))
                        cur = invalidate(cur, assigned) | added_keys
                    continue
                for child in ast.iter_child_nodes(st):
                    check_expr(child, cur, in_focused_keyerr, tainted)

        check_block(stmts, init_guarded, False)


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
    full_mode = args.write_baseline or not args.paths or args.paths == ["."]

    if full_mode:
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

    checked_set = set(target_files)
    stale: list[tuple[BaselineKey, int, int]] = []
    for bkey, allowed_count in sorted(allowed.items()):
        if full_mode or bkey.path in checked_set:
            actual = seen.get(bkey, 0)
            if actual < allowed_count:
                stale.append((bkey, allowed_count, actual))

    for err in errors:
        print(
            f"{err.path}:{err.line}:{err.col} - error: unchecked JSON field read "
            f"{err.target}[{err.key}] in {err.scope}; validate key presence or use "
            "scripts/script_intake.py parse_json with typed accessors (unsafe-json-read)",
            file=sys.stderr,
        )
    for bkey, allowed_count, actual in stale:
        print(
            f"{bkey.path}: stale json-reads baseline entry ({bkey.scope}, {bkey.target}[{bkey.key}]): "
            f"allowed {allowed_count}, found {actual}; run scripts/lint-python.sh --update-baseline "
            "(stale-json-read-baseline)",
            file=sys.stderr,
        )
    return 1 if (errors or stale) else 0


if __name__ == "__main__":
    raise SystemExit(main())
