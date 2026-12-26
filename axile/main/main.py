"""启动 Axile API 服务的 CLI 入口."""

import asyncio
import ipaddress
import os
import signal
from pathlib import Path


def _validate_host(host: str) -> str:
    """在启动重载进程和数据库迁移前拒绝非回环地址。"""
    host = host.strip().lower().strip("[]")
    if host == "localhost":
        return host
    try:
        if ipaddress.ip_address(host).is_loopback:
            return host
    except ValueError:
        pass
    raise SystemExit(f"仅允许监听回环地址（127.0.0.0/8、localhost、::1），收到 {host!r}")


def run_server(
    *,
    host: str,
    port: int,
    algorithm_dir: Path = Path("user_algorithms"),
    workers: int | None = None,
    reload: bool = False,
    reload_dirs: list[Path] | None = None,
    private_rules: dict | None = None,
) -> bool:
    """运行服务并返回向导保存配置后是否需要重新启动。"""
    from axile.shared.config import settings

    if workers not in (None, 1):
        raise SystemExit(f"仅支持单进程启动，请省略 --workers 或指定 --workers 1，收到 {workers}")
    host = _validate_host(host)
    algorithms = list(
        dict.fromkeys(
            [algorithm_dir, *(Path(item).expanduser() for item in settings.algorithm_directories if item.strip())]
        )
    )
    if reload:
        from watchfiles import PythonFilter, run_process

        dirs = dict.fromkeys([Path(__file__).resolve().parents[1], *algorithms, *(reload_dirs or [])])
        run_process(
            *(d for d in dirs if d.is_dir()),
            target=_launch,
            args=(host, port, algorithms, private_rules),
            watch_filter=PythonFilter(),
            sigint_timeout=15,
        )
        return False
    return _launch(host, port, algorithms, private_rules)


def _launch(host, port, algorithms, private_rules):
    from axile.algorithms.algorithm_loading import ALGORITHM_DIRECTORIES_ENV, set_algorithm_directories

    set_algorithm_directories(algorithms)
    os.environ[ALGORITHM_DIRECTORIES_ENV] = os.pathsep.join(map(str, algorithms))
    return asyncio.run(_run(host, port, private_rules))


async def _run(host, port, private_rules, *, headless=False):
    from axile.main.app import serve

    async with serve(host, port, private_rules=private_rules, headless=headless) as (server, running, address):
        loop = asyncio.get_running_loop()
        interrupted = False

        def stop(signum, frame):
            nonlocal interrupted
            interrupted = True
            loop.call_soon_threadsafe(server.stop)

        signals = {sig: signal.signal(sig, stop) for sig in (signal.SIGINT, signal.SIGTERM)}
        try:
            if not headless:
                print(address, flush=True)
            await asyncio.shield(running)
            return not interrupted
        finally:
            for sig, handler in signals.items():
                signal.signal(sig, handler)


if __name__ == "__main__":
    from axile.cli.main import main

    main()
