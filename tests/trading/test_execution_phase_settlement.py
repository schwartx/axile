"""复用已有账户查询统一阶段与收尾结果，保持各渠道正常调度路径。"""

from unittest.mock import Mock

import pytest

from axile.common.trade_channel import TradeChannel
from axile.executor.constants.order_status import OrderStatus
from axile.executor.execution_engine import ExecutionEngine
from axile.executor.models.execution_result import AlgorithmResult, ExecutionStatus
from axile.executor.models.unified_account_assets import PositionDirection
from axile.executor.models.unified_input import UnifiedStandardInput
from axile.executor.models.unified_order import TradeRecord, UnifiedOrder
from tests.trading.test_base_executor_symbol_dispatch import _assets, _TestExecutor

SELL = "rb2610"
BUY = "ag2612"


def assets(sell=500):
    return _assets(total_asset=280000, positions=[(SELL, sell, PositionDirection.LONG)])


def sell_order(filled=0, status=OrderStatus.PENDING, volume=400, order_id=SELL):
    return UnifiedOrder.create(order_id, SELL, "SELL", "LIMIT", volume, 100, status=status, filled_volume=filled)


def engine(snapshots):
    owner = _TestExecutor(account_assets_snapshots=snapshots)
    owner.channel_type = TradeChannel("gm")
    owner._normalize_symbol = lambda symbol: symbol
    owner.reconcile_terminal_order = lambda *_: pytest.fail("不应新增订单补查")
    runtime = Mock(memory={}, audit_context={"execution_id": "offline"})
    runtime.elapsed_seconds.return_value = 1
    runtime.deadline_remaining_seconds.return_value = None
    return ExecutionEngine(owner, runtime)


def inputs(e, buy=True):
    targets = {SELL: 500 / 2800}
    if buy:
        targets[BUY] = 0.5
    return UnifiedStandardInput(channel_type="ctp", account_config=e._owner.account_config, curr_target=targets)


def execute_fill(e, order, target, fault=None):
    book = e._owner.account_orders
    book.ledger.begin_phase(SELL, target)
    book.submitted(SELL, None, order)
    side = (False, "OPEN" if target < 0 else "CLOSE")
    if fault != "stale":
        trade = TradeRecord.create(order.order_id, SELL, order.order_id, trade_volume=order.volume, trade_price=100)
        assert book.trade(trade, side, 1, freeze_open=False, require_close_split=False)
    status = ExecutionStatus.FAILED if fault == "rejected" else ExecutionStatus.SUCCEEDED
    return [AlgorithmResult(symbol=SELL, algorithm="TEST", orders=[order], target_volume=target, status=status)]


def fail_refresh(*args, **kwargs):
    raise RuntimeError("query failed")


@pytest.mark.parametrize("fault", ["rejected", "stale", "checkpoint", "query"])
def test_unsettled_reduction_blocks_opening(monkeypatch, fault):
    e = engine([assets(sell=900), assets()])
    if fault == "query":
        monkeypatch.setattr(e._owner.account_orders, "refresh_cash", fail_refresh)
    e._runtime.deadline_remaining_seconds.return_value = 0.25
    e._runtime.emit_audit_artifact.return_value = fault != "checkpoint"
    order = sell_order(400, OrderStatus.FILLED)
    dispatch = Mock(side_effect=lambda _: execute_fill(e, order, 500, fault))
    monkeypatch.setattr(e, "_run_prepared_symbol_algorithms", dispatch)
    output = e.run(inputs(e))
    dispatch.assert_called_once()
    e._runtime.emit_audit_artifact.assert_called_once()
    assert output.symbol_results[SELL].orders[0].filled_volume == 400
    assert output.symbol_results[BUY].status == ExecutionStatus.BLOCKED


def test_reverse_closes_before_replanning_with_new_equity(monkeypatch):
    held = _assets(positions=[(SELL, 5, PositionDirection.LONG)])
    flat = _assets(total_asset=2000)
    short = _assets(total_asset=2000, positions=[(SELL, 6, PositionDirection.SHORT)])
    e = engine([held, flat, short])
    close = sell_order(5, OrderStatus.FILLED, volume=5)
    reopen = sell_order(6, OrderStatus.FILLED, volume=6, order_id="open")
    orders = iter([close, reopen])
    dispatch = Mock(side_effect=lambda tasks: execute_fill(e, next(orders), tasks[0].algorithm_input.target_volume))
    monkeypatch.setattr(e, "_run_prepared_symbol_algorithms", dispatch)
    request = UnifiedStandardInput(channel_type="ctp", account_config=e._owner.account_config, curr_target={SELL: -0.3})
    output = e.run(request)
    first, second = dispatch.call_args_list
    assert first.args[0][0].algorithm_input.target_volume == 0
    assert second.args[0][0].algorithm_input.target_volume == -6
    assert output.symbol_results[SELL].success
