from __future__ import annotations

from typing import cast
from unittest.mock import MagicMock

import pytest

from axile.common.order_param_model import OrderParamModel
from axile.common.serialization import copy_data, to_payload
from axile.common.trade_channel import TradeChannel
from axile.executor.abstract_executor.capability import AbstractExecutorCapabilityMixin
from axile.executor.algorithms.core.base import AlgorithmInput, ExecutorProtocol
from axile.executor.algorithms.defaults.single_maker.impl import SingleMakerParams, _limit_price, single_maker_callback
from axile.executor.algorithms.utils.order_tracker import OrderTracker
from axile.executor.constants.order_status import OrderStatus
from axile.executor.ctp.converters import account_to_unified
from axile.executor.ctp.ctp_execute import CtpSessionRecoveryRequired
from axile.executor.futures_close_policy import FuturesClosePolicy
from axile.executor.futures_order_intent import plan_futures_close_orders
from axile.executor.market_data_validation import MarketDataUnavailableError, market_data_error
from axile.executor.models.execution_result import ExecutionStatus
from axile.executor.models.unified_account_assets import Position, PositionDirection, UnifiedAccountAssets
from axile.executor.models.unified_order import OrderDirection, OrderType, TradeRecord, UnifiedOrder
from axile.executor.models.unified_price import UnifiedPriceData
from axile.executor.termination import ExecutionTerminated
from tests.fixtures.algorithm_fakes import ClockStub


def test_converter_rejects_today_exceeding_total():
    with pytest.raises(ValueError, match="今仓与总持仓不一致"):
        account_to_unified(
            {}, [{"InstrumentID": "rb2610", "PosiDirection": "2", "Position": 1, "TodayPosition": 2}], {}
        )


@pytest.mark.parametrize("field", ["Position", "TodayPosition"])
@pytest.mark.parametrize("value", [-1, 0.5, float("nan"), float("inf"), "bad", None, True])
def test_converter_rejects_invalid_position_quantity(field, value):
    row = {"InstrumentID": "rb2610", "PosiDirection": "2", "Position": 5, "TodayPosition": 2}
    row[field] = value
    with pytest.raises(ValueError, match="持仓数量必须是非负整数"):
        account_to_unified({}, [row], {})


