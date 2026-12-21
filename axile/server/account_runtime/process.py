"""账户子进程。标准输入只用于一次启动凭证和父进程 EOF，不承载业务请求。"""

from __future__ import annotations

import argparse
import json
import os
import sys
from contextlib import contextmanager
from pathlib import Path


@contextmanager
def _exclusive(database, account_id):
    # 文件名固定，锁随进程退出由内核释放。不可在释放后删除文件，否则会出现两把锁。
    path = database.with_name(f".{database.name}.account-{account_id}.lock")
    with path.open("a+b") as handle:
        if os.name == "nt":
            import msvcrt

            handle.seek(0)
            msvcrt.locking(handle.fileno(), msvcrt.LK_NBLCK, 1)
        else:
            import fcntl

            fcntl.flock(handle, fcntl.LOCK_EX | fcntl.LOCK_NB)
        yield


def _settings():
    from shinny_calendar import CalendarUtility

    from axile.brokers import list_brokers
    from axile.common.config import settings
    from axile.common.serialization import to_payload
    from axile.server.account_config import public_fields
    from axile.server.account_runtime.transport import encode

    brokers = {}
    markets = {}
    for plugin in list_brokers():
        descriptor = plugin.descriptor
        schedule = descriptor.schedule
        calendar = descriptor.calendar
        brokers[descriptor.broker_type] = {
            "windows": [[window.start, window.end] for window in schedule.windows],
            "calendar": calendar.calendar_id if calendar else None,
            "label": calendar.label if calendar else None,
            "night": schedule.kind == "cn_futures" and schedule.night is not None,
            "currency": descriptor.currency,
            "units": to_payload(descriptor.units, mode="json"),
            "defaults": to_payload(descriptor.defaults, mode="json"),
            "history_trades": plugin.history_trades is not None,
            "cash_flow_sync": descriptor.cash_flow_sync,
        }
        if descriptor.market and descriptor.portfolio:
            markets.setdefault(descriptor.portfolio.market_label, descriptor.broker_type)
    return encode({
        "brokers": brokers,
        "markets": markets,
        "holidays": sorted(day.isoformat() for day in CalendarUtility().holidays),
        "public_fields": public_fields(),
        "notify_timeout": settings.system_execution_notification_mode != "default" or bool(settings.exe_err_feishu_key),
    })


def start(account_id, handshake, *, clock=None, parent=False):
    """加载插件后将账户生命周期交给原生运行时。"""
    from axile.executor.algorithms.utils.clock import set_default_clock
    from axile.server._native import _core
    from axile.server.account_runtime.sdk import BrokerSDK

    clock = clock or _core.AccountClock()
    set_default_clock(clock)
    return _core.AccountRuntime.start(
        handshake["database"],
        account_id,
        handshake["token"],
        BrokerSDK(),
        _settings(),
        clock,
        socket=handshake.get("socket"),
        diagnostic=bool(handshake.get("diagnostic")),
        parent=parent,
    )


def main():
    """隔离启动通道和所有 SDK 标准输出。"""
    parser = argparse.ArgumentParser()
    parser.add_argument("--account-id", type=int, required=True)
    args = parser.parse_args()
    with os.fdopen(os.dup(1), "w", encoding="ascii") as output:
        os.dup2(2, 1)
        handshake = json.loads(sys.stdin.buffer.readline(4096))
        from axile.server.algorithm_loading import (
            load_configured_algorithm_directories,
            load_configured_algorithm_modules,
        )
        from axile.server.core.db import database_path
        from axile.server.core.log_config import setup_logging

        database = Path(database_path()).resolve(strict=True)
        if str(database) != handshake["database"]:
            raise RuntimeError("主进程和账户数据库不一致")
        with _exclusive(database, args.account_id):
            setup_logging()
            load_configured_algorithm_directories()
            load_configured_algorithm_modules()
            runtime = start(args.account_id, handshake, parent=True)
            if runtime is None:
                output.write("missing\n")
                return
            output.write(f"{runtime.port} {runtime.instance_id} {runtime.config_key}\n")
            output.close()
            runtime.wait()


if __name__ == "__main__":
    main()
