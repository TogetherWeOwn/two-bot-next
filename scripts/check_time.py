"""Refuse new lossy time conversions and stale entries in the staged source tree."""

from collections import Counter
from pathlib import Path
import re
import sys

INVENTORY = "scripts/time-conversions.txt"
OWNER = "crates/core/src/temporal.rs"
# Match calls across line breaks, including Duration::as_millis(&elapsed).
RULES = {
    r"\b(?:unix_timestamp(?:_millis|_micros)?|millisecond|microsecond|timestamp_millis|parse_iso_millis)\s*\(":
        "Use Moment::parse and compare before Moment::floor_iso_millis",
    r"\bOffsetDateTime\s*::\s*parse\s*\(":
        "Use Moment::parse for strict RFC 3339",
    r"\b(?:as_secs(?:_f(?:32|64))?|as_seconds_f(?:32|64)|as_millis|as_micros|subsec_(?:millis|micros)|whole_(?:weeks|days|hours|minutes|seconds|milliseconds|microseconds))\s*\(":
        "Compare Span first. Use Span::floor_micros for sums or Span::ceil_millis for deadlines",
    r"\b(?:try_)?(?:from_secs|seconds)_f(?:32|64)\s*\(|\*\s*1_?000\.0\b|\b\w*(?:_ms|_millis|_seconds|timestamp|epoch|_at)\s+as\s+f(?:32|64)\b":
        "Use Span::ceil_from_seconds, then Span::ceil_millis for retries or Span::first_in_window_ms for windows",
    r"(?:/|\.\s*(?:div_euclid|checked_div|saturating_div)\s*\()\s*1(?:_?000){1,3}(?:_?[iu](?:32|64|128))?\b":
        "Use Moment::elapsed_since before Span::floor_seconds or Span::floor_millis",
    r"(?i:extract\s*\(\s*epoch\s+from\s+[\w.]+\s*\)\s*::\s*(?:bigint|int8))":
        "Read the timestamp into Moment and use Moment::elapsed_since",
}
PATTERN = re.compile("|".join(f"(?P<r{i}>{rule})" for i, rule in enumerate(RULES)))
REASONS = tuple(RULES.values())
# A bare divisor can also be a page size or a number-formatting constant.
TIME_OPERAND = re.compile(
    r"(?i)ms\b|millis|micros|nanos|secs?|time|duration|elapsed|epoch|stamp|\b(?:start|end|now|due|leave|completed)\b"
)
FUNCTION = re.compile(r"\bfn\s+(\w+)")
COMMENTS = re.compile(r"(?m)^[ \t]*//[^\n]*|/\*.*?\*/", re.DOTALL)


def sites(root):
    for directory in [root / "src", *sorted(root.glob("crates/*/src"))]:
        for path in sorted(directory.rglob("*")):
            name = path.relative_to(root).as_posix()
            if path.suffix not in (".rs", ".sql") or name == OWNER:
                continue
            source = COMMENTS.sub(lambda m: "\n" * m[0].count("\n"), path.read_text())
            functions = iter(FUNCTION.finditer(source))
            next_fn = next(functions, None)
            owner = "-"
            for match in PATTERN.finditer(source):
                while next_fn and next_fn.start() <= match.start():
                    owner = next_fn[1]
                    next_fn = next(functions, None)
                call = " ".join(match[0].split()).rstrip("(").strip()
                before = source[max(0, match.start() - 150):match.start()].rsplit(";", 1)[-1]
                if before.rstrip().endswith("fn"):
                    continue
                if call.startswith(("/", ".")) and not TIME_OPERAND.search(before):
                    continue
                # Keep two uses of the same method in one function distinct.
                receiver = re.search(r"(\w+(?:\(\))?)\s*\.\s*$", before)
                site = f"{receiver[1]}.{call}" if receiver else call
                if call.startswith("."):
                    site += ")"
                line = source.count("\n", 0, match.start()) + 1
                yield f"{name}:{owner}:{site}", line, REASONS[match.lastindex - 1]


def check(root, previous=None):
    allowed = Counter((root / INVENTORY).read_text().splitlines())
    problems = []
    if previous is not None:
        for entry in allowed - Counter(previous.splitlines()):
            problems.append(f"{INVENTORY}: cannot add {entry}. Use two_bot_core::temporal::Moment or Span")
    for entry, line, reason in sites(root):
        if allowed[entry] > 0:
            allowed[entry] -= 1
        else:
            path, function, site = entry.split(":", 2)
            problems.append(f"{path}:{line}: {function}: refused `{site}`. {reason} (two_bot_core::temporal)")
    for entry in +allowed:
        problems.append(f"{INVENTORY}: remove stale conversion {entry}")
    if problems:
        print(*problems, sep="\n", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(check(Path(__file__).resolve().parents[1]))