class _FuturesExecutor:
    order_param_model = OrderParamModel.OFFSET

    def get_current_volume(self, assets):
        return AbstractExecutorCapabilityMixin().get_current_volume(self.symbol, assets)

    def get_positions(self, assets):
        return AbstractExecutorCapabilityMixin().get_positions_for_symbol(self.symbol, assets)

    def get_min_notional(self):
        return None

    def emit_audit_event(self, **_kwargs):
        return True

    def __init__(self, channel_type: TradeChannel) -> None:
        self.channel_type = channel_type
        self.symbol = "rb2610"
        self.logger = MagicMock()
        self.long_today = 0
        self.long_yesterday = 0
        self.short_today = 1
        self.short_yesterday = 1
        self.order_callbacks: list[object] = []
        self.price_callbacks: list[object] = []
        self.trade_callbacks: list[object] = []
        self.orders: list[UnifiedOrder] = []

    def plan_close_orders(self, direction, volume, account_assets):
        policy = getattr(self, "close_policy", FuturesClosePolicy())
        priority = policy.overrides.get("RB", policy.fallback)
        return plan_futures_close_orders(self.symbol, direction, volume, account_assets, "SHFE", priority=priority)

    def _position(self, direction: PositionDirection, today: int, yesterday: int) -> Position:
        side = "long" if direction == PositionDirection.LONG else "short"
        return Position(
            symbol=self.symbol,
            volume=today + yesterday,
            available_volume=today + yesterday,
            market_value=(today + yesterday) * 3200 * 10,
            direction=direction,
            avg_price=3200,
            extra={
                f"{side}_td": today,
                f"{side}_yd": yesterday,
            },
        )

    def get_account_assets(self) -> UnifiedAccountAssets:
        positions = []
        if self.long_today + self.long_yesterday:
            positions.append(self._position(PositionDirection.LONG, self.long_today, self.long_yesterday))
        if self.short_today + self.short_yesterday:
            positions.append(self._position(PositionDirection.SHORT, self.short_today, self.short_yesterday))
        return UnifiedAccountAssets(
            available_cash=1_000_000,
            total_asset=1_000_000,
            market_value=sum(position.market_value for position in positions),
            positions=positions,
        )

    def get_market_data(self) -> UnifiedPriceData:
        return UnifiedPriceData(
            symbol=self.symbol,
            last_price=3200,
            asks=[(3201, 10)],
            bids=[(3199, 10)],
            volume=100,
            turnover=3_200_000,
            timestamp=1,
            update_time="2026-08-23T09:00:00",
        )

    def place_order(
        self,
        direction: OrderDirection,
        order_type: OrderType,
        volume: float,
        price: float = 0,
        **kwargs: object,
    ) -> UnifiedOrder:
        lots = int(volume)
        raw_offset = str(kwargs.get("offset_flag", "open"))
        offset = {"open": "0", "close": "1", "close_today": "3", "close_yesterday": "4"}.get(raw_offset, raw_offset)
        side = "short" if direction is OrderDirection.BUY else "long"
        if offset in {"4", "3"}:
            field = f"{side}_{'yesterday' if offset == '4' else 'today'}"
            setattr(self, field, getattr(self, field) - lots)
        elif offset == "1":
            yesterday = min(lots, getattr(self, f"{side}_yesterday"))
            setattr(self, f"{side}_yesterday", getattr(self, f"{side}_yesterday") - yesterday)
            setattr(self, f"{side}_today", getattr(self, f"{side}_today") - (lots - yesterday))
        elif offset == "0":
            side = "long" if direction is OrderDirection.BUY else "short"
            setattr(self, f"{side}_today", getattr(self, f"{side}_today") + lots)
        order = UnifiedOrder(
            order_id=f"{self.channel_type}-{len(self.orders) + 1}",
            symbol=self.symbol,
            direction=direction,
            order_type=order_type,
            volume=volume,
            price=price,
            status=OrderStatus.FILLED,
            filled_volume=volume,
            avg_price=price,
            extra={"offset_flag": offset},
        )
        self.orders.append(order)
        for callback in tuple(self.order_callbacks):
            callback(order)  # type: ignore[operator]
        trade = TradeRecord(
            trade_id=f"{order.order_id}-t1",
            symbol=self.symbol,
            order_id=order.order_id,
            trade_time="2026-08-23T09:00:00",
            trade_volume=float(volume),
            trade_price=float(price),
            trade_value=float(volume) * float(price),
        )
        for callback in tuple(self.trade_callbacks):
            callback(trade)  # type: ignore[operator]
        return order

    def register_order_callback(self, callback: object) -> None:
        self.order_callbacks.append(callback)

    def unregister_order_callback(self, callback: object) -> None:
        self.order_callbacks.remove(callback)

    def register_price_callback(self, callback: object) -> None:
        self.price_callbacks.append(callback)

    def unregister_price_callback(self, callback: object) -> None:
        self.price_callbacks.remove(callback)

    def register_trade_callback(self, callback: object) -> None:
        self.trade_callbacks.append(callback)

    def unregister_trade_callback(self, callback: object) -> None:
        self.trade_callbacks.remove(callback)

    def get_pending_orders(self) -> list[UnifiedOrder]:
        return []

    def query_trades(self, _order_id: str) -> list[object]:
        return []

    def cancel_order(self, _order_id: str) -> bool:
        return True

    def is_termination_requested(self) -> bool:
        return False

    def get_termination_mode(self) -> str | None:
        return None

    def handle_termination_checkpoint(self) -> None:
        return None


