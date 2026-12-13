"""Discover classified WASM tests and run every candidate gate on one artifact."""
from __future__ import annotations

import argparse
from concurrent.futures import ThreadPoolExecutor, as_completed
import json
import os
from pathlib import Path, PurePosixPath
import subprocess
import sys


ROOT = Path(__file__).resolve().parents[1]
MANIFEST = "tests/wasm_test_suite.json"
CATEGORIES = {"candidate", "historical", "support"}
HEAVY_GATES = (
    "tests/r53_c01_history_budget.mjs",
    "tests/aggregate_wasm_parity.mjs",
    "tests/r55_c13_nested_fields.mjs",
    "tests/r54_c01_leap_seconds.mjs",
)


def unique_fields(pairs: list[tuple[str, object]]) -> dict[str, object]:
    fields: dict[str, object] = {}
    for name, value in pairs:
        if name in fields:
            raise ValueError(f"duplicate manifest category: {name}")
        fields[name] = value
    return fields


def classify(manifest: object, actual: set[str]) -> dict[str, list[str]]:
    if not isinstance(manifest, dict) or set(manifest) != CATEGORIES:
        raise ValueError("manifest must classify candidate, historical, and support scripts")
    classified: set[str] = set()
    for category, paths in manifest.items():
        if not isinstance(paths, list) or not paths:
            raise ValueError(f"{category} must be a nonempty list")
        for path in paths:
            if not isinstance(path, str):
                raise ValueError("script paths must be strings")
            relative = PurePosixPath(path)
            if (not relative.parts or relative.is_absolute() or ".." in relative.parts
                    or relative.parts[0] != "tests" or relative.suffix != ".mjs"
                    or relative.as_posix() != path):
                raise ValueError(f"invalid test script path: {path}")
            if path in classified:
                raise ValueError(f"script classified more than once: {path}")
            classified.add(path)
    missing = classified - actual
    unclassified = actual - classified
    if missing or unclassified:
        raise ValueError(f"missing scripts: {sorted(missing)}; unclassified scripts: {sorted(unclassified)}")
    return manifest


def discover(root: Path) -> dict[str, list[str]]:
    manifest = json.loads((root / MANIFEST).read_text(encoding="utf-8"), object_pairs_hook=unique_fields)
    actual = {path.relative_to(root).as_posix() for path in (root / "tests").rglob("*.mjs")}
    return classify(manifest, actual)


def prepare_native_oracle(root: Path, env: dict[str, str]) -> dict[str, str]:
    if env.get("POMODOROUGH_NATIVE_ORACLE") or not (root / "Cargo.toml").is_file():
        return env
    subprocess.run(
        ["rustup", "run", "1.97.1", "cargo", "build", "--quiet", "--locked",
         "--example", "artifact_parity_oracle"],
        cwd=root,
        env=env,
        stdin=subprocess.DEVNULL,
        check=True,
    )
    target_dir = Path(env["CARGO_TARGET_DIR"]) if env.get("CARGO_TARGET_DIR") else root / "target"
    suffix = ".exe" if os.name == "nt" else ""
    oracle = target_dir / "debug" / "examples" / f"artifact_parity_oracle{suffix}"
    return {**env, "POMODOROUGH_NATIVE_ORACLE": str(oracle)}


def worker_count(script_count: int) -> int:
    raw = os.environ.get("POMODOROUGH_WASM_JOBS")
    if raw:
        return max(1, min(script_count, int(raw)))
    return max(1, min(script_count, os.cpu_count() or 4))


def run_one_gate(root: Path, script: str, artifact: Path, env: dict[str, str]) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        ["node", script, str(artifact)],
        cwd=root,
        env=env,
        stdin=subprocess.DEVNULL,
        capture_output=True,
        text=True,
    )


def schedule_gates(scripts: list[str]) -> list[str]:
    priority = {path: index for index, path in enumerate(HEAVY_GATES)}
    return sorted(scripts, key=lambda path: priority.get(path, len(priority)))


def run_candidate(root: Path, suite: dict[str, list[str]], artifact: Path) -> None:
    artifact = artifact.resolve(strict=True)
    if not artifact.is_file():
        raise ValueError(f"candidate artifact is not a file: {artifact}")
    env = prepare_native_oracle(root, dict(os.environ))
    scripts = suite["candidate"]
    jobs = worker_count(len(scripts))
    if jobs == 1:
        for script in scripts:
            print(f"Candidate WASM gate: {script}", flush=True)
            subprocess.run(["node", script, str(artifact)], cwd=root, env=env, stdin=subprocess.DEVNULL, check=True)
        return
    with ThreadPoolExecutor(max_workers=jobs) as executor:
        futures = {
            executor.submit(run_one_gate, root, script, artifact, env): script
            for script in schedule_gates(scripts)
        }
        for future in as_completed(futures):
            script = futures[future]
            result = future.result()
            print(f"Candidate WASM gate: {script}", flush=True)
            if result.stdout:
                sys.stdout.write(result.stdout)
                sys.stdout.flush()
            if result.stderr:
                sys.stderr.write(result.stderr)
                sys.stderr.flush()
            if result.returncode != 0:
                executor.shutdown(wait=True, cancel_futures=True)
                raise subprocess.CalledProcessError(result.returncode, ["node", script, str(artifact)])


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("artifact", nargs="?", type=Path, help="exact canonical candidate WASM")
    parser.add_argument("--list", action="store_true", help="validate and print every script classification")
    arguments = parser.parse_args()
    if arguments.list == (arguments.artifact is not None):
        parser.error("provide either an artifact or --list")
    try:
        suite = discover(ROOT)
        if arguments.list:
            print(json.dumps(suite, indent=2))
        else:
            run_candidate(ROOT, suite, arguments.artifact)
    except (OSError, ValueError) as error:
        print(f"WASM test discovery failed: {error}", file=sys.stderr)
        return 1
    except subprocess.CalledProcessError as error:
        print(f"Candidate WASM gate failed: {error.cmd[1]}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
