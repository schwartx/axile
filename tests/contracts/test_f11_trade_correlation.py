"""CTP 成交关联必须跨会话稳定，未知身份保留而不猜测。"""

from types import SimpleNamespace

import pytest
from openctp_ctp import thosttraderapi as td

from axile.common.serialization import copy_data
from axile.executor.account_orders import AccountRevisionChanged
from axile.executor.algorithms.utils.clock import clock_now_ms
from axile.executor.constants.trading import PositionDirection
from axile.executor.ctp import create_executor, queries, settlement, submission
from axile.executor.ctp.accounting import turnover
from axile.executor.ctp.errors import CtpRequestError
from axile.server._native._trading import PositionFee, PriceData
from tests.support.account_snapshot import account_snapshot


@pytest.fixture
def broker():
    """创建无网络的 CTP 会话和原生委托成交样本。"""
    executor = create_executor(None)
    executor.broker._trading_day = "20260909"
    executor.broker._ready = executor.broker._trader_connected = True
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
        settlement._index_order_identities(executor, [executor.broker._convert_order(order)])
        yield SimpleNamespace(executor=executor, order=order, trade=trade)
    finally:
        executor.close()


def changed(row, **fields):
    """复制原生回报并替换指定字段。"""
    return SimpleNamespace(**(vars(row) | fields))


def test_old_session_same_ref_uses_exchange_identity(broker):
    """跨会话委托引用相同时按交易所委托标识关联。"""
    executor = broker.executor
    received = []
    executor.register_trade_callback(received.append)
    # 当前会话复用 OrderRef，但系统编号不同。
    executor.broker._on_order(changed(broker.order, SessionID=2, OrderSysID="new"))
    executor.broker._on_trade(broker.trade)
    executor.broker._on_trade(broker.trade)
    executor.broker._on_trade(changed(broker.trade, TradeID="T2"))
    assert [(t.trade_id, t.order_id) for t in received] == [("T1", "20260909:7:1:10"), ("T2", "20260909:7:1:10")]


def test_trade_before_order_is_retained_blocks_new_orders_and_replayed_once(broker):
    """早到成交阻止新委托，关联成功后只入账一次。"""
    executor = broker.executor
    received = []
    executor.register_trade_callback(received.append)
    trade = changed(broker.trade, OrderSysID="late", TradeID="T2")
    executor.broker._on_trade(trade)
    executor.broker._on_trade(trade)
    assert not received
    assert executor.ledger.ctp_blocked()
    with pytest.raises(CtpRequestError, match="未归属"):
        submission._require_new_order_ready(executor)
    executor.broker._on_order(changed(broker.order, OrderSysID="late", OrderRef="11"))
    assert [trade.order_id for trade in received] == ["20260909:7:1:11"]
    executor.broker._on_trade(trade)
    executor.broker._on_order(changed(broker.order, OrderSysID="late", OrderRef="11"))
    assert len(received) == 1
    submission._require_new_order_ready(executor)


def test_ledger_books_only_live_fills_before_callback_delivery(broker):
    """委托补齐时自动入账，历史查询不能再增加成交量。"""
    ledger = broker.executor.ledger
    channel = broker.executor.broker
    order = channel._convert_order(changed(broker.order, OrderSysID="late", OrderRef="20"))
    live = changed(broker.trade, OrderSysID="late", Direction="0", OffsetFlag="0")
    with pytest.raises(RuntimeError, match="唯一"):
        ledger.ctp_trade(channel._convert_trade(changed(live, TradeID="history")), 10, True)
    ledger.ctp_trade(channel._convert_trade(live), 10, False)
    ledger.report(order, None, False, "")
    assert not ledger.ctp_blocked()
    assert [t.trade_id for t in ledger.order_trades((order.symbol, order.order_id))] == ["T1"]
    assert [t.trade_id for t in ledger.take_trade_events()] == ["T1"]


def test_ambiguous_mapping_cannot_overwrite_previous_identity(broker):
    """有歧义的映射不能覆盖已确认的委托身份。"""
    executor = broker.executor
    with pytest.raises(CtpRequestError, match="歧义"):
        settlement._index_order_identities(
            executor, [executor.broker._convert_order(changed(broker.order, SessionID=9))]
        )
    with pytest.raises(CtpRequestError, match="唯一"):
        queries._convert_trade(executor, broker.trade)
    assert executor.ledger.ctp_blocked()
    with pytest.raises(CtpRequestError, match="歧义"):
        submission._require_new_order_ready(executor)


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
    executor = broker.executor
    executor.broker._instruments["ag2612"] = SimpleNamespace(PriceTick=1, VolumeMultiple=15)
    quote = market_quote("ag2612")
    now = quote.timestamp / 1000
    quote = quote.updated(trading_day="20260909", received_at=now, lower_limit_price=80, upper_limit_price=120)
    executor.broker._quotes["ag2612"] = quote
    assert executor.broker._quote_error("ag2612") is None
    exchange_age, receive_age = ages
    quote = quote.updated(
        timestamp=int(quote.timestamp - exchange_age * 1000), received_at=now - receive_age, trading_day=day
    )
    quote = copy_data(quote, update={"last_price": last})
    executor.broker._quotes["ag2612"] = quote
    assert executor.pricing("ag2612", 0.5, account_snapshot(), quote, {}).status == "UNAVAILABLE"
    with pytest.raises(CtpRequestError, match="行情不可用于新单"):
        executor.broker._validate_order_quote("ag2612", 100, td.THOST_FTDC_OPT_LimitPrice)


def test_late_trade_already_in_account_snapshot_is_not_counted_twice(broker):
    """同一订单第二笔先到时，先到的成交量不能替代被快照覆盖的第一笔。"""
    executor = broker.executor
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
    executor.broker._on_order(order)
    ctp = (turnover(assets), clock_now_ms())
    with pytest.raises(AccountRevisionChanged):
        executor.remember_assets(assets, None, trading_day=executor.broker._trading_day, ctp=ctp)
    confirmed = [queries._convert_trade(executor, trade)]
    executor.remember_assets(assets, None, trading_day=executor.broker._trading_day, ctp=ctp, confirmed=confirmed)

    assert executor.estimate_equity()["positions"][0]["volume"] == 1
    executor.broker._on_trade(changed(trade, TradeID="T2", Price=9100))
    executor.broker._on_trade(trade)
    executor.broker._on_trade(trade)
    executor.broker._on_order(changed(order, VolumeTraded=2, OrderStatus=td.THOST_FTDC_OST_AllTraded))
    assert executor.estimate_equity()["positions"][0]["volume"] == 2
    assert executor.ledger.positions()[0].position_cost == 271500
