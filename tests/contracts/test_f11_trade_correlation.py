"""CTP 成交关联必须跨会话稳定，未知身份保留而不猜测。"""

from types import SimpleNamespace

import pytest
from openctp_ctp import thosttraderapi as td

from axile.algorithms.utils.clock import clock_now_ms
from axile.brokers.ctp import settlement
from axile.brokers.ctp.broker import CTPBroker
from axile.brokers.ctp.errors import CtpRequestError
from axile.brokers.ctp.settlement import _require_ctp_order_ready
from axile.shared import pricing
from axile.shared._native._trading import AccountLedger, Order, PositionFee, PriceData, Trade, Turnover
from axile.shared.constants.trading import PositionDirection
from axile.shared.ledger import AccountRevisionChanged, Ledger
from axile.shared.serialization import copy_data
from tests.support.account_snapshot import account_snapshot


@pytest.fixture
def broker():
    """创建无网络的 CTP 会话和原生委托成交样本。"""
    from axile.brokers.ctp import bind_reports

    session = CTPBroker(None)
    runtime = SimpleNamespace(broker=session, ledger=Ledger(), broker_type="ctp")
    bind_reports(session, runtime.ledger)
    session._trading_day = "20260909"
    session._ready = session._trader_connected = True
    identity = dict(TradingDay="20260909", OrderRef="10", InstrumentID="ag2612", ExchangeID="SHFE", OrderSysID="100")
    order = SimpleNamespace(
        **identity,
        FrontID=7,
        SessionID=1,
        VolumeTotalOriginal=1,
        VolumeTraded=1,
        OrderStatus=td.THOST_FTDC_OST_AllTraded,
        Direction=td.THOST_FTDC_D_Buy,
    )
    trade = SimpleNamespace(**identity, TradeID="T1", Volume=1, Price=9000)
    try:
        settlement._index_order_identities(runtime, [session._convert_order(order)])
        yield SimpleNamespace(runtime=runtime, order=order, trade=trade)
    finally:
        session.close()


def changed(row, **fields):
    """复制原生回报并替换指定字段。"""
    return SimpleNamespace(**(vars(row) | fields))


def test_old_session_same_ref_uses_exchange_identity(broker):
    """跨会话委托引用相同时按交易所委托标识关联。"""
    runtime = broker.runtime
    # 当前会话复用 OrderRef，但系统编号不同。
    runtime.broker.on_order(changed(broker.order, SessionID=2, OrderSysID="new"))
    runtime.broker._on_trade(broker.trade)
    runtime.broker._on_trade(broker.trade)
    runtime.broker._on_trade(changed(broker.trade, TradeID="T2"))
    received = runtime.ledger.order_trades(("ag2612", "20260909:7:1:10"))
    assert [(t.trade_id, t.order_id) for t in received] == [("T1", "20260909:7:1:10"), ("T2", "20260909:7:1:10")]


def test_trade_before_order_is_retained_blocks_new_orders_and_replayed_once(broker):
    """早到成交阻止新委托，关联成功后只入账一次。"""
    runtime = broker.runtime
    trade = changed(broker.trade, OrderSysID="late", TradeID="T2")
    runtime.broker._on_trade(trade)
    runtime.broker._on_trade(trade)
    key = ("ag2612", "20260909:7:1:11")
    assert not runtime.ledger.order_trades(key)
    assert runtime.ledger.orders_blocked()
    with pytest.raises(CtpRequestError, match="未归属"):
        _require_ctp_order_ready(runtime)
    runtime.broker.on_order(changed(broker.order, OrderSysID="late", OrderRef="11"))
    assert [trade.order_id for trade in runtime.ledger.order_trades(key)] == ["20260909:7:1:11"]
    runtime.broker._on_trade(trade)
    runtime.broker.on_order(changed(broker.order, OrderSysID="late", OrderRef="11"))
    assert len(runtime.ledger.order_trades(key)) == 1
    _require_ctp_order_ready(runtime)


