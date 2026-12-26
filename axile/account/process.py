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
    from axile.notifications.default_account import DEFAULT_ACCOUNT_NOTIFICATION_CODE
    from axile.notifications.function import validate_notification_function
    from axile.portfolio.runner import run_account_portfolio
    from axile.shared.config import settings

    return {
        "default_notification": DEFAULT_ACCOUNT_NOTIFICATION_CODE,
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
        from axile.main.execution_trace import setup_trace

        prepare_only = sys.argv[1:] == ["--prepare"]
        if not prepare_only:
            setup_trace()

        from axile.algorithms.algorithm_loading import (
            load_configured_algorithm_directories,
            load_configured_algorithm_modules,
        )
        from axile.shared._native import _core

        load_configured_algorithm_directories()
        load_configured_algorithm_modules()
        if prepare_only:
            from axile.algorithms.config import validate_algorithms
            from axile.shared.function_contract import FunctionInputError

            try:
                reply = {"result": validate_algorithms(json.loads(sys.stdin.buffer.readline()))}
            except FunctionInputError as exc:
                reply = {"status": 422, "detail": exc.execution_error}
            except (ValueError, TypeError, KeyError):
                reply = {"status": 422, "detail": "请检查账户的算法配置"}
            output.write(json.dumps(reply, ensure_ascii=False, separators=(",", ":"), allow_nan=False).encode() + b"\n")
            output.flush()
        line = sys.stdin.buffer.readline(4096)
        if not line:
            return
        from axile.algorithms.utils.clock import set_default_clock
        from axile.shared.native_store import database_path

        def initialize(account_id):
            # 仅验证算法的进程收到正式账户握手后才需要 Ring。
            if prepare_only:
                setup_trace()
            clock = clock_for(account_id) if clock_for else _core.AccountClock()
            set_default_clock(clock)
            return _settings(), clock

        database = str(Path(database_path()).resolve(strict=True))
        runtime = _core.AccountWorker.handshake(line, database, initialize, output)
    if runtime is not None:
        runtime.wait()


if __name__ == "__main__":
    main()
