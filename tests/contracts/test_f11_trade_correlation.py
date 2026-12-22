"""CTP 成交关联必须跨会话稳定，未知身份保留而不猜测。"""

from types import SimpleNamespace

import pytest

from axile.algorithms.utils.clock import clock_now_ms
from axile.shared._native._trading import (
    AccountRevisionChanged,
    Order,
    PositionFee,
    StandaloneReports,
    Trade,
    Turnover,
)
from axile.shared.serialization import copy_data
from tests.support.account_snapshot import account_snapshot


@pytest.fixture
def broker():
    """直接向原生账本交付 C ABI 已转换的委托和成交。"""
    ledger = StandaloneReports()
    identity = dict(trading_day="20260909", exchange_id="SHFE", exchange_order_id="100")
    order = Order("20260909:7:1:10", "ag2612", "BUY", "LIMIT", 1, 9000, status="已成交", filled_volume=1, **identity)
    trade = Trade("T1", "ag2612", trade_volume=1, trade_price=9000, direction="BUY", offset="OPEN", **identity)
    ledger.index_order_identities([order])
    return SimpleNamespace(ledger=ledger, order=order, trade=trade)


def test_old_session_same_ref_uses_exchange_identity(broker):
    """跨会话委托引用相同时按交易所委托标识关联。"""
    ledger = broker.ledger
    ledger.on_order(copy_data(broker.order, update={"order_id": "20260909:7:2:10", "exchange_order_id": "new"}))
    for row in [broker.trade, broker.trade, copy_data(broker.trade, update={"trade_id": "T2"})]:
        ledger.on_trade(row, unit=15, require_close_split=True)
    received = ledger.order_trades(("ag2612", "20260909:7:1:10"))
    assert [(t.trade_id, t.order_id) for t in received] == [("T1", "20260909:7:1:10"), ("T2", "20260909:7:1:10")]


def test_trade_before_order_is_retained_blocks_new_orders_and_replayed_once(broker):
    """早到成交阻止新委托，关联成功后只入账一次。"""
    ledger = broker.ledger
    trade = copy_data(broker.trade, update={"exchange_order_id": "late", "trade_id": "T2"})
    key = ("ag2612", "20260909:7:1:11")
    order = copy_data(broker.order, update={"order_id": key[1], "exchange_order_id": "late"})
    for _ in range(2):
        ledger.on_trade(trade, unit=15, require_close_split=True)
    assert not ledger.order_trades(key) and ledger.orders_blocked()
    with pytest.raises(ValueError, match="未归属"):
        ledger.require_order_session(None)
    ledger.on_order(order)
    ledger.on_trade(trade, unit=15, require_close_split=True)
    ledger.on_order(order)
    assert [t.order_id for t in ledger.order_trades(key)] == [key[1]]
    ledger.require_order_session(None)


def test_standard_reports_need_no_broker_identity():
    """仅凭标准字段归属，弱重复不能再次阻断下单。"""
    ledger = StandaloneReports()
    fields = dict(trading_day="20260909", exchange_id="X", exchange_order_id="42")
    order = Order("local", "A", "BUY", "LIMIT", 1, 100, status="已成交", filled_volume=1, **fields)
    trade = Trade("T", "A", trade_volume=1, trade_price=100, direction="BUY", offset="OPEN", **fields)
    with pytest.raises(RuntimeError, match="唯一"):
        ledger.identify_trade(trade)
    assert not ledger.orders_blocked()
    ledger.on_trade(trade, unit=10)
    ledger.on_order(order)
    ledger.on_trade(copy_data(trade, update={"exchange_order_id": ""}), unit=10)
    assert not ledger.orders_blocked()
    assert [t.trade_id for t in ledger.order_trades(("A", "local"))] == ["T"]


@pytest.mark.parametrize("change", [{"trade_volume": 2}, {"exchange_order_id": "100"}])
def test_conflicting_pending_fill_cannot_use_a_known_order(broker, change):
    """同一成交不能在补齐委托时静默变更数量或归属。"""
    ledger = broker.ledger
    trade = copy_data(broker.trade, update={"exchange_order_id": "late"})
    ledger.on_trade(trade, unit=10, require_close_split=True)
    with pytest.raises(RuntimeError, match="冲突"):
        ledger.on_trade(copy_data(trade, update=change), unit=10, require_close_split=True)
    assert ledger.orders_blocked()
    assert not ledger.order_trades(("ag2612", "20260909:7:1:10"))


