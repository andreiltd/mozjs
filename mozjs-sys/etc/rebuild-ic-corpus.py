#!/usr/bin/env python3

# This Source Code Form is subject to the terms of the Mozilla Public
# License, v. 2.0. If a copy of the MPL was not distributed with this
# file, You can obtain one at http://mozilla.org/MPL/2.0/.

"""
Rebuild the AOT IC corpus for the current mozjs checkout.

The JS shell is built from this repository via mozjs-sys Cargo features.
A full Firefox checkout is used only as the jit-test and jstests harness
provider.
"""

import argparse
import os
import shutil
import subprocess
import sys
from pathlib import Path

SCRIPT = Path(__file__).resolve()
REPO = SCRIPT.parents[2]
MOZJS = REPO / "mozjs-sys" / "mozjs"
ICS = MOZJS / "js" / "src" / "ics"
SHELL_GLOB = "debug/build/mozjs_sys-*/out/build/dist/bin/js"


def run(cmd, *, cwd=None, env=None):
    print("+ " + " ".join(str(c) for c in cmd), flush=True)
    subprocess.check_call([str(c) for c in cmd], cwd=cwd, env=env)


def build_shell(target_dir: Path, *, enforce: bool, jobs: str | None) -> Path:
    if target_dir.exists():
        shutil.rmtree(target_dir)

    features = [
        "libz-sys",
        "jit",
        "intl",
        "js-shell",
        "aot-ics",
        "aot-ics-force",
    ]

    if enforce:
        features.append("aot-ics-enforce")

    env = os.environ.copy()
    env["CARGO_TARGET_DIR"] = str(target_dir)
    env["MOZJS_FROM_SOURCE"] = "1"

    if jobs:
        env["CARGO_BUILD_JOBS"] = jobs

    run(
        [
            "cargo",
            "build",
            "-p",
            "mozjs_sys",
            "--no-default-features",
            "--features",
            ",".join(features),
        ],
        cwd=REPO,
        env=env,
    )
    return find_shell(target_dir)


def shell_for_phase(
    target_dir: Path, *, skip_build: bool, enforce: bool, jobs: str | None
) -> Path:
    if skip_build:
        return find_shell(target_dir)
    return build_shell(target_dir, enforce=enforce, jobs=jobs)


def find_shell(target_dir: Path) -> Path:
    shells = sorted(
        target_dir.glob(SHELL_GLOB),
        key=lambda path: path.stat().st_mtime,
        reverse=True,
    )
    if not shells:
        raise RuntimeError(f"JS shell not found under {target_dir}")
    return shells[0].resolve()


def backup_and_clear_corpus(backup_dir: Path):
    if backup_dir.exists():
        shutil.rmtree(backup_dir)
    backup_dir.mkdir(parents=True)
    for item in sorted(ICS.glob("IC-*")):
        shutil.move(str(item), backup_dir / item.name)


def restore_corpus(backup_dir: Path):
    for old in ICS.glob("IC-*"):
        old.unlink()
    if backup_dir.exists():
        for item in sorted(backup_dir.glob("IC-*")):
            shutil.move(str(item), ICS / item.name)


def generated_ics(corpus_dir: Path) -> list[Path]:
    return sorted(corpus_dir.glob("IC-*"))


def run_harnesses(
    scaffold: Path, shell: Path, output_dir: Path, *, tests: list[str], verbose: bool
):
    if output_dir.exists():
        shutil.rmtree(output_dir)

    output_dir.mkdir(parents=True, exist_ok=True)
    env = os.environ.copy()
    env["AOT_ICS_KEEP_GOING"] = "1"

    if "jit" in tests:
        cmd = [sys.executable, scaffold / "js" / "src" / "jit-test" / "jit_test.py"]
        if verbose:
            cmd.extend(["--format", "automation"])
        cmd.append(shell)
        run(cmd, cwd=output_dir, env=env)

    if "jstests" in tests:
        cmd = [sys.executable, scaffold / "js" / "src" / "tests" / "jstests.py"]
        if verbose:
            cmd.extend(["--format", "automation"])
        # jstests.py's shell-WPT path expects Firefox's mach/virtualenv Python
        # environment. Run WPT as a separate Starling phase.
        cmd.append("--wpt=disabled")
        # On some systems bare TZ=MST has offset 0 instead of UTC-7. This test
        # is environment-sensitive and unrelated to IC coverage.
        cmd.append("--exclude=non262/Date/parse-dashed-numeric-date.js")
        cmd.append(shell)
        run(cmd, cwd=output_dir, env=env)


def install_corpus(corpus_dir: Path):
    if not generated_ics(corpus_dir):
        raise RuntimeError(f"No IC-* files generated in {corpus_dir}")

    for script in ["remove-duplicates.py", "remove-platform-dependent-ics.py"]:
        run([sys.executable, ICS / script], cwd=corpus_dir)

    generated = generated_ics(corpus_dir)
    if not generated:
        raise RuntimeError(f"No IC-* files left after filtering in {corpus_dir}")

    for old in ICS.glob("IC-*"):
        old.unlink()
    for item in generated:
        shutil.copy2(item, ICS / item.name)

    print(f"Installed {len(generated)} IC corpus files into {ICS}")


def parse_args():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--jobs", help="num parallel jobs")
    parser.add_argument(
        "--scaffold-root",
        type=Path,
        required=True,
        help="Full Firefox checkout used for jit-test and jstests harnesses.",
    )
    parser.add_argument(
        "--work-dir",
        type=Path,
        default=REPO / "target" / "ic-corpus-work",
        help="Scratch directory for Cargo target dirs and generated corpus files.",
    )
    parser.add_argument(
        "--tests",
        choices=["all", "jit", "jstests"],
        default="all",
        help="Which harnesses to run for corpus collection/validation.",
    )
    parser.add_argument(
        "--skip-build",
        action="store_true",
        help="Reuse existing collection/validation shells in --work-dir.",
    )
    parser.add_argument(
        "--skip-validate",
        action="store_true",
        help="Only collect/install the corpus do not run validation tests.",
    )
    parser.add_argument(
        "--verbose",
        action="store_true",
        help="Show each JS shell command run by the test harnesses.",
    )
    return parser.parse_args()


def main():
    args = parse_args()
    tests = ["jit", "jstests"] if args.tests == "all" else [args.tests]
    scaffold = args.scaffold_root.resolve()
    collect_target = args.work_dir / "target-collect"
    validate_target = args.work_dir / "target-validate"
    corpus_dir = args.work_dir / "generated-ics"
    validation_dir = args.work_dir / "validation-output"
    backup_dir = args.work_dir / "previous-ics"

    backup_and_clear_corpus(backup_dir)
    try:
        collect_shell = shell_for_phase(
            collect_target, skip_build=args.skip_build, enforce=True, jobs=args.jobs
        )

        run_harnesses(
            scaffold, collect_shell, corpus_dir, tests=tests, verbose=args.verbose
        )
        install_corpus(corpus_dir)

        if not args.skip_validate:
            validate_shell = shell_for_phase(
                validate_target,
                skip_build=args.skip_build,
                enforce=False,
                jobs=args.jobs,
            )
            run_harnesses(
                scaffold,
                validate_shell,
                validation_dir,
                tests=tests,
                verbose=args.verbose,
            )
    except Exception:
        restore_corpus(backup_dir)
        raise


if __name__ == "__main__":
    main()
