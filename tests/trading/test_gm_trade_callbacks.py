"""GM 原生成交回调与查询共享统一 symbol，早到成交仍可回放。"""

from datetime import datetime
from types import SimpleNamespace

import pytest

pytest.importorskip("gm.api")
from gm.api import ExecType_Trade, OrderSide_Buy

from axile.brokers.gm.common import convert_gm_trade_to_trade_record
from axile.brokers.gm.core import gm_strategy
from axile.shared._native._trading import Order, StandaloneReports
from tests.support.account_snapshot import account_snapshot


@pytest.fixture
def native_trade():
    """构造早于委托到达的成交。"""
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
    """回报与查询共享成交身份，补齐委托后只记一次。"""
    book = StandaloneReports()
    trades = []
    context = SimpleNamespace(
        broker=SimpleNamespace(account_id="account-1", on_trade=trades.append),
        stats={"execution_report_received": 0, "errors": 0},
    )
    monkeypatch.setattr(gm_strategy, "_get_bridge_context", lambda: context)
    monkeypatch.setattr(gm_strategy, "_is_stopped", lambda: False)

    gm_strategy.on_execution_report(None, SimpleNamespace(**native_trade))
    order = Order.create("gm-client-1", "600000.SH", "BUY", "LIMIT", 100, 12.3, status="待成交")
    assert book.on_trade(trades[0])
    book.accept_submission(order.symbol, None, order)

    query_trade = convert_gm_trade_to_trade_record(native_trade)
    assert query_trade.trade_id
    assert not book.on_trade(query_trade)
    assert [trade.trade_id for trade in trades] == [query_trade.trade_id]
    assert trades[0].symbol == query_trade.symbol == "600000.SH"
    assert trades[0].trade_time == query_trade.trade_time
    assert trades[0].trade_volume == 40 and trades[0].trade_price == 12.3


def test_first_gm_buy_confirms_position_without_making_it_sellable(native_trade):
    """空仓首次买入的成交未带乘数，仍须按股入账并冻结当日买入量。"""
    book = StandaloneReports()
    assert book.on_assets(account_snapshot(total_asset=2000), None, cash_stock=True)
    order = Order.create("gm-client-1", "600000.SH", "BUY", "LIMIT", 100, 12.3, filled_volume=100, status="已成交")
    trade = convert_gm_trade_to_trade_record(dict(native_trade, exec_id="fill-1", side=OrderSide_Buy, volume=100))

    assert book.on_trade(trade, order=order, cash_stock=True)

    positions = book.positions()
    assert positions is not None
    (position,) = positions
    assert (position.symbol, position.volume, position.volume_multiple) == ("600000.SH", 100, 1)
    assert (position.today_volume, position.available_volume) == (100, 0)


def test_gm_auction_keeps_last_trade_and_validates_reference_at_use():
    """跨阶段的报价仍原样交付，由使用方拒绝。"""
    from axile.brokers.gm.common import from_gm_current
    from axile.shared._native._trading import market_data_error

    at = datetime.fromisoformat("2026-12-22T09:19:59+08:00")
    tick = {
        "symbol": "SHSE.600000",
        "created_at": at,
        "price": 0.0,
        "quotes": [{"bid_p": 10.05, "ask_p": 10.05, "bid_v": 100, "ask_v": 100}],
    }
    q = from_gm_current(tick)
    assert q.last_price == 0 and q.stock_reference_price == 10.05
    assert market_data_error(q, now=at.timestamp(), max_age=30, purpose="sizing", stock=True) is None
    assert (
        market_data_error(q, now=at.timestamp() + 2, max_age=30, purpose="order", stock=True)
        == "行情不属于当前竞价阶段"
    )

    tick["price"] = 10.0
    tick["quotes"][0]["ask_p"] = 10.06
    q = from_gm_current(tick)
    assert q.last_price == 10.0 and q.stock_reference_price == 0
    assert market_data_error(q, now=at.timestamp(), max_age=30, purpose="sizing", stock=True) == "参考价格无效"
    tick["created_at"] = at.replace(hour=10)
    assert from_gm_current(tick).stock_reference_price == 10.0


def test_delayed_gm_snapshot_keeps_newer_subscription_quote(monkeypatch):
    """查询期间已收到更新的订阅行情，规划和缓存应使用同一帧。"""
    from axile.brokers.gm.broker import GMBroker

    received = []
    broker = GMBroker(None, on_quote=received.append)
    context = SimpleNamespace(broker=broker, stats={}, stop_event=None)
    monkeypatch.setattr(gm_strategy, "_get_bridge_context", lambda: context)
    now = datetime.fromisoformat("2026-12-22T10:00:01+08:00")
    gm_strategy.on_tick(None, SimpleNamespace(symbol="SHSE.600000", price=10.1, created_at=now))
    older = {"symbol": "SHSE.600000", "price": 10.0, "created_at": now.replace(second=0)}
    monkeypatch.setattr(broker, "_request", lambda *args, **kwargs: [older])

    result = broker.get_market_data(["600000.SH"])
    # 原生缓存按值返回完整快照，核对内容及独立期望的订阅帧。
    assert result["600000.SH"] == broker.quotes["600000.SH"] == received[0]
    assert received[0].timestamp == int(now.timestamp() * 1000)
    assert received[0].last_price == 10.1
    assert received[0].source == "gm.subscription"


def test_gm_equity_subscription_only_tracks_its_own_account(monkeypatch):
    """关闭估值订阅时只撤掉监控订阅，不动交易正在使用的行情。"""
    from axile.brokers.gm import equity
    from axile.brokers.gm.broker import GMBroker
    from axile.brokers.gm.core import bridge_context

    broker = GMBroker(None)
    broker.account_id = "gm-1"
    context = SimpleNamespace(account_id="gm-2", equity=equity.GMEquity())
    monkeypatch.setattr(bridge_context, "get_gm_strategy_runtime_context", lambda: context)
    removed = []
    monkeypatch.setattr(equity, "unsubscribe", lambda *, symbols, frequency: removed.extend(symbols))
    assert not broker.select_equity({"600000.SH"})
    assert not context.equity.requested
    context.account_id = broker.account_id
    assert broker.select_equity({"600000.SH", "600001.SH"})
    assert context.equity.requested == {"600000.SH", "600001.SH"}
    context.equity.symbols = {"SHSE.600000", "SHSE.600001"}
    assert broker.select_equity(set())
    context.equity.update(["SHSE.600000"])
    assert removed == ["SHSE.600001"]