def test_standard_reports_need_no_broker_identity():
    """仅凭标准字段归属，弱重复不能再次阻断下单。"""
    ledger = AccountLedger()
    fields = dict(trading_day="20260909", exchange_id="X", exchange_order_id="42")
    order = Order("local", "A", "BUY", "LIMIT", 1, 100, status="已成交", filled_volume=1, **fields)
    trade = Trade("T", "A", trade_volume=1, trade_price=100, direction="BUY", offset="OPEN", **fields)
    with pytest.raises(RuntimeError, match="唯一"):
        ledger.identify_trade(trade)
    assert not ledger.orders_blocked()
    ledger.record_trade(trade, (10, False, False), None)
    ledger.report(order, None, False, "")
    ledger.record_trade(copy_data(trade, update={"exchange_order_id": ""}), (10, False, False), None)
    assert not ledger.orders_blocked()
    assert [t.trade_id for t in ledger.order_trades(("A", "local"))] == ["T"]


@pytest.mark.parametrize("change", [{"trade_volume": 2}, {"exchange_order_id": "100"}])
def test_conflicting_pending_fill_cannot_use_a_known_order(broker, change):
    """同一成交不能在补齐委托时静默变更数量或归属。"""
    ledger = broker.runtime.ledger
    trade = broker.runtime.broker._convert_trade(changed(broker.trade, OrderSysID="late"))
    ledger.record_trade(trade, (10, False, True), None)
    with pytest.raises(RuntimeError, match="冲突"):
        ledger.record_trade(copy_data(trade, update=change), (10, False, True), None)
    assert ledger.orders_blocked()
    assert not ledger.order_trades(("ag2612", "20260909:7:1:10"))


def test_ambiguous_mapping_cannot_overwrite_previous_identity(broker):
    """有歧义的映射不能覆盖已确认的委托身份。"""
    runtime = broker.runtime
    with pytest.raises(CtpRequestError, match="歧义"):
        settlement._index_order_identities(runtime, [runtime.broker._convert_order(changed(broker.order, SessionID=9))])
    with pytest.raises(CtpRequestError, match="唯一"):
        settlement.identify_trade(runtime.ledger, runtime.broker._convert_trade(broker.trade))
    assert runtime.ledger.orders_blocked()
    with pytest.raises(CtpRequestError, match="歧义"):
        _require_ctp_order_ready(runtime)


def market_quote(symbol: str) -> PriceData:
    """生成用于检查行情时效和交易日的报价。"""
    return PriceData(
        symbol=symbol,
        last_price=100.0,
        asks=[(101.0, 1.0)],
        bids=[(99.0, 1.0)],
        volume=10.0,
        turnover=1000.0,
        timestamp=clock_now_ms(),
        update_time="2026-03-21T00:00:00",
    )


@pytest.mark.parametrize(
    "ages,day,last",
    [((86400, 0), "20260909", 100), ((0, 86400), "20260909", 100), ((0, 0), "20260908", 100), ((0, 0), "20260909", 0)],
)
def test_bad_quote_blocks_sizing_and_submission(broker, ages, day, last):
    """验证无效行情同时阻止定量和下单。"""
    runtime = broker.runtime
    runtime.broker._instruments["ag2612"] = SimpleNamespace(PriceTick=1, VolumeMultiple=15)
    quote = market_quote("ag2612")
    now = quote.timestamp / 1000
    quote = quote.updated(trading_day="20260909", received_at=now, lower_limit_price=80, upper_limit_price=120)
    runtime.broker.quotes.update(quote)
    assert runtime.broker._quote_error("ag2612") is None
    exchange_age, receive_age = ages
    quote = quote.updated(
        timestamp=int(quote.timestamp - exchange_age * 1000), received_at=now - receive_age, trading_day=day
    )
    quote = copy_data(quote, update={"last_price": last})
    runtime.broker.quotes.clear("ag2612")
    runtime.broker.quotes.update(quote)
    assert pricing.pricing(runtime, "ag2612", 0.5, account_snapshot(), quote, {}).status == "UNAVAILABLE"
    with pytest.raises(CtpRequestError, match="行情不可用于新单"):
        runtime.broker._validate_order_quote("ag2612", 100, td.THOST_FTDC_OPT_LimitPrice)


