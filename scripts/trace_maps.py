"""为可编辑安装、正式发布或离线源码定位生成映射。"""

from __future__ import annotations

import argparse
import runpy
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]


def generate(
    output: Path,
    *,
    source: bool = False,
    identity: str | None = None,
    local: Path | None = None,
    artifacts: tuple[Path, ...] = (),
    only: set[str] | None = None,
) -> dict[str, str]:
    """根据发布产物或指定构建生成对应映射。"""
    code = ROOT / "axile"
    maps = runpy.run_path(str(code / "shared/trace_maps.py"))["Maps"](output, source=source, only=only)
    maps.native(code, inputs=ROOT / "core/trace-inputs.txt", prefix="axile/", identity=identity, artifacts=artifacts)
    if local or not identity:
        maps.native(code / "brokers/local", prefix="axile/brokers/local/", library=local)
    if not identity and source:
        # CTP is installed independently. Its builder ships its own production map.
        maps.native(code / "brokers/ctp", prefix="axile/brokers/ctp/")
    maps.python(code)
    return maps.files


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--source", action="store_true")
    parser.add_argument("--build", action="append")
    parser.add_argument("--artifact", action="append", type=Path, help="核验已编译的核心模块及验证程序")
    parser.add_argument("--local", type=Path)
    options = parser.parse_args()
    files = generate(
        options.output,
        source=options.source,
        only=set(options.build or []) or None,
        artifacts=tuple(options.artifact or ()),
        local=options.local,
    )
    if not files:
        parser.error("没有与指定构建匹配的源码")
    print(f"已生成 {len(files)} 份映射")