class _FreshQuoteExecutor(_FuturesExecutor):
    def __init__(self, channel, price_strategy="PASSIVE"):
        super().__init__(channel)
        self.clock = ClockStub()
        self.clock.current = 1000
        self.price_strategy = price_strategy
        self.quotes = []

    def get_account_assets(self):
        self.clock.sleep(6)
        return super().get_account_assets()

    def get_order_volume_bounds(self, *_):
        return 1, 1

    def get_market_data(self):
        quote = super().get_market_data()
        quote.timestamp = int(self.clock.time() * 1000)
        quote.bids = [(price + self.clock.time(), volume) for price, volume in quote.bids]
        quote.asks = [(price + self.clock.time(), volume) for price, volume in quote.asks]
        self.quotes.append(quote)
        return quote

    def place_order(self, direction, order_type, volume, price=0, **kwargs):
        quote = kwargs.pop("market_data", self.quotes[0])
        purpose = "order" if order_type == OrderType.LIMIT else "sizing"
        error = market_data_error(quote, now=self.clock.time(), max_age=5, purpose=purpose)
        if error:
            raise MarketDataUnavailableError(self.symbol, error)
        expected = _limit_price(quote, direction, self.price_strategy, "last") if order_type == OrderType.LIMIT else 0
        assert price == expected
        order = super().place_order(direction, order_type, volume, price, **kwargs)
        self.clock.sleep(6)
        return order


@pytest.mark.parametrize("channel", [TradeChannel("ctp"), TradeChannel("tq")])
@pytest.mark.parametrize("price_strategy", ["PASSIVE", "ACTIVE"])
@pytest.mark.parametrize("close_order_type", ["LIMIT", "MARKET"])
def test_target_reprices_each_slice_after_slow_position_queries(channel, price_strategy, close_order_type, monkeypatch):
    executor = _FreshQuoteExecutor(channel, price_strategy)
    monkeypatch.setattr("axile.executor.algorithms.utils.clock._default_clock", executor.clock)
    executor.short_yesterday = 2
    result = single_maker_callback(
        cast("ExecutorProtocol", executor),
        AlgorithmInput(
            symbol=executor.symbol,
            target_volume=2,
            trade_rule={"price": price_strategy},
            params=SingleMakerParams(close_order_type=close_order_type, max_wait_seconds=60),
        ),
    )

    assert result.status == ExecutionStatus.SUCCEEDED
    assert result.final_volume == 2
    assert [order.extra["offset_flag"] for order in executor.orders] == ["4", "4", "3", "0", "0"]
    assert [order.volume for order in executor.orders] == [1] * 5
    assert len({order.price for order in executor.orders if order.order_type == OrderType.LIMIT}) == (
        5 if close_order_type == "LIMIT" else 2
    )


def test_target_quote_loss_keeps_submitted_close_and_blocks_open(monkeypatch):
    executor = _FreshQuoteExecutor(TradeChannel("ctp"), "ACTIVE")
    get_quote = executor.get_market_data
    monkeypatch.setattr(executor, "get_market_data", lambda: None if executor.orders else get_quote())
    result = single_maker_callback(
        cast("ExecutorProtocol", executor),
        AlgorithmInput(symbol=executor.symbol, target_volume=1, trade_rule={}, params=SingleMakerParams()),
    )

    assert result.status == ExecutionStatus.PARTIAL
    assert result.final_volume == -1
    assert [order.extra["offset_flag"] for order in result.orders] == ["4"]
    assert "盘口报价不可用" in result.error


def test_target_send_wait_still_rejects_expired_quote_without_retry(monkeypatch):
    executor = _FreshQuoteExecutor(TradeChannel("ctp"), "ACTIVE")
    place = executor.place_order

    def delayed_send(*args, **kwargs):
        executor.clock.sleep(6)
        executor.get_market_data()
        return place(*args, **kwargs)

    monkeypatch.setattr(executor, "place_order", delayed_send)
    result = single_maker_callback(
        cast("ExecutorProtocol", executor),
        AlgorithmInput(symbol=executor.symbol, target_volume=1, trade_rule={}, params=SingleMakerParams()),
    )

    assert result.status == ExecutionStatus.BLOCKED
    assert result.reason_code == "COMMON.MARKET_DATA.UNAVAILABLE"
    assert "已过期" in result.error
    assert result.orders == executor.orders == []


