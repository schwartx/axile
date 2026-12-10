from datetime import date, datetime
from logging import getLogger

import pytest

from axile.channels.gm_sessions import AUCTION_PHASES, SHANGHAI, gm_session_context
from axile.common.order_param_model import OrderParamModel
from axile.common.trade_channel import TradeChannel
from axile.executor.algorithms.core.base import AlgorithmInput
from axile.executor.algorithms.defaults.prev_close_auction import PrevCloseAuctionParams, prev_close_auction
from axile.executor.algorithms.defaults.prev_close_auction import impl as percent_module
from axile.executor.algorithms.defaults.prev_close_auction.reference import load_percent_limit
from axile.executor.algorithms.utils.clock import get_default_clock, set_default_clock
from axile.executor.models.execution_result import ExecutionStatus
from axile.executor.models.unified_account_assets import Position, PositionDirection, UnifiedAccountAssets
from axile.executor.models.unified_input_support import AlgorithmParamsError, _parse_algorithm_params_with_metadata
from axile.executor.models.unified_order import OrderDirection, OrderType, UnifiedOrder
from axile.executor.models.unified_price import UnifiedPriceData

TRADING_DAY = date(2026, 11, 9)


def at(hour, minute):
    return datetime(2026, 11, 9, hour, minute, tzinfo=SHANGHAI)


class OrderReplay:
    symbol = "600000.SH"
    channel_type = TradeChannel("gm")
    order_param_model = OrderParamModel.DIRECTIONAL
    logger = getLogger(__name__)

    def __init__(self, now, *, current=0, available=None):
        self.now = now
        settings = {phase: {"enabled": True} for phase in AUCTION_PHASES}
        self.audit_context = {"gm_session": gm_session_context(settings, now)}
        self.current = current
        self.available = current if available is None else available
        self.orders = []
        self.callbacks = set()
        self.trade_callbacks = set()

    def time(self):
        return self.now.timestamp()

    def sleep(self, seconds):
        pytest.fail(f"这轮不应等待 {seconds} 秒")

    def event_wait(self, event, timeout):
        assert event.is_set()
        return True

    def register_order_callback(self, callback):
        self.callbacks.add(callback)

    def unregister_order_callback(self, callback):
        self.callbacks.remove(callback)

    def register_trade_callback(self, callback):
        self.trade_callbacks.add(callback)

    def unregister_trade_callback(self, callback):
        self.trade_callbacks.remove(callback)

    def get_min_notional(self):
        return None

    def handle_termination_checkpoint(self):
        pass

    def emit_audit_event(self, **kwargs):
        return True

    def get_account_assets(self):
        position = Position(
            symbol=self.symbol,
            direction=PositionDirection.LONG,
            volume=self.current,
            available_volume=self.available,
            market_value=None,
        )
        return UnifiedAccountAssets(available_cash=15000, total_asset=15000, market_value=None, positions=[position])

    def get_current_volume(self, assets):
        return assets.positions[0].volume

    def get_market_data(self):
        fields = {
            "symbol": self.symbol,
            "last_price": 10.2,
            "volume": 0,
            "timestamp": int(self.time() * 1000),
            "update_time": self.now.isoformat(),
        }
        return UnifiedPriceData(**fields, bids=[(10.19, 1000)], asks=[(10.20, 1000)])

    def place_order(
        self, direction, order_type, volume, price, *, market_data, market_data_purpose=None, trade_rule=None
    ):
        assert market_data is not None
        order = UnifiedOrder.create(
            order_id=str(len(self.orders) + 1),
            symbol=self.symbol,
            direction=direction.value,
            order_type=order_type.value,
            volume=volume,
            price=price,
            channel_type=self.channel_type,
        )
        self.orders.append(order)
        return order


def run(executor, target, params):
    previous = get_default_clock()
    set_default_clock(executor)
    try:
        result = prev_close_auction(executor, AlgorithmInput(executor.symbol, target, {}, params))
        assert not executor.callbacks and not executor.trade_callbacks
        return result
    finally:
        set_default_clock(previous)


class AuctionReferenceApi:
    def __init__(self, previous_close):
        self.previous_close = previous_close

    def get_history_instruments(self, *, symbols, start_date, end_date, fields, df):
        assert symbols == "SHSE.600000"
        assert start_date == end_date == TRADING_DAY.isoformat()
        assert "pre_close" in fields and not df
        return [
            {
                "symbol": symbols,
                "trade_date": TRADING_DAY,
                "pre_close": self.previous_close,
                "lower_limit": 9,
                "upper_limit": 11,
                "price_tick": 0.01,
                "is_suspended": False,
                "sec_type": 1,
            }
        ]


@pytest.mark.parametrize(
    ("time", "current", "target", "settings", "previous_close", "limit"),
    [
        (at(9, 15), 0, 1000, {}, 10, 10.20),
        (at(9, 21), 0, 1000, {"offset_pct": 15}, 10, 11.00),
        (at(14, 57), 0, 1000, {"offset_pct": 1.25}, 10.01, 10.13),
        (at(14, 57), 1000, 0, {"offset_pct": 1.25}, 10.01, 9.89),
        (at(14, 57), 1000, 0, {"offset_pct": 15}, 10, 9.00),
        (at(14, 57), 0, 1000, {}, None, None),
    ],
)
def test_previous_close_auction(monkeypatch, time, current, target, settings, previous_close, limit):
    api = AuctionReferenceApi(previous_close)

    def with_replay_api(*args, **kwargs):
        return load_percent_limit(*args, **kwargs, api=api)

    monkeypatch.setattr(percent_module, "load_percent_limit", with_replay_api)
    executor = OrderReplay(time, current=current)
    params = _parse_algorithm_params_with_metadata({"params": settings}, "PREV-CLOSE-AUCTION")["params"]
    result = run(executor, target, params)

    if limit is None:
        assert result.status == ExecutionStatus.BLOCKED
        assert not executor.orders
        return

    assert result.status == ExecutionStatus.PARTIAL
    assert result.final_volume is None
    (order,) = executor.orders
    assert order.direction == (OrderDirection.BUY if target > current else OrderDirection.SELL)
    assert order.order_type == OrderType.LIMIT
    assert order.volume == abs(target - current)
    assert order.price == limit
    assert result.memory["auction"]["offset_pct"] == params.offset_pct


@pytest.mark.parametrize("time", [at(9, 30), at(14, 57)])
def test_previous_close_auction_requires_an_authorized_auction(time):
    executor = OrderReplay(time)
    if time == at(14, 57):
        executor.audit_context.clear()
    result = run(executor, 1000, PrevCloseAuctionParams())
    assert result.status == ExecutionStatus.BLOCKED
    assert not executor.orders


def test_previous_close_auction_rejects_negative_offset():
    with pytest.raises(AlgorithmParamsError, match="offset_pct"):
        _parse_algorithm_params_with_metadata({"params": {"offset_pct": -2}}, "PREV-CLOSE-AUCTION")
