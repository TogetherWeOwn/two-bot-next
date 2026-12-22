#!/usr/bin/env python3
"""Count the outside packages in each shipped build, and the fewest it could have.

    python3 tests/experiment-3459/measure.py

Needs Python, Cargo and network access to crates.io for packages not yet cached.
Compiles nothing. Rewrites results.json next to this file.
"""

import concurrent.futures
import json
import os
import subprocess
import tempfile
from pathlib import Path

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[1]
TARGET = "x86_64-unknown-linux-gnu"  # the only platform CI builds and deny.toml checks

# Each build must keep `keep`: the published Discord, TLS and encryption packages the
# rule forbids replacing with our own code. The floor treats everything else as free
# to delete. `native` lists libraries the Dockerfile adds, which Cargo cannot see.
BUILDS = {
    "bot": {
        "package": "two-bot",
        "keep": ["twilight-gateway", "twilight-http", "twilight-model"],
        "native": [],
    },
    "music worker": {
        "package": "music-worker",
        "keep": ["twilight-gateway", "twilight-model", "chacha20poly1305"],
        "native": ["libdave", "mlspp", "nlohmann-json", "openssl"],
    },
    "operator tools": {
        "package": "two-bot-cutover",
        "keep": ["twilight-http", "twilight-model"],
        "native": [],
    },
    "voice probe": {"package": "two-bot-voice-probe", "keep": [], "native": []},
}
TLS_CHOICES = ["rustls-platform-verifier", "rustls-webpki-roots", "rustls-native-roots", "native-tls"]


def cargo(args, cwd):
    env = {**os.environ, "RUSTC_BOOTSTRAP": "1"}  # --unit-graph is an unstable Cargo flag
    done = subprocess.run(["cargo", *args], cwd=cwd, env=env, capture_output=True, text=True)
    if done.returncode:
        raise SystemExit(f"cargo {' '.join(args)} failed:\n{done.stderr}")
    return done.stdout


class Plan:
    """Cargo's build plan for one package: every unit it would compile and what each uses."""

    def __init__(self, package, cwd, locked=True):
        args = ["build", "--release", "--target", TARGET, "-p", package]
        args += ["--unit-graph", "-Z", "unstable-options"] + (["--locked"] if locked else [])
        self.units = json.loads(cargo(args, cwd))["units"]

    @staticmethod
    def label(unit):
        return unit["pkg_id"].rsplit("#", 1)[1]  # name@version

    @staticmethod
    def outside(unit):
        return unit["pkg_id"].startswith("registry+")

    @staticmethod
    def runtime(unit):
        return unit["platform"] == TARGET and unit["mode"] == "build"

    def every_package(self):
        return {self.label(u) for u in self.units if self.outside(u)}

    def runtime_packages(self, dropped=()):
        """Packages compiled into the program when our own crates stop using `dropped`."""
        seen, stack = set(), [i for i, u in enumerate(self.units) if self.runtime(u) and not self.outside(u)]
        while stack:
            i = stack.pop()
            if i in seen:
                continue
            seen.add(i)
            for dep in self.units[i]["dependencies"]:
                child = self.units[dep["index"]]
                skip = not self.outside(self.units[i]) and self.label(child).split("@")[0] in dropped
                if self.runtime(child) and not skip:
                    stack.append(dep["index"])
        return {self.label(self.units[i]) for i in seen if self.outside(self.units[i])}

    def direct(self):
        ours = [u for u in self.units if self.runtime(u) and not self.outside(u)]
        used = [self.units[d["index"]] for u in ours for d in u["dependencies"]]
        return {self.label(u).split("@")[0] for u in used if self.outside(u) and self.runtime(u)}


def tree_count(package):
    """The same count from `cargo tree`, a stable command with separate code."""
    out = cargo(["tree", "--locked", "--target", TARGET, "-p", package, "--prefix", "none",
                 "-e", "normal,no-proc-macro", "-f", "{p}"], ROOT)
    return len({line.removesuffix(" (*)") for line in out.splitlines() if line and "(/" not in line})


def measure(spec):
    plan = Plan(spec["package"], ROOT)
    runtime, direct = plan.runtime_packages(), plan.direct()
    if len(runtime) != tree_count(spec["package"]):
        raise SystemExit(f"{spec['package']}: the build plan and cargo tree disagree")
    costs = {}
    for name in direct:
        family = "sqlx" if name.startswith("sqlx") else name  # our wrapper splits it into parts
        members = {n for n in direct if n == name or (family == "sqlx" and n.startswith("sqlx"))}
        costs[family] = len(runtime - plan.runtime_packages(members))
    return {
        "runtime": sorted(runtime),
        "direct": sorted(direct),
        "build_only": sorted(plan.every_package() - runtime),
        "goes_away_if_we_stop_using": dict(sorted(costs.items(), key=lambda c: (-c[1], c[0]))),
    }


