"""GM 原生成交回调与查询共享统一 symbol，早到成交仍可回放。"""

from datetime import datetime
from types import SimpleNamespace

import pytest

pytest.importorskip("gm.api")
from gm.api import ExecType_Trade

from axile.executor.account_orders import LedgerAdapter
from axile.executor.gm.common import convert_gm_trade_to_trade_record
from axile.executor.gm.core import gm_strategy
from axile.executor.gm.core.callback_dispatcher import GMCallbackDispatcher
from axile.executor.models.unified_order import UnifiedOrder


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
    book = LedgerAdapter()
    trades = []
    dispatcher = GMCallbackDispatcher()
    dispatcher.register_trade_callback(trades.append)
    context = SimpleNamespace(dispatcher=dispatcher, stats={"execution_report_received": 0, "errors": 0})
    monkeypatch.setattr(gm_strategy, "_get_bridge_context", lambda: context)
    monkeypatch.setattr(gm_strategy, "_is_stopped", lambda: False)

    gm_strategy.on_execution_report(None, SimpleNamespace(**native_trade))
    order = UnifiedOrder.create("gm-client-1", "600000.SH", "BUY", "LIMIT", 100, 12.3, status="待成交")
    assert book.trade(trades[0], None, None, freeze_open=False, require_close_split=False)
    book.submitted(order.symbol, None, order)

    query_trade = convert_gm_trade_to_trade_record(native_trade)
    assert query_trade.trade_id
    assert not book.trade(query_trade, None, None, freeze_open=False, require_close_split=False)
    assert [trade.trade_id for trade in trades] == [query_trade.trade_id]
    assert trades[0].symbol == query_trade.symbol == "600000.SH"
    assert trades[0].trade_time == query_trade.trade_time
    assert trades[0].trade_volume == 40 and trades[0].trade_price == 12.3
