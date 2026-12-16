"""GM 原生成交回调与查询共享统一 symbol，早到成交仍可回放。"""

from datetime import datetime
from types import SimpleNamespace
from unittest.mock import MagicMock

import pytest

pytest.importorskip("gm.api")
from gm.api import ExecType_Trade

from axile.executor.algorithms.utils.order_tracker import OrderTracker
from axile.executor.gm.common import convert_gm_trade_to_trade_record
from axile.executor.gm.core import gm_strategy
from axile.executor.gm.core.callback_dispatcher import GMCallbackDispatcher
from axile.executor.models.unified_order import OrderDirection, OrderType, UnifiedOrder


@pytest.fixture
def native_trade():
    return {
        "exec_id": None,
        "exec_type": ExecType_Trade,
        "cl_ord_id": "gm-client-1",
        "order_id": "exchange-1",
        "symbol": "SHSE.600000",
        "created_at": datetime.fromisoformat("2026-10-25T10:00:00+08:00"),
        "volume": 40,
        "price": 12.3,
        "account_id": "account-1",
    }


def test_early_native_trade_callback_replays_after_canonical_order_is_added(monkeypatch, native_trade):
    tracker = OrderTracker(executor=SimpleNamespace(symbol="600000.SH", logger=MagicMock(), ledger=None))
    dispatcher = GMCallbackDispatcher()
    dispatcher.register_trade_callback(tracker.on_trade_record)
    context = SimpleNamespace(dispatcher=dispatcher, stats={"execution_report_received": 0, "errors": 0})
    monkeypatch.setattr(gm_strategy, "_get_bridge_context", lambda: context)
    monkeypatch.setattr(gm_strategy, "_is_stopped", lambda: False)

    gm_strategy.on_execution_report(None, SimpleNamespace(**native_trade))
    tracker.add_order(
        UnifiedOrder(
            order_id="gm-client-1",
            symbol="600000.SH",
            direction=OrderDirection.BUY,
            order_type=OrderType.LIMIT,
            volume=100,
            price=12.3,
            status="待成交",
        )
    )

    query_trade = convert_gm_trade_to_trade_record(native_trade)
    assert query_trade.trade_id
    trades = tracker.get_order_trades("gm-client-1")
    assert [trade.trade_id for trade in trades] == [query_trade.trade_id]
    assert trades[0].symbol == query_trade.symbol == "600000.SH"
    assert trades[0].trade_time == query_trade.trade_time
    assert trades[0].trade_volume == 40 and trades[0].trade_price == 12.3