@pytest.mark.parametrize("submitted_first", [False, True])
def test_target_quote_timeout_is_known_unsubmitted(monkeypatch, submitted_first):
    executor = _FreshQuoteExecutor(TradeChannel("ctp"), "ACTIVE")
    get_quote = executor.get_market_data

    def timed_out_quote():
        if executor.quotes and (not submitted_first or executor.orders):
            raise TimeoutError("行情等待超时")
        return get_quote()

    monkeypatch.setattr(executor, "get_market_data", timed_out_quote)
    place = MagicMock(wraps=executor.place_order)
    monkeypatch.setattr(executor, "place_order", place)
    result = single_maker_callback(
        cast("ExecutorProtocol", executor),
        AlgorithmInput(symbol=executor.symbol, target_volume=1, trade_rule={}, params=SingleMakerParams()),
    )

    assert result.status == (ExecutionStatus.PARTIAL if submitted_first else ExecutionStatus.BLOCKED)
    assert result.reason_code == "COMMON.MARKET_DATA.UNAVAILABLE"
    assert result.error == f"{executor.symbol} 行情不可用于交易：行情等待超时，本笔未提交"
    assert place.call_count == len(result.orders) == int(submitted_first)
    assert all(order.extra["offset_flag"] == "4" for order in result.orders)


def test_target_submit_timeout_keeps_unknown_acceptance(monkeypatch):
    executor = _FreshQuoteExecutor(TradeChannel("ctp"), "ACTIVE")
    place = MagicMock(side_effect=TimeoutError("报单等待超时"))
    monkeypatch.setattr(executor, "place_order", place)
    result = single_maker_callback(
        cast("ExecutorProtocol", executor),
        AlgorithmInput(symbol=executor.symbol, target_volume=1, trade_rule={}, params=SingleMakerParams()),
    )

    assert result.status == ExecutionStatus.FAILED
    assert result.error == "报单请求超时，是否受理尚未确认"
    assert place.call_count == 1
    assert result.orders == []


@pytest.mark.parametrize("channel", [TradeChannel("ctp"), TradeChannel("tq")])
def test_single_maker_uses_same_close_then_open_flow(channel: TradeChannel) -> None:
    executor = _FuturesExecutor(channel)
    algorithm_input = AlgorithmInput(
        symbol="rb2610",
        target_volume=1,
        trade_rule={"price": "PASSIVE"},
        params=SingleMakerParams(max_wait_seconds=1),
    )

    result = single_maker_callback(cast("ExecutorProtocol", executor), algorithm_input)

    assert result.status == ExecutionStatus.SUCCEEDED
    assert result.final_volume == 1
    assert [order.extra["offset_flag"] for order in executor.orders] == ["4", "3", "0"]
    assert executor.short_yesterday == executor.short_today == 0
    assert executor.long_today == 1
    assert executor.order_callbacks == []
    assert executor.trade_callbacks == []
    assert len(result.trades) == len(executor.orders) == 3
    assert result.memory["trades_generated"] == 3
    assert [trade.order_id for trade in result.trades] == [order.order_id for order in executor.orders]


def test_single_maker_params_expose_execution_defaults() -> None:
    params = SingleMakerParams()

    assert to_payload(params) == {
        "deadline_reprice_enabled": False,
        "order_scope": ["close"],
        "lead_seconds": 10,
        "max_slippage_ticks": 1,
        "chase_enabled": False,
        "chase_ticks": 1,
        "max_chase_count": 5,
        "chase_interval": 5.0,
        "market_fallback_enabled": True,
        "max_wait_seconds": 60,
        "price_strategy": "ACTIVE",
        "on_missing_book": "skip",
        "close_order_type": "LIMIT",
        "open_order_type": "LIMIT",
    }


@pytest.mark.parametrize("channel", [TradeChannel("ctp"), TradeChannel("tq")])
def test_single_maker_market_close_keeps_offsets_and_limit_open(channel: TradeChannel) -> None:
    executor = _FuturesExecutor(channel)
    result = single_maker_callback(
        cast("ExecutorProtocol", executor),
        AlgorithmInput(
            symbol="rb2610",
            target_volume=1,
            trade_rule={},
            params=SingleMakerParams(
                close_order_type="MARKET", price_strategy="PASSIVE", chase_enabled=True, max_wait_seconds=1
            ),
        ),
    )

    assert result.status == ExecutionStatus.SUCCEEDED
    assert [(order.order_type, order.price, order.extra["offset_flag"]) for order in executor.orders] == [
        (OrderType.MARKET, 0, "4"),
        (OrderType.MARKET, 0, "3"),
        (OrderType.LIMIT, 3199, "0"),
    ]
    assert result.memory["execution_details"]["rb2610_adjustment"]["close_order_type"] == "MARKET"


