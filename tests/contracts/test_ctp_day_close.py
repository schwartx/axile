"""无夜盘期货在下一个交易日的开盘前只用已确认的日盘收盘价。"""

from datetime import datetime
from types import SimpleNamespace
from unittest.mock import Mock
from zoneinfo import ZoneInfo

import pytest

from axile.common.trade_channel import TradeChannel
from axile.executor.ctp import ctp_execute, day_close
from axile.executor.ctp.converters import account_to_unified, quote_to_unified
from axile.executor.ctp.ctp_execute import CTPExecutor
from axile.executor.ctp.equity import EquityBasis

NIGHT = datetime(2026, 9, 11, 21, 9, tzinfo=ZoneInfo("Asia/Shanghai"))
DAY = "20260914"
JD = SimpleNamespace(ExchangeID="DCE", ProductID="jd", ProductClass="1", VolumeMultiple=10, PriceTick=1)
ROWS = [
    SimpleNamespace(
        InstrumentID="jd2702",
        PosiDirection="2",
        Position=4,
        TodayPosition=0,
        TradingDay=DAY,
        PositionCost=124000,
        PositionProfit=0,
        PreSettlementPrice=3100,
    )
]


@pytest.fixture
def broker(tmp_path, monkeypatch):
    monkeypatch.setattr(day_close, "settings", SimpleNamespace(app_log_dir=tmp_path))
    monkeypatch.setattr(ctp_execute, "clock_now", lambda **kw: NIGHT)
    executor = CTPExecutor(TradeChannel("ctp"))
    executor._trading_calendar = SimpleNamespace(is_open=lambda _, day: day.weekday() < 5)
    executor._channel_calendar_id = "CN"
    executor._trading_day = DAY
    executor._instruments["jd2702"] = JD
    executor._query = Mock(return_value=[])
    try:
        yield executor
    finally:
        executor.close()


def test_no_night_market_after_reconnect(broker):
    tick = SimpleNamespace(
        InstrumentID="jd2702",
        TradingDay="20260911",
        ActionDay="20260911",
        UpdateTime="15:00:00",
        LastPrice=3200,
        ClosePrice=3210,
    )
    broker._trading_day = "20260911"
    broker._subscriptions.add("jd2702")
    broker._market_status = "ready"
    broker._on_quote(tick)
    broker._trading_day = DAY
    broker._valuation_quotes.clear()
    broker._quotes.clear()
    quotes, errors = broker._position_valuation_quotes(ROWS)
    assert not errors and not broker._quotes and not broker._valuation_quotes
    broker._query.assert_not_called()
    assets = account_to_unified(
        SimpleNamespace(Balance=200000, TradingDay=DAY), ROWS, broker._instruments, quotes=quotes
    )
    assert assets.market_value == 128400
    assert assets.positions[0].extra["valuation_source"] == "ctp_day_close"
    assert assets.positions[0].extra["valuation_reference"] is True

    basis = EquityBasis(assets, DAY)
    result = basis.estimate(broker._instruments, {}, lambda _: "missing", lambda _: "closed", NIGHT, True)
    assert result["equity"] == 200000
    assert result["positions"][0]["market_value"] == 128400
    assert result["positions"][0]["daily_holding_pnl"] == 4400
    opened = basis.estimate(
        broker._instruments, {}, lambda _: "missing", lambda _: "open", NIGHT.replace(day=14, hour=9), True
    )
    assert opened["equity"] is None
    lunch = basis.estimate(
        broker._instruments, {}, lambda _: "missing", lambda _: "closed", NIGHT.replace(day=14, hour=12), True
    )
    assert lunch["positions"][0]["market_value"] is None


def test_counter_previous_close_with_no_last_price(broker):
    row = SimpleNamespace(InstrumentID="jd2702", TradingDay=DAY, LastPrice=0, PreClosePrice=3200)
    broker._query.return_value = [row]
    quotes, errors = broker._position_valuation_quotes(ROWS)
    assert not errors and quotes["jd2702"].last_price == 3200
    assert quotes["jd2702"].extra["trading_day"] == "20260911"
    assert not broker._valuation_quotes and not broker._quotes
    row.PreClosePrice = 1.7976931348623157e308
    quotes, errors = broker._position_valuation_quotes(ROWS)
    assert not errors and quotes["jd2702"].last_price == 3100
    assert quotes["jd2702"].extra["valuation_source"] == "ctp_pre_settlement"


