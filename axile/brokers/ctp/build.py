"""从本机提供的上期技术 CTP SDK 构建交易和行情插件。"""

import argparse
import hashlib
import platform
import re
import shutil
import subprocess
import sys
from importlib.util import find_spec
from pathlib import Path

_API = ("thosttraderapi_se", "thostmduserapi_se")


def _framework(sdk: Path, output: Path, name: str) -> None:
    """按 SDK 的 Embed & Sign 要求生成本机架构的私有副本。"""
    item = name + ".framework"
    original = sdk / item
    dest = output / "Frameworks" / item
    version = dest / "Versions/A"
    version.mkdir(parents=True, exist_ok=True)
    shutil.copytree(original / "Resources", version / "Resources", dirs_exist_ok=True)
    subprocess.run(["lipo", "-thin", platform.machine(), original / name, "-output", version / name], check=True)
    for link, target in (
        ("Versions/Current", "A"),
        ("Resources", "Versions/Current/Resources"),
        (name, "Versions/Current/" + name),
    ):
        path = dest / link
        if not path.is_symlink():
            path.symlink_to(target)
    subprocess.run(["codesign", "--force", "--sign", "-", "--timestamp=none", dest], check=True)
    subprocess.run(["codesign", "--verify", "--strict", dest], check=True)


def build(sdk: Path, output: Path) -> Path:
    """构建到安装目录或指定的独立部署目录。"""
    base = Path(__file__).resolve().parent
    headers = find_spec("nlohmann_json")
    if not headers or not headers.origin:
        raise RuntimeError("请先安装 axile[ctp] 构建依赖")
    includes = [base.parent / "abi", Path(headers.origin).parent / "include"]
    source = base / "native/ctp.cpp"
    output.mkdir(parents=True, exist_ok=True)
    if sys.platform == "win32":
        target = output / "axile_ctp.dll"
        for name in _API:
            shutil.copy2(sdk / (name + ".dll"), output)
        subprocess.run(
            [
                "cl",
                "/std:c++17",
                "/EHsc",
                "/utf-8",
                "/LD",
                "/O2",
                "/DNOMINMAX",
                *[f"/I{path}" for path in [sdk, *includes]],
                source,
                *[sdk / (name + ".lib") for name in _API],
                "/link",
                f"/OUT:{target}",
            ],
            check=True,
            cwd=output,
        )
        shutil.copyfile(base / "broker.json", output / "broker.json")
        return target

    args = ["c++", "-std=c++17", "-O2", "-fvisibility=hidden", *[f"-I{path}" for path in includes], source]
    if sys.platform == "darwin":
        target = output / "libaxile_ctp.dylib"
        args.extend(["-dynamiclib", f"-F{sdk}", "-liconv", "-Wl,-rpath,@loader_path/Frameworks"])
        for name in _API:
            _framework(sdk, output, name)
            args.extend(["-framework", name])
    else:
        target = output / "libaxile_ctp.so"
        args.extend(["-shared", "-fPIC", f"-I{sdk}", f"-L{sdk}", "-Wl,-rpath,$ORIGIN"])
        for name in _API:
            shutil.copy2(sdk / (name + ".so"), output)
            args.append(f"-l:{name}.so")
    subprocess.run([*args, "-o", target], check=True)
    shutil.copyfile(base / "broker.json", output / "broker.json")
    return target


def save_trace_map(target: Path, directory: Path) -> None:
    """保存插件构建标识、静态字段映射和对应源码。"""
    with target.open("rb") as binary:
        build_id = hashlib.file_digest(binary, "sha256").hexdigest()[:32]
    folder = directory / build_id
    folder.mkdir(parents=True, exist_ok=True)
    native = Path(__file__).parent / "native"
    source = (native / "ctp.cpp").read_text(encoding="utf-8")
    rows = []
    for site, kind in (
        (101, "Order"),
        (102, "Trade"),
        (103, "Info"),
        (112, "CThostFtdcTradingAccountField"),
        (113, "CThostFtdcInvestorPositionField"),
    ):
        start = source.index(f"static void trace_fields(const {kind} &r)")
        fields = re.findall(r"r[.]\w+", source[start : source.index("emit((", start)])
        line = source.count("\n", 0, start) + 1
        rows.append(f"{build_id}/{site}\tctp.cpp:{line} {kind}({', '.join(fields)})\n")
    (folder / "map.tsv").write_text("".join(rows), encoding="utf-8")
    for path in native.glob("*.*pp"):
        shutil.copyfile(path, folder / path.name)


def main() -> None:
    """构建插件并输出动态库的绝对路径。"""
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("sdk", type=Path)
    parser.add_argument("--output", type=Path, default=Path.home() / ".axile/brokers/ctp")
    parser.add_argument("--trace-maps", type=Path, help="将离线源码映射留在构建机")
    args = parser.parse_args()
    target = build(args.sdk.resolve(), args.output.resolve())
    if args.trace_maps:
        save_trace_map(target, args.trace_maps)
    print(target)


if __name__ == "__main__":
    main()