@pytest.mark.parametrize("channel", [TradeChannel("ctp"), TradeChannel("tq")])
def test_single_maker_market_open_does_not_require_quote(channel: TradeChannel) -> None:
    executor = _FuturesExecutor(channel)
    executor.short_today = executor.short_yesterday = 0
    executor.get_market_data = lambda: None
    result = single_maker_callback(
        cast("ExecutorProtocol", executor),
        AlgorithmInput(
            symbol="rb2610",
            target_volume=1,
            trade_rule={},
            params=SingleMakerParams(open_order_type="MARKET", max_wait_seconds=1),
        ),
    )

    assert result.status == ExecutionStatus.SUCCEEDED
    assert [(order.order_type, order.price, order.extra["offset_flag"]) for order in executor.orders] == [
        (OrderType.MARKET, 0, "0")
    ]


def test_single_maker_missing_quote_fails_limit_without_order() -> None:
    executor = _FuturesExecutor(TradeChannel("ctp"))
    executor.get_market_data = lambda: None
    result = single_maker_callback(
        cast("ExecutorProtocol", executor),
        AlgorithmInput(symbol="rb2610", target_volume=1, trade_rule={}, params=SingleMakerParams()),
    )

    assert result.status == ExecutionStatus.BLOCKED
    assert "盘口报价不可用" in (result.error or "")
    assert executor.orders == []


def test_single_maker_market_close_then_missing_quote_stops_limit_open() -> None:
    executor = _FuturesExecutor(TradeChannel("ctp"))
    executor.get_market_data = lambda: None
    result = single_maker_callback(
        cast("ExecutorProtocol", executor),
        AlgorithmInput(
            symbol="rb2610",
            target_volume=1,
            trade_rule={},
            params=SingleMakerParams(close_order_type="MARKET", max_wait_seconds=1),
        ),
    )

    assert result.status == ExecutionStatus.PARTIAL
    assert "盘口报价不可用" in (result.error or "")
    assert [order.extra["offset_flag"] for order in executor.orders] == ["4", "3"]
    assert all(order.order_type == OrderType.MARKET for order in executor.orders)


@pytest.mark.parametrize(
    ("price_strategy", "direction", "expected"),
    [
        ("PASSIVE", OrderDirection.BUY, 3199),
        ("PASSIVE", OrderDirection.SELL, 3201),
        ("ACTIVE", OrderDirection.BUY, 3201),
        ("ACTIVE", OrderDirection.SELL, 3199),
    ],
)
def test_single_maker_price_strategy_uses_expected_book_side(
    price_strategy: str,
    direction: OrderDirection,
    expected: float,
) -> None:
    market_data = _FuturesExecutor(TradeChannel("ctp")).get_market_data()

    assert _limit_price(market_data, direction, price_strategy, "skip") == expected


def test_single_maker_active_price_falls_back_to_last_price() -> None:
    market_data = copy_data(_FuturesExecutor(TradeChannel("ctp")).get_market_data(), update={"asks": []})

    assert _limit_price(market_data, OrderDirection.BUY, "ACTIVE", "last") == 3200


@pytest.mark.parametrize("channel", [TradeChannel("ctp"), TradeChannel("tq")])
def test_single_maker_uses_account_close_policy(channel: TradeChannel) -> None:
    executor = _FuturesExecutor(channel)
    executor.close_policy = FuturesClosePolicy(fallback="today_first")
    algorithm_input = AlgorithmInput(
        symbol="rb2610",
        target_volume=1,
        trade_rule={},
        params=SingleMakerParams(
            max_wait_seconds=1,
            price_strategy="ACTIVE",
        ),
    )

    result = single_maker_callback(cast("ExecutorProtocol", executor), algorithm_input)

    assert result.status == ExecutionStatus.SUCCEEDED
    assert [order.extra["offset_flag"] for order in executor.orders] == ["3", "4", "0"]
    assert [order.price for order in executor.orders] == [3201, 3201, 3201]