def test_cannot_use_stale_close_or_night_product(broker):
    for symbol, product, day in [("jd2702", "jd", "20260910"), ("c2703", "c", "20260911")]:
        broker._instruments[symbol] = SimpleNamespace(ExchangeID="DCE", ProductID=product, ProductClass="1")
        path = day_close.settings.app_log_dir / "ctp-day-close" / f"DCE.{symbol}.txt"
        path.parent.mkdir(exist_ok=True)
        path.write_text(f"{day} 3100")
        assert broker._previous_day_close(symbol) is None


def test_mixed_night_account_updates_only_open_contract(broker):
    broker._query.return_value = [SimpleNamespace(InstrumentID="jd2702", TradingDay=DAY, PreClosePrice=3200)]
    quotes, _ = broker._position_valuation_quotes(ROWS)
    broker._instruments["c2703"] = SimpleNamespace(ExchangeID="DCE", ProductID="c", ProductClass="1", VolumeMultiple=10)
    rows = ROWS + [
        SimpleNamespace(
            InstrumentID="c2703",
            PosiDirection="2",
            Position=5,
            TodayPosition=0,
            TradingDay=DAY,
            PositionCost=106000,
            PositionProfit=0,
        )
    ]
    quotes["c2703"] = quote_to_unified(
        dict(InstrumentID="c2703", TradingDay=DAY, ActionDay="20260911", UpdateTime="21:09:00", LastPrice=2120)
    )
    assets = account_to_unified(
        SimpleNamespace(Balance=200000, TradingDay=DAY), rows, broker._instruments, quotes=quotes
    )
    basis = EquityBasis(assets, DAY)
    corn = quotes["c2703"]
    corn.last_price = 2132
    result = basis.estimate(
        broker._instruments,
        {"c2703": corn},
        lambda _: None,
        lambda symbol: "closed" if symbol == "jd2702" else "open",
        NIGHT,
        True,
    )
    assert result["equity"] == 200600
    assert {row["symbol"]: row["market_value"] for row in result["positions"]} == {"jd2702": 128000, "c2703": 106600}


def test_night_start_without_day_cache_or_market_data(broker):
    quotes, errors = broker._position_valuation_quotes(ROWS)
    assert not errors
    broker._query.assert_called_once()
    assert not broker._valuation_quotes and not broker._quotes
    assets = account_to_unified(
        SimpleNamespace(Balance=200000, TradingDay=DAY), ROWS, broker._instruments, quotes=quotes
    )
    assert assets.market_value == 124000
    extra = assets.positions[0].extra
    assert extra["valuation_reference"] and extra["valuation_source"] == "ctp_pre_settlement"
    assert not extra["quote_update_time"] and extra["last_price"] == 3100
    assert not (day_close.settings.app_log_dir / "ctp-day-close").exists()

    basis = EquityBasis(assets, DAY)
    result = basis.estimate(broker._instruments, {}, lambda _: "missing", lambda _: "closed", NIGHT, True)
    assert result["equity"] == 200000
    position = result["positions"][0]
    assert position["market_value"] == 124000 and position["daily_holding_pnl"] == 0
    assert position["extra"]["valuation_source"] == "ctp_pre_settlement"
    assert not position["quote_time"]
    opened = basis.estimate(
        broker._instruments, {}, lambda _: "missing", lambda _: "open", NIGHT.replace(day=14, hour=9), True
    )
    assert opened["equity"] is None
    assert "valuation_source" not in opened["positions"][0]["extra"]


def test_settlement_requires_consistent_valid_position_and_session(broker, monkeypatch):
    row = vars(ROWS[0])
    for rows in (
        [dict(row, PreSettlementPrice=0)],
        [dict(row, PreSettlementPrice=float("nan"))],
        [dict(row, PreSettlementPrice=1.7976931348623157e308)],
        [dict(row, combination_origin="SP jd2702&jd2703")],
        [dict(row, TradingDay="20260911")],
        [row, dict(row, PreSettlementPrice=3101)],
    ):
        assert broker._position_valuation_quotes(rows) == ({}, {"jd2702": "missing_quote"})
    monkeypatch.setattr(ctp_execute, "clock_now", lambda **kw: NIGHT.replace(day=14, hour=12))
    assert broker._position_valuation_quotes(ROWS) == ({}, {"jd2702": "missing_quote"})
