"""配置账户 Trace 目录与独立补采入口。"""

from __future__ import annotations

import argparse
import os
import sys
from pathlib import Path

from axile.shared._native import _core


def trace_root() -> Path:
    """每个业务数据库使用独立的 Trace 目录。"""
    from axile.shared.native_store import database_path

    if directory := os.environ.get("AXILE_TRACE_DIR"):
        return Path(directory)
    database = Path(database_path()).resolve()
    return database.with_name(database.name + ".trace")


def _root() -> Path:
    root = trace_root()
    if not root.is_absolute():
        raise ValueError("Trace 目录必须是绝对路径")
    root.mkdir(mode=0o700, parents=True, exist_ok=True)
    if root.is_symlink() or not root.is_dir() or (os.name == "posix" and root.stat().st_mode & 0o077):
        raise ValueError("Trace 目录必须是私有绝对目录")
    return root


def setup_trace() -> None:
    """目录校验通过后，异步预热当前进程的 Ring，不等待文件创建。"""
    from axile.shared.config import is_configured

    if is_configured() or os.environ.get("AXILE_TRACE_DIR"):
        try:
            os.environ["AXILE_TRACE_DIR"] = str(_root())
            _core.trace_warmup()
        except (OSError, ValueError):
            print("无法初始化 Trace 目录", file=sys.stderr)
            os.environ.pop("AXILE_TRACE_DIR", None)


def trace_environment() -> dict[str, str]:
    """仅给账户子进程传递 Rust Trace 的内部目录。"""
    env = os.environ.copy()
    try:
        env["AXILE_TRACE_DIR"] = str(_root())
    except (OSError, ValueError):
        print("无法初始化 Trace 目录", file=sys.stderr)
        env.pop("AXILE_TRACE_DIR", None)
    return env


def collect(pid: int | None = None) -> None:
    """从已提交位置增量采集，指定 PID 时仅采集该账户实例的流。"""
    _core.trace_collect(_root(), pid)


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("--once", action="store_true")
    parser.parse_args()
    collect()
