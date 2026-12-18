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
    target_dir = args.target_dir or ROOT / "rust" / "storage" / "target"
    target_dir = target_dir.expanduser()
    if not target_dir.is_absolute():
        target_dir = ROOT / target_dir
    native = ROOT / "axile" / "server" / "_native"
    native.mkdir(parents=True, exist_ok=True)
    verify = runpy.run_path(str(ROOT / "hatch_build.py"))["verify_native_extension"]
    profile = "debug" if args.debug else "release"
    temporary_dir = native / f".stage-{os.getpid()}"
    temporary_dir.mkdir()
    try:
        for crate, module in (("storage", "_core"), ("trading", "_trading")):
            # Trading 依赖 Storage 的 rlib。两个独立锁文件不能共用同名产物。
            output = target_dir / "trading" if crate == "trading" else target_dir
            if not args.no_build:
                manifest = ROOT / "rust" / crate / "Cargo.toml"
                command = [
                    "cargo",
                    "build",
                    "--locked",
                    "--manifest-path",
                    str(manifest),
                    "--target-dir",
                    str(output),
                ]
                if not args.debug:
                    command.append("--release")
                command.extend(["--lib", "--features", "python"])
                subprocess.run(command, check=True, cwd=ROOT, timeout=args.timeout)
            library = {"win32": f"axile_{crate}.dll", "darwin": f"libaxile_{crate}.dylib"}.get(
                sys.platform, f"libaxile_{crate}.so"
            )
            staged = temporary_dir / (module + (".pyd" if os.name == "nt" else ".abi3.so"))
            shutil.copy2(output / profile / library, staged)
            verify(staged)
        for staged in temporary_dir.iterdir():
            staged.replace(native / staged.name)
            print(f"Staged native extension: {native / staged.name}")
    finally:
        shutil.rmtree(temporary_dir)


if __name__ == "__main__":
    main()