def test_late_trade_already_in_account_snapshot_is_not_counted_twice(broker):
    """同一订单第二笔先到时，先到的成交量不能替代被快照覆盖的第一笔。"""
    runtime = broker.runtime
    order = changed(
        broker.order,
        CombOffsetFlag=td.THOST_FTDC_OF_Open,
        VolumeTotalOriginal=2,
        OrderStatus=td.THOST_FTDC_OST_PartTradedQueueing,
    )
    trade = changed(broker.trade, Direction=td.THOST_FTDC_D_Buy, OffsetFlag=td.THOST_FTDC_OF_Open)
    assets = account_snapshot(positions=[("ag2612", 1, PositionDirection.LONG)], today=1)
    position = assets.positions[0]
    attrs = {"open_volume": 1, "close_volume": 0, "open_amount": 135000, "position_cost": 135000}
    fee = PositionFee(position.symbol, position.direction.value, 15, **attrs)
    updated = copy_data(position, update={"volume_multiple": 15, "position_cost": 135000, "fee_rows": [fee]})
    assets = copy_data(assets, update={"positions": [updated]})
    runtime.broker.on_order(order)
    ctp = (Turnover.aggregate(assets), clock_now_ms())
    with pytest.raises(AccountRevisionChanged):
        runtime.ledger.remember_assets(assets, None, trading_day=runtime.broker._trading_day, settlement=ctp)
    confirmed = [settlement.identify_trade(runtime.ledger, runtime.broker._convert_trade(trade))]
    runtime.ledger.remember_assets(
        assets, None, trading_day=runtime.broker._trading_day, settlement=ctp, confirmed=confirmed
    )

    assert settlement.estimate_equity(runtime)["positions"][0]["volume"] == 1
    runtime.broker._on_trade(changed(trade, TradeID="T2", Price=9100))
    runtime.broker._on_trade(trade)
    runtime.broker._on_trade(trade)
    runtime.broker.on_order(changed(order, VolumeTraded=2, OrderStatus=td.THOST_FTDC_OST_AllTraded))
    assert settlement.estimate_equity(runtime)["positions"][0]["volume"] == 2
    assert runtime.ledger.positions()[0].position_cost == 271500


def test_trade_identity_is_shared_by_orders_and_fills():
    """同一柜台号由任一回报建立关联，顺序不能改变冲突判定。"""
    fields = dict(trading_day="20260909", exchange_id="X", exchange_order_id="42")
    order = Order("other", "A", "BUY", "LIMIT", 1, 100, status="已成交", filled_volume=1, **fields)
    first = Trade("T1", "A", "L", trade_volume=1, trade_price=100, direction="BUY", offset="OPEN", **fields)
    terms = (10, False, False)
    for order_first in (True, False):
        ledger = AccountLedger()
        if order_first:
            ledger.report(order, None, False, "")
            with pytest.raises(RuntimeError):
                ledger.record_trade(first, terms, None)
        else:
            ledger.record_trade(first, terms, None)
            with pytest.raises(RuntimeError):
                ledger.report(order, None, False, "")
        assert ledger.orders_blocked()

    second = copy_data(first, update={"trade_id": "T2", "order_id": ""})
    for rows in ((first, second), (second, first)):
        ledger = AccountLedger()
        for row in rows:
            ledger.record_trade(row, terms, None)
        assert not ledger.orders_blocked()
        assert sorted(t.trade_id for t in ledger.order_trades(("A", "L"))) == ["T1", "T2"]


@pytest.mark.parametrize("local_id", ["L", ""])
def test_booked_trade_price_conflict_blocks_orders(local_id):
    """无论是否提供本地编号，重复成交不能改变已记账价格。"""
    ledger = AccountLedger()
    fields = dict(trading_day="20260909", exchange_id="X", exchange_order_id="42")
    trade = Trade("T", "A", "L", trade_volume=1, trade_price=100, direction="BUY", offset="OPEN", **fields)
    ledger.record_trade(trade, (10, False, False), None)
    with pytest.raises(RuntimeError):
        ledger.record_trade(
            copy_data(trade, update={"trade_price": 110, "order_id": local_id}), (10, False, False), None
        )
    assert ledger.orders_blocked()
    assert [t.trade_price for t in ledger.order_trades(("A", "L"))] == [100]
