"""无夜盘合约只用 CTP 参考价算货值，权益基准必须保留柜台已计盈亏。"""

from datetime import datetime
from types import SimpleNamespace
from unittest.mock import Mock

import pytest

from axile.common.trade_channel import TradeChannel
from axile.executor.algorithms.utils import clock
from axile.executor.ctp import day_close
from axile.executor.ctp.converters import account_to_unified, quote_to_unified
from axile.executor.ctp.ctp_execute import CTPExecutor
from axile.executor.ctp.equity import EquityBasis, EquityObservation

NIGHT = datetime.fromisoformat("2026-09-11T21:09:00+08:00")
DAY = "20260914"
JD = "jd2702"


@pytest.fixture
def broker(tmp_path, monkeypatch):
    monkeypatch.setattr(day_close, "settings", SimpleNamespace(app_log_dir=tmp_path))
    monkeypatch.setattr(clock, "_default_clock", SimpleNamespace(time=NIGHT.timestamp))
    executor = CTPExecutor(TradeChannel("ctp"))
    executor._trading_calendar = SimpleNamespace(is_open=lambda _, day: day.weekday() < 5)
    executor._channel_calendar_id = "CN"
    executor._trading_day = DAY
    executor._instruments[JD] = SimpleNamespace(ExchangeID="DCE", ProductID="jd", ProductClass="1", VolumeMultiple=10)
    executor._query = Mock(return_value=[])
    try:
        yield executor
    finally:
        executor.close()


def assets(broker, direction):
    amounts = dict(PositionCost=124000, PositionProfit=120, PreSettlementPrice=3100)
    row = dict(InstrumentID=JD, PosiDirection=direction, Position=4, TodayPosition=0, TradingDay=DAY, **amounts)
    quotes, errors = broker._position_valuation_quotes([row])
    assert not errors
    account = dict(Balance=200000, PreBalance=189880, Deposit=15000, Withdraw=5000, TradingDay=DAY)
    return account_to_unified(account, [row], broker._instruments, quotes=quotes)


def closed(broker, basis):
    return basis.estimate(
        broker._instruments, broker._valuation_quotes, lambda _: "stale", lambda _: "closed", NIGHT, True
    )


@pytest.mark.parametrize(("direction", "sign"), [("2", 1), ("3", -1)])
def test_overnight_settlement_and_corrected_close_never_rebase_equity(broker, direction, sign):
    stale = dict(InstrumentID=JD, TradingDay=DAY, ActionDay="20260911", UpdateTime="20:20:00", LastPrice=3456)
    broker._query.return_value = [stale]
    basis = EquityBasis(assets(broker, direction), DAY)
    assert not broker._quotes and not broker._valuation_quotes
    broker._valuation_quotes[JD] = quote_to_unified(stale)
    position = closed(broker, basis)["positions"][0]
    assert (position["market_value"], position["extra"]["valuation_source"]) == (124000, "ctp_pre_settlement")

    tick = dict(InstrumentID=JD, TradingDay="20260911", ActionDay="20260911", UpdateTime="15:00:00", LastPrice=3000)
    day_close.remember_close(broker._instruments[JD], quote_to_unified(tick), tick)
    row = SimpleNamespace(InstrumentID=JD, TradingDay=DAY, PreClosePrice=3050)
    broker._query.return_value = [row]
    basis.events.append(EquityObservation(assets(broker, direction), 0))
    first = closed(broker, basis)
    row.PreClosePrice = 3210
    basis.events.append(EquityObservation(assets(broker, direction), 0))
    corrected = closed(broker, basis)
    assert first["positions"][0]["market_value"] == 122000
    position = corrected["positions"][0]
    assert (position["market_value"], position["daily_holding_pnl"]) == (128400, 120)
    assert corrected["equity"] == first["equity"] == 200000
    assert (corrected["trading_day"], corrected["static_balance"]) == (DAY, 199880)
    tick = dict(InstrumentID=JD, TradingDay=DAY, ActionDay=DAY, UpdateTime="09:00:01", LastPrice=3220)
    now = NIGHT.replace(day=14, hour=9, minute=0, second=1)
    quotes = {JD: quote_to_unified(tick)}
    result = basis.estimate(broker._instruments, quotes, lambda _: None, lambda _: "open", now, True)
    assert result["equity"] == 200000 + sign * 4800 - 120
