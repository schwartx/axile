"""Build and stage the host-native PyO3 extension."""

from __future__ import annotations

import argparse
import os
import runpy
import shutil
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]


def main() -> None:
    """Compile with the checked-in lockfile, then verify the extension."""
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--debug", action="store_true", help="Build the debug profile instead of release")
    parser.add_argument("--no-build", action="store_true", help="Only stage the already built host extension")
    parser.add_argument(
        "--target-dir",
        type=Path,
        default=os.environ.get("CARGO_TARGET_DIR"),
        help="Cargo output directory (defaults to CARGO_TARGET_DIR or the crate target directory)",
    )
    parser.add_argument("--timeout", type=int, default=180, help="Cargo build time limit in seconds (default: 180)")
    args = parser.parse_args()
    if args.timeout <= 0:
        parser.error("--timeout must be positive")
    target_dir = args.target_dir or ROOT / "target"
    target_dir = target_dir.expanduser()
    if not target_dir.is_absolute():
        target_dir = ROOT / target_dir
    native = ROOT / "axile" / "shared" / "_native"
    native.mkdir(parents=True, exist_ok=True)
    verify = runpy.run_path(str(ROOT / "hatch_build.py"))["verify_native_extension"]
    profile = "debug" if args.debug else "release"
    temporary_dir = native / f".stage-{os.getpid()}"
    temporary_dir.mkdir()
    try:
        if not args.no_build:
            manifest = ROOT / "Cargo.toml"
            command = [
                "cargo",
                "build",
                "--locked",
                "--manifest-path",
                str(manifest),
                "--target-dir",
                str(target_dir),
                "--lib",
                "--features",
                "python",
            ]
            if not args.debug:
                command.append("--release")
            subprocess.run(command, check=True, cwd=ROOT, timeout=args.timeout)
            subprocess.run(
                [
                    "cargo",
                    "build",
                    "--locked",
                    "-p",
                    "axile-single-maker",
                    "-p",
                    "axile-twap",
                    "-p",
                    "axile-algorithm-python",
                    "--profile",
                    "plugin",
                    "--target-dir",
                    str(target_dir),
                ],
                check=True,
                cwd=ROOT,
                timeout=args.timeout,
            )
        library = {"win32": "axile_trading.dll", "darwin": "libaxile_trading.dylib"}.get(
            sys.platform, "libaxile_trading.so"
        )
        staged = temporary_dir / ("_core.pyd" if os.name == "nt" else "_core.abi3.so")
        shutil.copy2(target_dir / profile / library, staged)
        verify(staged)
        for folder, name, lib in (
            ("plugins", "single-maker", "single_maker"),
            ("plugins", "twap", "twap"),
            ("adapters", "python", "algorithm_python"),
        ):
            plugin = native / folder / name
            plugin.mkdir(parents=True, exist_ok=True)
            binary = library.replace("axile_trading", "axile_" + lib)
            for file in ("plugin.json", "params.schema.json"):
                shutil.copy2(ROOT / "plugins" / name / file, plugin / file)
            shutil.copy2(target_dir / "plugin" / binary, temporary_dir / binary)
            (temporary_dir / binary).replace(plugin / binary)
        staged.replace(native / staged.name)
        print(f"Staged native extension: {native / staged.name}")
    finally:
        shutil.rmtree(temporary_dir)


if __name__ == "__main__":
    main()
