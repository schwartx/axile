"""启动 Axile API 服务的 CLI 入口."""

import argparse
import asyncio
import ipaddress
import os
import signal
import sys
from collections.abc import Callable
from pathlib import Path

from axile.algorithms.algorithm_loading import ALGORITHM_DIRECTORIES_ENV, set_algorithm_directories
from axile.shared.config import settings
from axile.shared.core.log_config import shutdown_logging
from axile.shared.core.single_worker import MultiWorkerNotSupportedError, validate_workers_option

__all__ = ["build_arg_parser", "run_server", "main"]

# 仅允许绑定回环地址，防止服务对外网暴露（尤其禁止 0.0.0.0 / :: 等通配地址）。
_WILDCARD_HOSTS = frozenset({"", "0", "0.0.0.0", "::", "*"})
_LOOPBACK_ALIASES = frozenset({"localhost"})


def _validate_host(host: str) -> str:
    """
    校验监听地址，仅允许回环地址以避免对外暴露。

    Parameters
    ----------
    host : str
        计划绑定的监听地址。

    Returns
    -------
    str
        校验通过后的监听地址（原样返回）。

    Raises
    ------
    SystemExit
        当传入 ``0.0.0.0``、``::`` 等通配地址或任何非回环地址时直接退出进程。

    Notes
    -----
    Axile 实盘服务默认只服务本机前端与本地调用方，明确禁止绑定到对外网络接口，
    以降低未授权访问与实盘下单的风险。
    """
    candidate = host.strip()
    lowered = candidate.lower()

    if lowered in _LOOPBACK_ALIASES:
        return candidate

    if lowered in _WILDCARD_HOSTS:
        print(f"[ERROR] 禁止绑定通配地址 {host!r}：为避免对外暴露，仅允许回环地址（127.0.0.0/8、localhost、::1）。")
        sys.exit(1)

    try:
        parsed_ip = ipaddress.ip_address(lowered.strip("[]"))
    except ValueError:
        print(f"[ERROR] 非法监听地址 {host!r}：仅允许回环地址（127.0.0.0/8、localhost、::1）。")
        sys.exit(1)

    if not parsed_ip.is_loopback:
        print(f"[ERROR] 禁止绑定非回环地址 {host!r}：为避免对外暴露（如 0.0.0.0），仅允许回环地址。")
        sys.exit(1)

    return candidate


def build_arg_parser() -> argparse.ArgumentParser:
    """构建服务器启动命令的参数解析器."""
    parser = argparse.ArgumentParser(description="启动 Axile 主服务")
    parser.add_argument(
        "--host",
        type=str,
        default="127.0.0.1",
        help="将socket绑定到指定主机(默认: 127.0.0.1，仅允许回环地址)",
    )
    parser.add_argument(
        "--port",
        type=int,
        default=8000,
        help="将socket绑定到指定端口(默认:8000)",
    )
    parser.add_argument(
        "--algorithm-dir",
        type=str,
        default="user_algorithms",
        help="用户算法目录，默认: ./user_algorithms",
    )
    parser.add_argument(
        "--workers",
        type=int,
        default=None,
        help="工作进程数；当前仅支持 1，传入更大值会直接拒绝启动（实盘互斥与调度均为进程内状态）",
    )
    parser.add_argument("--reload", action="store_true", help="启用后端热重载（开发模式）")
    parser.add_argument(
        "--reload-dir",
        action="append",
        default=[],
        help="热重载监听目录，可多次传入；默认监听 axile 与用户算法目录",
    )
    return parser


def _get_reload_dirs(algorithm_dir: Path, reload_dirs: list[Path] | None) -> list[Path]:
    """
    生成开发模式热重载监听目录.

    Parameters
    ----------
    algorithm_dir : Path
        当前用户算法目录。
    reload_dirs : list[Path] | None
        CLI 显式传入的额外监听目录。

    Returns
    -------
    list[Path]
        去重后的监听目录列表，顺序稳定。
    """
    ordered: list[Path] = [Path(__file__).resolve().parents[1], algorithm_dir]
    if reload_dirs:
        ordered.extend(reload_dirs)

    result: list[Path] = []
    seen: set[str] = set()
    for directory in ordered:
        key = str(directory)
        if key in seen:
            continue
        seen.add(key)
        result.append(directory)
    return result


def run_server(
    *,
    host: str,
    port: int,
    algorithm_dir: Path = Path("user_algorithms"),
    workers: int | None = None,
    reload: bool = False,
    reload_dirs: list[Path] | None = None,
    migration_runner: Callable[[], None] | None = None,
) -> None:
    """验证启动选项，发行层可以注入双链数据库迁移。"""
    try:
        validate_workers_option(workers)
    except MultiWorkerNotSupportedError as exc:
        print(f"[ERROR] {exc}")
        sys.exit(1)
    host = _validate_host(host).lower().strip("[]")
    algorithms = list(
        dict.fromkeys(
            [algorithm_dir, *(Path(item).expanduser() for item in settings.algorithm_directories if item.strip())]
        )
    )
    if reload:
        from watchfiles import PythonFilter, run_process

        dirs = _get_reload_dirs(algorithm_dir, [*algorithms, *(reload_dirs or [])])
        run_process(
            *(d for d in dirs if d.is_dir()),
            target=_launch,
            args=(host, port, algorithms, migration_runner),
            watch_filter=PythonFilter(),
            sigint_timeout=15,
        )
    else:
        _launch(host, port, algorithms, migration_runner)


def _launch(host, port, algorithms, migration_runner):
    set_algorithm_directories(algorithms)
    os.environ[ALGORITHM_DIRECTORIES_ENV] = os.pathsep.join(map(str, algorithms))
    try:
        asyncio.run(_run(host, port, migration_runner))
    finally:
        shutdown_logging()


async def _run(host, port, migration_runner, *, headless=False):
    from axile.main.app import serve

    async with serve(host, port, migration_runner=migration_runner, headless=headless) as (server, running, address):
        loop = asyncio.get_running_loop()

        def stop(signum, frame):
            loop.call_soon_threadsafe(server.stop)

        signals = {sig: signal.signal(sig, stop) for sig in (signal.SIGINT, signal.SIGTERM)}
        try:
            if not headless:
                print(address, flush=True)
            await asyncio.shield(running)
        finally:
            for sig, handler in signals.items():
                signal.signal(sig, handler)


def main() -> None:
    """命令行入口：解析参数并启动服务器."""
    parser = build_arg_parser()
    args = parser.parse_args()
    run_server(
        host=args.host,
        port=args.port,
        algorithm_dir=Path(args.algorithm_dir),
        workers=args.workers,
        reload=args.reload,
        reload_dirs=[Path(directory) for directory in args.reload_dir],
    )


if __name__ == "__main__":
    main()
