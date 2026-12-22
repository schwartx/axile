"""账户子进程。启动前可校验一次草稿，取得账户 ID 后进入常驻握手。"""

from __future__ import annotations

import argparse
import json
import os
import sys
from pathlib import Path


def _settings():
    from axile.brokers import list_brokers
    from axile.brokers.rebalance_signal import SIGNAL_BROKER
    from axile.brokers.registry import market_schedules
    from axile.shared.account_fields import public_fields
    from axile.shared.config import settings
    from axile.shared.protocol.transport import encode
    from axile.shared.serialization import to_payload

    brokers = {}
    for plugin in list_brokers():
        descriptor = plugin.descriptor
        brokers[descriptor.broker_type] = {
            "valuation": descriptor.valuation,
            "instrument_kind": plugin.instrument_kind,
            "signal": descriptor.broker_type == SIGNAL_BROKER,
            "trading_day_source": plugin.trading_day_source,
            "settlement_queries": plugin.settlement_queries,
            "check_orders": plugin.check_orders,
            "max_parallel_symbols": plugin.max_parallel_symbols,
            "manual_quantities": plugin.manual_quantities,
            "currency": descriptor.currency,
            "units": to_payload(descriptor.units, mode="json"),
            "defaults": to_payload(descriptor.defaults, mode="json"),
            "history_trades": plugin.history_trades is not None,
            "cash_flow_sync": descriptor.cash_flow_sync,
        }
    return encode(
        {
            "brokers": brokers,
            "markets": market_schedules(),
            "public_fields": public_fields(),
            "notify_timeout": settings.system_execution_notification_mode != "default"
            or bool(settings.exe_err_feishu_key),
        }
    )


def start(account_id, handshake, *, clock=None, parent=False):
    """加载插件后将账户生命周期交给原生运行时。"""
    from axile.algorithms.utils.clock import set_default_clock
    from axile.shared._native import _core

    clock = clock or _core.AccountClock()
    set_default_clock(clock)
    return _core.AccountRuntime.start(
        handshake["database"],
        account_id,
        handshake["token"],
        _settings(),
        clock,
        socket=handshake.get("socket"),
        diagnostic=bool(handshake.get("diagnostic")),
        parent=parent,
    )


def main():
    """隔离启动通道和所有 SDK 标准输出。"""
    parser = argparse.ArgumentParser()
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument("--account-id", type=int)
    mode.add_argument("--prepare", action="store_true")
    args = parser.parse_args()
    with os.fdopen(os.dup(1), "w", encoding="ascii") as output:
        os.dup2(2, 1)
        if args.prepare:
            from axile.account.queries import query

            output.buffer.write(query(sys.stdin.buffer.readline(), standalone=True) + b"\n")
            output.flush()
            line = sys.stdin.buffer.readline(4096)
            if not line:
                return
            handshake = json.loads(line)
        else:
            handshake = json.loads(sys.stdin.buffer.readline(4096))
        from axile.shared.core.db import database_path
        from axile.shared.core.log_config import setup_logging

        database = Path(database_path()).resolve(strict=True)
        if str(database) != handshake["database"]:
            raise RuntimeError("主进程和账户数据库不一致")
        setup_logging()
        if not args.prepare:
            from axile.account.queries import load_algorithms

            load_algorithms()
        runtime = start(handshake["account_id"] if args.prepare else args.account_id, handshake, parent=True)
        if runtime is None:
            output.write("missing\n")
            return
        output.write(f"{runtime.port} {runtime.instance_id} {runtime.config_key}\n")
        output.close()
        try:
            runtime.wait()
        finally:
            from axile.shared.market_data import close_market_data

            close_market_data()


if __name__ == "__main__":
    main()