def test_single_maker_uses_product_rule_over_default() -> None:
    executor = _FuturesExecutor(TradeChannel("ctp"))
    executor.close_policy = FuturesClosePolicy(fallback="today_first", overrides={"RB": "yesterday_first"})
    algorithm_input = AlgorithmInput(
        symbol="rb2610",
        target_volume=1,
        trade_rule={"price": "PASSIVE"},
        params=SingleMakerParams(
            max_wait_seconds=1,
            price_strategy="ACTIVE",
        ),
    )

    result = single_maker_callback(cast("ExecutorProtocol", executor), algorithm_input)

    assert result.status == ExecutionStatus.SUCCEEDED
    assert [order.extra["offset_flag"] for order in executor.orders] == ["4", "3", "0"]
    assert [order.price for order in executor.orders] == [3199, 3199, 3199]


def test_single_maker_propagates_session_recovery_from_final_account_query() -> None:
    class _RecoveryExecutor(_FuturesExecutor):
        def __init__(self) -> None:
            super().__init__(TradeChannel("ctp"))
            self.account_asset_calls = 0

        def get_account_assets(self) -> UnifiedAccountAssets:
            self.account_asset_calls += 1
            if self.account_asset_calls == 2:
                raise CtpSessionRecoveryRequired("ReqQryTradingAccount同步拒绝: return_code=-2", return_code=-2)
            return super().get_account_assets()

    executor = _RecoveryExecutor()
    algorithm_input = AlgorithmInput(
        symbol="rb2610",
        target_volume=0,
        trade_rule={},
        params=SingleMakerParams(max_wait_seconds=1),
    )

    with pytest.raises(CtpSessionRecoveryRequired, match="return_code=-2"):
        single_maker_callback(cast("ExecutorProtocol", executor), algorithm_input)

    assert executor.account_asset_calls == 2


@pytest.mark.parametrize("source", ["unavailable", "assumed", "error"])
def test_single_maker_does_not_trade_when_start_snapshot_is_unknown(source):
    executor = _FuturesExecutor(TradeChannel("ctp"))
    executor.get_account_assets = MagicMock(
        return_value=copy_data(UnifiedAccountAssets.unavailable(), update={"source": source})
    )
    executor.place_order = MagicMock()
    result = single_maker_callback(
        cast("ExecutorProtocol", executor),
        AlgorithmInput(symbol="rb2610", target_volume=0, trade_rule={}, params=SingleMakerParams(max_wait_seconds=1)),
    )
    assert result.status == ExecutionStatus.FAILED
    assert result.error == "初始持仓尚未确认"
    assert result.orders == []
    executor.place_order.assert_not_called()


def test_single_maker_forwards_tracker_cancel_error(monkeypatch):
    executor = _FuturesExecutor(TradeChannel("ctp"))
    tracker = OrderTracker(executor)
    tracker.get_pending_count = MagicMock(return_value=1)
    tracker.get_all_orders = MagicMock(return_value=[])
    tracker.get_all_trades = MagicMock(return_value=[])
    tracker.wait_for_completion = MagicMock()
    tracker.explicit_error = None
    tracker.explicit_blocked_error = None

    def wait_and_fail(timeout, *, settle_on_timeout):
        _ = timeout
        assert settle_on_timeout
        tracker.explicit_error = "撤单失败，订单终态尚未确认"
        raise RuntimeError("部分订单撤销失败: 1")

    tracker.wait_for_completion.side_effect = wait_and_fail
    monkeypatch.setattr(
        "axile.executor.algorithms.defaults.single_maker.impl.setup_order_tracker",
        lambda *args, **kwargs: tracker,
    )
    monkeypatch.setattr(
        "axile.executor.algorithms.defaults.single_maker.impl.teardown_order_tracker",
        lambda *args, **kwargs: None,
    )
    result = single_maker_callback(
        cast("ExecutorProtocol", executor),
        AlgorithmInput(symbol="rb2610", target_volume=0, trade_rule={}, params=SingleMakerParams(max_wait_seconds=1)),
    )
    assert result.error == "撤单失败，订单终态尚未确认"
    assert result.status == ExecutionStatus.PARTIAL


