"""配置账户 Trace 目录与独立补采入口。"""

from __future__ import annotations

import argparse
import os
import sys
from pathlib import Path

from axile.shared._native import _core


def trace_root() -> Path:
    """每个业务数据库使用独立的 Trace 目录。"""
    from axile.shared.config import CONFIG_TOML_PATH, is_configured
    from axile.shared.native_store import database_path

    if "AXILE_TRACE_DIR" in os.environ:
        return Path(os.environ["AXILE_TRACE_DIR"])
    owner = Path(database_path()).resolve() if is_configured() else CONFIG_TOML_PATH
    return owner.with_name(owner.name + ".trace")


def _root() -> Path:
    root = trace_root()
    if not root.is_absolute():
        raise ValueError("Trace 目录必须是绝对路径")
    root.mkdir(mode=0o700, parents=True, exist_ok=True)
    if root.is_symlink() or not root.is_dir() or (os.name == "posix" and root.stat().st_mode & 0o077):
        raise ValueError("Trace 目录必须是私有绝对目录")
    return root


def _directory() -> str:
    # Empty propagates an explicit failure/disable to all child processes.
    # Removing the variable would silently re-enable the default directory.
    if os.environ.get("AXILE_TRACE_DIR") == "":
        return ""
    try:
        return str(_root())
    except (OSError, ValueError, RuntimeError):
        print("无法初始化 Trace 目录", file=sys.stderr)
        return ""


def setup_trace() -> None:
    """目录校验通过后异步预热。初始向导使用配置文件旁的独立目录。"""
    directory = _directory()
    os.environ["AXILE_TRACE_DIR"] = directory
    if directory:
        _core.trace_warmup()


def trace_environment() -> dict[str, str]:
    """仅给账户子进程传递已核实的 Trace 目录或禁用状态。"""
    return {**os.environ, "AXILE_TRACE_DIR": _directory()}


def collect(pid: int | None = None) -> None:
    """从已提交位置增量采集，指定 PID 时仅采集该账户实例的流。"""
    _core.trace_collect(_root(), pid)


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("--once", action="store_true")
    parser.parse_args()
    collect()
