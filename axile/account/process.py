"""账户子进程。启动前可校验一次算法参数，取得账户 ID 后进入常驻握手。"""

from __future__ import annotations

import json
import os
import sys
from pathlib import Path


def _settings():
    from axile.algorithms.config import validate_algorithms
    from axile.algorithms.core.context import _AlgorithmLoop
    from axile.brokers.local.quotes import custom_quote_payload
    from axile.shared.account_fields import DEFAULT_NOTIFICATION_HASH
    from axile.shared.config import settings
    from axile.shared.default_account_notification import DEFAULT_ACCOUNT_NOTIFICATION_CODE
    from axile.shared.notification_function import validate_notification_function
    from axile.shared.portfolio_runner import run_account_portfolio

    return {
        "default_notification": DEFAULT_ACCOUNT_NOTIFICATION_CODE,
        "notification_hash": DEFAULT_NOTIFICATION_HASH,
        "notify_timeout": settings.notify_timeout,
        "algorithm": _AlgorithmLoop,
        "portfolio": run_account_portfolio,
        "custom_quotes": custom_quote_payload,
        "validate_algorithms": validate_algorithms,
        "validate_notification": validate_notification_function,
    }


def main(clock_for=None):
    """将主管管道与 SDK 输出隔离，握手后由 Rust 管理账户。"""
    with os.fdopen(os.dup(1), "wb") as output:
        os.dup2(2, 1)
        from axile.algorithms.algorithm_loading import (
            load_configured_algorithm_directories,
            load_configured_algorithm_modules,
        )
        from axile.shared._native import _core

        load_configured_algorithm_directories()
        load_configured_algorithm_modules()
        if sys.argv[1:] == ["--prepare"]:
            from axile.algorithms.config import validate_algorithms
            from axile.shared.protocol.transport import encode

            try:
                reply = {"result": validate_algorithms(json.loads(sys.stdin.buffer.readline()))}
            except (ValueError, TypeError, KeyError) as exc:
                reply = {"status": 422, "detail": str(exc)}
            output.write(encode(reply) + b"\n")
            output.flush()
        line = sys.stdin.buffer.readline(4096)
        if not line:
            return
        hello = json.loads(line)
        from axile.algorithms.utils.clock import set_default_clock
        from axile.shared.core.db import database_path
        from axile.shared.core.log_config import setup_logging

        if str(Path(database_path()).resolve(strict=True)) != hello["database"]:
            raise RuntimeError("主进程和账户数据库不一致")
        setup_logging()
        account_id = hello["account_id"]
        clock = clock_for(account_id) if clock_for else _core.AccountClock()
        set_default_clock(clock)
        runtime = _core.AccountWorker.start(
            hello["database"],
            account_id,
            hello["token"],
            _settings(),
            clock,
            socket=hello.get("socket"),
            diagnostic=hello.get("diagnostic", False),
            parent=True,
        )
        if runtime is None:
            output.write(b"missing\n")
            return
        output.write(f"{runtime.port} {runtime.instance_id} {runtime.config_key}\n".encode())
    runtime.wait()


if __name__ == "__main__":
    main()
