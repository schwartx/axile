"""离线对照：从相同脚本分别用基线与新版本的 PYTHONPATH 运行，不加载交易插件。"""

import gc
import hashlib
import json
import statistics
import time
from types import SimpleNamespace

from loguru import logger

from axile.common.serialization import copy_data, to_payload
from axile.executor.algorithms.utils.order_tracker import OrderTracker
from axile.executor.constants.order_status import OrderStatus
from axile.executor.models.unified_account_assets import Position, PositionDirection, UnifiedAccountAssets
from axile.executor.models.unified_order import TradeRecord
from tests.trading.test_base_executor_symbol_dispatch import _price
from tests.trading.test_execution_phase_settlement import SELL, assets, engine, inputs, sell_order


def measure(name, n, call, loops=1):
    """预热后计时，保留输出摘要和原始样本，耗时单位 ms。"""
    rows = call()
    payload = json.dumps(to_payload(rows, mode="json"), sort_keys=True, allow_nan=False)
    digest = hashlib.sha256(payload.encode()).hexdigest()
    samples = []
    for _ in range(7):
        gc.collect()
        start = time.perf_counter_ns()
        for _ in range(loops):
            call()
        samples.append((time.perf_counter_ns() - start) / loops / 1e6)
    print(
        json.dumps(dict(case=name, n=n, sha256=digest, median_ms=statistics.median(samples), samples_ms=samples)),
        flush=True,
    )


def planning(n):
    """普通规划使用每品种一仓；净仓单项额外覆盖双向、重复仓和空品种。"""
    keys = [f"S{i:05}" for i in range(n)]
    rows = [
        Position(symbol=s, volume=1, available_volume=1, market_value=100, direction=PositionDirection.LONG)
        for s in keys
    ]
    snapshot = UnifiedAccountAssets(total_asset=n * 100, market_value=n * 100, available_cash=0, positions=rows)
    quotes = {s: _price(s) for s in keys}
    e = engine([])
    req = inputs(e)
    req.curr_target = {s: 1 / n for s in keys}
    e._owner.get_market_data = lambda syms: {s: quotes[s] for s in syms}

    def stage():
        r = e._build_symbol_algorithm_plans(req, snapshot)
        assert len(r.plans) == n and not r.planning_failures
        return [
            (p.symbol, p.current_volume, p.final_target_volume, p.algorithm_name, p.trade_rule, p.sizing)
            for p in r.plans
        ]

    batch = [copy_data(p, update={"direction": PositionDirection.SHORT}) if i % 2 else p for i, p in enumerate(rows)]
    both = copy_data(snapshot, update={"positions": batch + rows[::10]})
    targets = keys + ["absent"]
    refs = tuple(keys)

    def net():
        if not hasattr(e, "_planning_volumes"):
            return [e._owner.get_current_volume(s, both) for s in targets]
        read = e._planning_volumes(both)
        return [read(s) for s in targets]

    def partition():
        return list(e._planning_market_data(keys, refs))

    loops = 100 if n == 30 else 5 if n == 300 else 1
    measure("partition", n, partition, loops)
    measure("net", n, net, loops)
    measure("stage", n, stage, 10 if n == 30 else 1)


def closed(n):
    """512 条终态、1 条活动委托；全休市规划必须仍带走活动单。"""
    e = engine([])
    history = [copy_data(sell_order(0, OrderStatus.CANCELED), update={"order_id": f"done{i}"}) for i in range(512)]
    history.append(copy_data(sell_order(0, OrderStatus.SUBMITTED), update={"order_id": "active", "symbol": "X1"}))
    e._owner.account_orders.replace(history, 0)
    req, snapshot = inputs(e), assets()
    symbols = [f"X{i}" for i in range(n)]

    def call():
        r = e._build_symbol_algorithm_plans_for_symbols(
            standard_input=req,
            account_assets=snapshot,
            symbols=symbols,
            effective_curr_target={},
            closed_symbols=set(symbols),
        )
        return [
            (p.symbol, p.status, p.error, p.reason_code, p.target_volume, [o.order_id for o in p.orders])
            for p in r.planning_failures
        ]

    measure("closed512", n, call)


def callbacks(n, direct):
    """从已完成订单开始，计入首次构建别名索引的成本；成交时间固定便于跨进程比对。"""
    owner = SimpleNamespace(symbol=SELL, logger=logger)
    orders = {
        f"local{i}": copy_data(
            sell_order(400, OrderStatus.FILLED),
            update={"order_id": f"local{i}", "extra": {"exchange_order_id": f"exch{i}"}},
        )
        for i in range(n)
    }
    batch = [
        TradeRecord.create(
            trade_id=f"t{i}",
            symbol=SELL,
            order_id=f"local{i}" if direct else f"exch{i}",
            trade_price=100,
            trade_volume=400,
            trade_time="2026-09-09T09:01:01",
        )
        for i in range(n)
    ]

    def call():
        tracker = OrderTracker(owner)
        tracker.completed_orders = orders.copy()
        for trade in batch:
            tracker.on_trade_record(trade)
        assert len(tracker.order_trades) == n
        return tracker.order_trades

    measure("direct" if direct else "alias", n, call)


if __name__ == "__main__":
    for size in (30, 300, 3000):
        planning(size)
    closed(300)
    callbacks(1500, True)
    callbacks(3000, False)
