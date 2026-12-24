"""Build and stage the host-native PyO3 extension."""

from __future__ import annotations

import argparse
import hashlib
import os
import re
import runpy
import shutil
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]


def report_sites() -> dict[int, str]:
    """Read only explicit callback and order sites, without instrumenting source."""
    sites = {}
    for path in (
        "brokers/ctp/native/ctp.cpp",
        "account/broker/events.rs",
        "account/execution/commands.rs",
        "account/execution/driver.rs",
    ):
        source = ROOT / "axile" / path
        for number, line in enumerate(source.read_text(encoding="utf-8").splitlines(), 1):
            match = re.search(r"(?:trace_receive|trace::report|trace::record)\((\d+),", line)
            if path == "account/execution/commands.rs" and "trace::command_schema()" in line:
                # The typed submit event already carries its site in the schema.
                site = 110
            elif match and int(match[1]):
                site = int(match[1])
            else:
                continue
            if site in sites or not 5 <= site <= 0xFFFFFFFF:
                raise ValueError(f"Invalid or duplicate Trace site {site}")
            sites[site] = f"axile/{path}:{number}\t{line.strip()}"
    for base in ("account", "main/server"):
        for source in (ROOT / "axile" / base).rglob("*.rs"):
            text = source.read_text(encoding="utf-8")
            for match in re.finditer(r"trace::diagnostic\(\s*(\d+),", text):
                site = int(match[1])
                if site in sites:
                    raise ValueError(f"Duplicate Trace site {site}")
                line = text.count(chr(10), 0, match.start()) + 1
                sites[site] = f"{source.relative_to(ROOT)}:{line}\tdiagnostic"
    return sites


def save_local_map(library: Path, directory: Path) -> None:
    """Save the local settlement adapter's schema outside the installed plugin."""
    with library.open("rb") as stream:
        build = hashlib.file_digest(stream, "sha256").hexdigest()[:32]
    folder = directory / build
    folder.mkdir(parents=True, exist_ok=True)
    native = ROOT / "axile/brokers/local"
    source = (native / "trace.rs").read_text(encoding="utf-8")
    rows = []
    for site, function in ((121, "settlement"), (122, "position")):
        start = source.index(f"fn {function}(")
        start_fields = source.index("let fields", start)
        fields = source[start_fields : source.index("];", start_fields)]
        names = re.findall(r'\["(\w+)"\]|text\((key)\)', fields)
        label = ", ".join(name or key for name, key in names)
        rows.append(f"{build}/{site}\ttrace.rs:{source.count(chr(10), 0, start) + 1} {function}({label})\n")
    (folder / "map.tsv").write_text("".join(rows), encoding="utf-8")
    for path in native.glob("*.rs"):
        shutil.copyfile(path, folder / path.name)


def save_trace_map(extension: Path, target: Path, sources: list[Path]) -> None:
    """Keep the complete site map beside build artifacts, outside the wheel."""
    with extension.open("rb") as binary:
        build = hashlib.file_digest(binary, "sha256").hexdigest()
    sites = report_sites()
    for source in sources:
        for line in source.read_text(encoding="utf-8").splitlines():
            key, label = line.split("\t", 1)
            site = int(key)
            if not 5 <= site <= 0xFFFFFFFF or site in sites or not label:
                raise ValueError(f"Invalid or duplicate Trace site {key} in {source}")
            sites[site] = label
    data = "".join(f"{site}\t{sites[site]}\n" for site in sorted(sites)).encode()
    engine = (
        "account/execution/commands.rs",
        "account/broker/events.rs",
        "account/trace.rs",
        "account/trace_pool.rs",
        "account/execution/planning.rs",
        "account/execution/driver.rs",
        "account/quota/charge.rs",
        "account/execution/executor.rs",
        "shared/accounting/src/engine/mod.rs",
        "shared/accounting/src/decision.rs",
        "shared/accounting/src/control.rs",
        "shared/accounting/src/control/flow.rs",
        "shared/accounting/src/engine/flow.rs",
        "shared/accounting/src/engine/orders.rs",
        "shared/accounting/src/engine/progress.rs",
    )
    module = hashlib.sha256(b"".join((ROOT / "axile" / name).read_bytes() for name in engine)).hexdigest()[:32]
    data += f"{module}/110\t{sites[110].split(chr(9))[0]} (cmd.symbol, cmd.ticket, sub.intent, buy, market, quantity, price, offset)\n".encode()
    data += f"{module}/114\truntime diagnostic(message)\n".encode()
    data += f"{module}/115\torder(symbol, order_id, status, volume, price)\n".encode()
    data += f"{module}/116\ttrade(symbol, order_id, trade_id, volume, price)\n".encode()
    source = (ROOT / "axile/account/trace.rs").read_text(encoding="utf-8")
    for site, fields in re.findall(r"// (\d+) (\w+\(.*?\))", source):
        data += f"{module}/{site}\t{fields}\n".encode()
    path = target / "trace-maps" / build / "map.tsv"
    path.parent.mkdir(parents=True, exist_ok=True)
    try:
        with path.open("xb") as output:
            output.write(data)
    except FileExistsError:
        if path.read_bytes() != data:
            raise ValueError(f"Conflicting Trace map for {build}") from None
    for source in {label.split(":", 1)[0] for label in report_sites().values()} | {f"axile/{name}" for name in engine}:
        copy = path.parent / source
        copy.parent.mkdir(parents=True, exist_ok=True)
        shutil.copyfile(ROOT / source, copy)
    prepare = runpy.run_path(str(ROOT / "axile/trace.py"))["prepare"]
    for source in (ROOT / "axile").rglob("*.py"):
        if b"from axile.trace import trace" in source.read_bytes() and source.name != "trace.py":
            prepare(source, target / "trace-maps")
    print(f"Trace map: {path}")


def main() -> None:
    """Compile with the checked-in lockfile, then verify the extension."""
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--trace-map", type=Path, action="append", default=[], help="Build-time TSV map fragment")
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
        library = {"win32": "axile_trading.dll", "darwin": "libaxile_trading.dylib"}.get(
            sys.platform, "libaxile_trading.so"
        )
        staged = temporary_dir / ("_core.pyd" if os.name == "nt" else "_core.abi3.so")
        shutil.copy2(target_dir / profile / library, staged)
        verify(staged)
        save_trace_map(staged, target_dir, args.trace_map)
        local = target_dir / profile / library.replace("axile_trading", "axile_rebalance_signal")
        if local.is_file():
            save_local_map(local, target_dir / "trace-maps")
        staged.replace(native / staged.name)
        print(f"Staged native extension: {native / staged.name}")
    finally:
        shutil.rmtree(temporary_dir)


if __name__ == "__main__":
    main()
