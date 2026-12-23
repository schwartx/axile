"""复用已有账户查询统一阶段与收尾结果，保持各渠道正常调度路径。"""

from functools import partial
from threading import Event
from unittest.mock import Mock

import pytest

from axile.common.serialization import copy_data
from axile.common.trade_channel import TradeChannel
from axile.executor.algorithms.core import base
from axile.executor.algorithms.utils.outcome import (
    summarize_outcome,
)
from axile.executor.constants.order_status import OrderStatus
from axile.executor.execution_engine import ExecutionEngine
from axile.executor.models.execution_result import AlgorithmResult, ExecutionStatus
from axile.executor.models.unified_account_assets import PositionDirection
from axile.executor.models.unified_input import UnifiedStandardInput
from axile.executor.models.unified_order import (
    OrderDirection,
    OrderType,
    UnifiedOrder,
)
from tests.trading.test_base_executor_symbol_dispatch import (
    _assets,
    _price,
    _TestExecutor,
)

SELL = "rb2610"
BUY = "ag2612"


def assets(sell=500):
    return _assets(total_asset=280000, positions=[(SELL, sell, PositionDirection.LONG)])


def sell_order(filled=0, status=OrderStatus.PENDING):
    return UnifiedOrder(
        order_id=SELL,
        symbol=SELL,
        direction=OrderDirection.SELL,
        order_type=OrderType.LIMIT,
        price=100,
        volume=400,
        filled_volume=filled,
        status=status,
    )


def engine(snapshots):
    # 验证通用编排契约；各渠道均使用同一个离线替身，不连接柜台。
    owner = _TestExecutor(account_assets_snapshots=snapshots)
    owner.channel_type = TradeChannel("gm")
    owner._normalize_symbol = lambda symbol: symbol
    owner.reconcile_terminal_order = lambda *_: pytest.fail("不应新增订单补查")
    runtime = Mock(memory={})
    runtime.elapsed_seconds.return_value = 1
    runtime.deadline_remaining_seconds.return_value = None
    return ExecutionEngine(owner, runtime)


def inputs(e, buy=True):
    targets = {SELL: 500 / 2800}
    if buy:
        targets[BUY] = 0.5
    return UnifiedStandardInput(channel_type="ctp", account_config=e._owner.account_config, curr_target=targets)


@pytest.mark.parametrize("fault", ["rejected", "stale", "checkpoint", "query"])
def test_unsettled_reduction_blocks_opening(monkeypatch, fault):
    before = assets(sell=900)
    after = before if fault == "stale" else assets()
    e = engine([before, before, after])
    e._runtime.deadline_remaining_seconds.return_value = 0.25
    e._runtime.emit_audit_artifact.return_value = fault != "checkpoint"
    if fault == "query":
        e._owner.get_account_assets = Mock(side_effect=[before, before, RuntimeError("query failed")])
    order = sell_order(400, OrderStatus.FILLED)
    error = "撤单失败" if fault == "rejected" else None
    reduction = AlgorithmResult(
        **summarize_outcome(900, 900, 500, [order], [], explicit_error=error),
        symbol=SELL,
        algorithm="TEST",
        target_volume=500,
        orders=[order],
    )
    dispatch = []
    monkeypatch.setattr(e, "_run_prepared_symbol_algorithms", lambda tasks: dispatch.append(tasks) or [reduction])
    output = e.run(inputs(e))
    assert len(dispatch) == 1
    assert output.symbol_results[SELL].orders[0].filled_volume == 400
    assert output.symbol_results[BUY].status == ExecutionStatus.BLOCKED


def test_reverse_closes_before_replanning_with_new_equity(monkeypatch):
    held = _assets(positions=[(SELL, 5, PositionDirection.LONG)])
    flat = _assets(total_asset=2000)
    short = _assets(total_asset=2000, positions=[(SELL, 6, PositionDirection.SHORT)])
    e = engine([held, held, flat, short])
    close = AlgorithmResult(symbol=SELL, algorithm="TEST", orders=[], account_assets=flat, target_volume=0)
    reopen = AlgorithmResult(symbol=SELL, algorithm="TEST", orders=[], account_assets=short, target_volume=-6)
    dispatch = Mock(side_effect=[[close], [reopen]])
    monkeypatch.setattr(e, "_run_prepared_symbol_algorithms", dispatch)
    request = UnifiedStandardInput(channel_type="ctp", account_config=e._owner.account_config, curr_target={SELL: -0.3})
    output = e.run(request)
    first, second = dispatch.call_args_list
    assert first.args[0][0].algorithm_input.target_volume == 0
    assert second.args[0][0].algorithm_input.target_volume == -6
    assert output.symbol_results[SELL].success


def _resting_quote(submitted, session, _):
    session.place_order(OrderDirection.SELL, OrderType.LIMIT, 400, 100, market_data=_price(SELL))
    submitted.set()
    session.sleep_or_terminate(60)


def test_continuous_unconfirmed_cancel_blocks_takeover(monkeypatch):
    """旧单仍可能成交时，重复启动或放行另一算法都会造成重复下单。"""
    submitted = Event()
    base.get_algorithm_metadata("SINGLE-MAKER")
    monkeypatch.setattr(base, "_algorithm_registry", base._algorithm_registry.copy())
    base.register_algorithm("QUOTE", execution_mode="continuous")(partial(_resting_quote, submitted))
    broker = Mock()
    broker.submit.return_value = sell_order()
    broker.cancel.return_value = True
    owner = _TestExecutor([assets()])
    owner.initialize_websocket = broker.subscribe
    owner._place_order_impl = broker.submit
    owner._cancel_order_impl = broker.cancel
    request = inputs(ExecutionEngine(owner), False)
    request.symbol_algorithms[SELL] = {"method": "QUOTE"}

    ExecutionEngine(owner).run(request)
    assert submitted.wait(2)
    owner.clear_execution_runtime()
    frozen = copy_data(owner._assets.positions[0], update={"symbol": BUY, "available_volume": 0})
    owner._assets.positions.append(frozen)
    results = ExecutionEngine(owner).run(request).symbol_results
    assert results[BUY].status == ExecutionStatus.BLOCKED
    broker.cancel.assert_not_called()
    request.symbol_algorithms.clear()
    with pytest.raises(RuntimeError, match="终态未确认"):
        ExecutionEngine(owner).run(request)
    broker.submit.assert_called_once()
    broker.cancel.assert_called_once()
    owner.account_orders.apply(sell_order(status=OrderStatus.CANCELED))
    assert ExecutionEngine(owner).run(request).symbol_results[SELL].status == ExecutionStatus.NOOP