def floor(keep, tls):
    """An empty crate that uses only `keep`, at the versions in our lock file, with one TLS choice."""
    locked = {}
    for block in (ROOT / "Cargo.lock").read_text().split("[[package]]")[1:]:
        fields = dict(line.split(" = ", 1) for line in block.splitlines() if " = " in line)
        locked[fields["name"].strip('"')] = fields["version"].strip('"')
    lines = ['[package]', 'name = "floor"', 'version = "0.0.0"', 'edition = "2021"', '[workspace]', '[dependencies]']
    for name in keep:
        features = f', features = ["{tls}"]' if tls and name in ("twilight-gateway", "twilight-http") else ""
        lines.append(f'{name} = {{ version = "={locked[name]}", default-features = false{features} }}')
    with tempfile.TemporaryDirectory() as folder:
        crate = Path(folder)
        (crate / "src").mkdir()
        (crate / "src/lib.rs").touch()
        (crate / "Cargo.toml").write_text("\n".join(lines))
        (crate / "Cargo.lock").write_text((ROOT / "Cargo.lock").read_text())
        return sorted(Plan("floor", crate, locked=False).runtime_packages())


def npm_runtime():
    """Every package the Cloudflare Worker installs outside its dev tools."""
    packages = json.loads((ROOT / "wrangler/package-lock.json").read_text())["packages"]
    runtime = [path.split("node_modules/")[-1] + "@" + info["version"]
               for path, info in packages.items() if path and not info.get("dev")]
    return sorted(runtime), sorted(packages[""]["dependencies"])


def main():
    with concurrent.futures.ThreadPoolExecutor(8) as pool:
        measured = {name: pool.submit(measure, spec) for name, spec in BUILDS.items()}
        floors = {(name, tls): pool.submit(floor, spec["keep"], tls)
                  for name, spec in BUILDS.items() if spec["keep"] for tls in [None, *TLS_CHOICES]}
        measured = {k: f.result() for k, f in measured.items()}
        floors = {k: f.result() for k, f in floors.items()}

    print(f"{'build':<19}{'direct':>7}{'runtime':>9}{'allowed':>9}{'floor':>7}{'best cut':>10}{'build only':>12}")

    def report(name, direct, runtime, floor_packages, build_only):
        allowed = len(runtime) // 10  # a 90% cut leaves at most this many
        best = round(100 * (1 - len(floor_packages) / len(runtime)), 1)
        print(f"{name:<19}{len(direct):>7}{len(runtime):>9}{allowed:>9}{len(floor_packages):>7}{best:>9}%{len(build_only):>12}")
        return {
            "direct": len(direct), "runtime": len(runtime), "allowed_for_90_percent": allowed,
            "floor": len(floor_packages), "best_cut_percent": best, "build_only": len(build_only),
            "direct_packages": sorted(direct), "runtime_packages": sorted(runtime),
            "floor_packages": sorted(floor_packages), "build_only_packages": sorted(build_only),
        }

    result = {}
    for name, spec in BUILDS.items():
        found, native = measured[name], spec["native"]
        choices = {tls: floors[(name, tls)] + native for tls in TLS_CHOICES if spec["keep"]}
        least = min(choices.values(), key=len, default=[])
        result[name] = report(name, found["direct"] + native, found["runtime"] + native, least, found["build_only"])
        result[name]["goes_away_if_we_stop_using"] = found["goes_away_if_we_stop_using"]
        if choices:
            result[name]["floor_without_tls"] = len(floors[(name, None)] + native)
            result[name]["floor_by_tls_choice"] = {tls: len(packages) for tls, packages in choices.items()}

    packages, direct = npm_runtime()
    result["cloudflare worker"] = report("cloudflare worker", direct, packages, [], [])

    def union(field):
        return {package for build in result.values() for package in build[field]}

    runtime = union("runtime_packages")
    result["all builds"] = report("all builds", union("direct_packages"), runtime, union("floor_packages"),
                                  union("build_only_packages") - runtime)
    (HERE / "results.json").write_text(json.dumps(result, indent=1) + "\n")


if __name__ == "__main__":
    main()