@pytest.mark.parametrize("source", ["unavailable", "assumed", "error"])
def test_single_maker_does_not_claim_flat_when_final_snapshot_is_unavailable(source):
    executor = _FuturesExecutor(TradeChannel("ctp"))
    initial = executor.get_account_assets()
    unavailable = copy_data(UnifiedAccountAssets.unavailable(), update={"source": source})
    executor.get_account_assets = MagicMock(side_effect=[initial, initial, unavailable])
    result = single_maker_callback(
        cast("ExecutorProtocol", executor),
        AlgorithmInput(symbol="rb2610", target_volume=0, trade_rule={}, params=SingleMakerParams(max_wait_seconds=1)),
    )
    assert result.status == ExecutionStatus.SUCCEEDED
    assert result.expected_volume == 0
    assert result.position_confirmed is False
    assert result.final_volume is None
    assert result.error is None
    assert result.orders == executor.orders
    assert result.trades


@pytest.mark.parametrize("stage", ["submit", "final_query"])
@pytest.mark.parametrize("error_type", [ExecutionTerminated, MemoryError])
def test_single_maker_propagates_interruptions(monkeypatch, stage, error_type):
    executor = _FuturesExecutor(TradeChannel("ctp"))
    error = (
        ExecutionTerminated(reason="stop", mode="cancel_pending", cancel_failed_order_ids=["pending"])
        if error_type is ExecutionTerminated
        else MemoryError()
    )
    initial = executor.get_account_assets()
    if stage == "submit":
        monkeypatch.setattr(executor, "place_order", MagicMock(side_effect=error))
    else:
        monkeypatch.setattr(executor, "get_account_assets", MagicMock(side_effect=[initial, initial, error, initial]))
    with pytest.raises(error_type) as raised:
        single_maker_callback(
            cast("ExecutorProtocol", executor),
            AlgorithmInput(
                symbol="rb2610", target_volume=0, trade_rule={}, params=SingleMakerParams(max_wait_seconds=1)
            ),
        )
    assert raised.value is error
    assert executor.order_callbacks == []
    assert executor.trade_callbacks == []


def test_single_maker_closes_with_deadline_limit_and_chase_disabled(monkeypatch):
    clock = ClockStub()
    clock.current = 1000
    monkeypatch.setattr("axile.executor.algorithms.utils.clock._default_clock", clock)
    executor = _FuturesExecutor(TradeChannel("ctp"))
    executor.short_today = 0
    original_quote = executor.get_market_data()

    def snapshot():
        return copy_data(original_quote, update={"bids": [(3200, 10)], "timestamp": int(clock.time() * 1000)})

    monkeypatch.setattr(executor, "get_market_data", snapshot)
    monkeypatch.setattr(executor, "get_tick_size", lambda: 1, raising=False)
    fill = executor.place_order

    def place(direction, order_type, volume, price, **kwargs):
        if executor.orders:
            assert price == 3201 and clock.time() == 1003
            return fill(direction, order_type, volume, price, **kwargs)
        assert price == 3200
        order = UnifiedOrder(
            order_id="passive",
            symbol=executor.symbol,
            direction=direction,
            order_type=order_type,
            volume=volume,
            price=price,
            status=OrderStatus.SUBMITTED,
            filled_volume=0,
            avg_price=0,
        )
        executor.orders.append(order)
        return order

    def cancel(order_id):
        assert order_id == "passive"
        for callback in executor.order_callbacks:
            callback(copy_data(executor.orders[0], update={"status": OrderStatus.CANCELED}))
        return True

    monkeypatch.setattr(executor, "place_order", place)
    monkeypatch.setattr(executor, "cancel_order", cancel)
    params = SingleMakerParams(
        price_strategy="PASSIVE", deadline_reprice_enabled=True, lead_seconds=2, max_wait_seconds=5
    )
    result = single_maker_callback(
        cast("ExecutorProtocol", executor),
        AlgorithmInput(symbol=executor.symbol, target_volume=0, trade_rule={}, params=params),
    )
    assert result.status == ExecutionStatus.SUCCEEDED
    assert result.final_volume == 0
    assert len(executor.orders) == 2