def test_ambiguous_mapping_cannot_overwrite_previous_identity(broker):
    """有歧义的映射不能覆盖已确认的委托身份。"""
    ledger = broker.ledger
    with pytest.raises(RuntimeError, match="歧义"):
        ledger.index_order_identities([copy_data(broker.order, update={"order_id": "20260909:7:9:10"})])
    with pytest.raises(RuntimeError, match="唯一"):
        ledger.identify_trade(broker.trade)
    assert ledger.orders_blocked()
    with pytest.raises(ValueError, match="歧义"):
        ledger.require_order_session(None)


def test_late_trade_already_in_account_snapshot_is_not_counted_twice(broker):
    """同一订单第二笔先到时，先到的成交量不能替代被快照覆盖的第一笔。"""
    ledger = broker.ledger
    order = copy_data(broker.order, update={"volume": 2, "status": "部分成交", "offset": "OPEN"})
    trade = broker.trade
    assets = account_snapshot("ag2612", today=1)
    position = assets.positions[0]
    attrs = {"open_volume": 1, "close_volume": 0, "open_amount": 135000, "position_cost": 135000}
    fee = PositionFee(position.symbol, position.direction.value, 15, **attrs)
    updated = copy_data(position, update={"volume_multiple": 15, "position_cost": 135000, "fee_rows": [fee]})
    assets = copy_data(assets, update={"positions": [updated]})
    ledger.on_order(order)
    ctp = (Turnover.aggregate(assets), clock_now_ms())
    with pytest.raises(AccountRevisionChanged):
        ledger.on_assets(assets, None, trading_day="20260909", settlement=ctp)
    confirmed = [ledger.identify_trade(trade)]
    ledger.on_assets(assets, None, trading_day="20260909", settlement=ctp, confirmed=confirmed)

    assert ledger.positions()[0].volume == 1
    for row in [copy_data(trade, update={"trade_id": "T2", "trade_price": 9100}), trade, trade]:
        ledger.on_trade(row, unit=15, require_close_split=True)
    ledger.on_order(copy_data(order, update={"filled_volume": 2, "status": "已成交"}))
    assert ledger.positions()[0].volume == 2
    assert ledger.positions()[0].position_cost == 271500


@pytest.mark.parametrize("order_first", [True, False])
def test_trade_identity_is_shared_by_orders_and_fills(broker, order_first):
    """同一柜台号关联两个本地编号时，无论哪一边先到都必须阻止新委托。"""
    ledger = StandaloneReports()
    trade = copy_data(broker.trade, update={"order_id": "other"})
    if order_first:
        ledger.on_order(broker.order)
        with pytest.raises(RuntimeError):
            ledger.on_trade(trade, unit=15)
    else:
        ledger.on_trade(trade, unit=15)
        with pytest.raises(RuntimeError):
            ledger.on_order(broker.order)
    assert ledger.orders_blocked()


@pytest.mark.parametrize("order_ids", [("L", ""), ("", "L")])
def test_fill_can_identify_another_fill_before_order(broker, order_ids):
    """同一委托的任一笔成交带本地编号，就能在委托回报前核对两笔成交。"""
    ledger = StandaloneReports()
    for trade_id, order_id in zip(("T1", "T2"), order_ids, strict=True):
        trade = copy_data(broker.trade, update={"trade_id": trade_id, "order_id": order_id})
        ledger.on_trade(trade, unit=15)
    assert not ledger.orders_blocked()
    assert sorted(t.trade_id for t in ledger.order_trades(("ag2612", "L"))) == ["T1", "T2"]


@pytest.mark.parametrize("local_id", ["L", ""])
def test_booked_trade_price_conflict_blocks_orders(local_id):
    """无论是否提供本地编号，重复成交不能改变已记账价格。"""
    ledger = StandaloneReports()
    fields = dict(trading_day="20260909", exchange_id="X", exchange_order_id="42")
    trade = Trade("T", "A", "L", trade_volume=1, trade_price=100, direction="BUY", offset="OPEN", **fields)
    ledger.on_trade(trade, unit=10)
    with pytest.raises(RuntimeError):
        ledger.on_trade(copy_data(trade, update={"trade_price": 110, "order_id": local_id}), unit=10)
    assert ledger.orders_blocked()
    assert [t.trade_price for t in ledger.order_trades(("A", "L"))] == [100]
