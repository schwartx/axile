"""保护今昨拆单、发送复核及迟到成交的执行预算。"""

from unittest.mock import Mock

import pytest

from axile.common.trade_channel import TradeChannel
from axile.executor.constants.order_status import OrderStatus
from axile.executor.futures_close_policy import FuturesClosePolicy
from axile.executor.models.unified_account_assets import PositionDirection
from axile.executor.models.unified_input import UnifiedStandardInput
from axile.executor.models.unified_order import TradeRecord, UnifiedOrder
from axile.executor.order_submission_context import validate_order_submission
from tests.trading.test_base_executor_symbol_dispatch import _assets
from tests.trading.test_execution_phase_settlement import SELL, assets, engine, inputs


def fill(book, number, args, offset):
    symbol, direction, kind, volume, price = args
    validate_order_submission()
    order = UnifiedOrder.create(
        str(number), symbol, direction, kind, volume, price, status=OrderStatus.FILLED, filled_volume=volume
    )
    flag = offset.replace("_", "").upper()
    order.offset = flag
    trade = TradeRecord.create(str(number), symbol, order.order_id, trade_price=price, trade_volume=volume)
    assert book.trade(trade, (direction == "BUY", flag), 1, freeze_open=False, require_close_split=True)
    return order


@pytest.mark.parametrize("direction,sign", [(PositionDirection.LONG, 1), (PositionDirection.SHORT, -1)])
def test_mixed_today_yesterday_close_before_crossing_zero(direction, sign):
    held = _assets(positions=[(SELL, 5, direction)])
    e = engine([held])
    owner = e.owner
    owner.channel_type = TradeChannel("ctp")
    owner.futures_exchange = lambda *_: "SHFE"
    owner._futures_close_policy = FuturesClosePolicy()
    owner.get_order_volume_bounds = lambda *_: (1, 2)
    book = owner.account_orders
    position = held.positions[0]
    position.last_price, position.today_volume, position.volume_multiple = 100, 3, 1
    book.remember_assets(held, "offline")
    counter = iter(range(1, 10))
    place = Mock(side_effect=lambda *args, offset_flag, **_: fill(book, next(counter), args, offset_flag))
    owner._place_order_impl = place
    request = UnifiedStandardInput(
        channel_type="ctp", account_config=owner.account_config, curr_target={SELL: -sign * 0.2}
    )
    output = e.run(request)
    assert [c.args[3] for c in place.call_args_list] == [2, 2, 1, 2]
    assert [c.kwargs["offset_flag"] for c in place.call_args_list] == [
        "close_yesterday",
        "close_today",
        "close_today",
        "open",
    ]
    assert output.symbol_results[SELL].success


async def expire(ctx):
    await ctx.submit(price=ctx.quote.ask, deadline=ctx.now + 1)


def delayed_send(e, sent):
    e.clock.sleep(2)
    validate_order_submission()
    sent()


def test_stale_decision_cannot_send_after_admission_delay(monkeypatch):
    e = engine([assets(900)])
    sent = Mock()
    monkeypatch.setattr("axile.executor.execution_engine.resolve_algorithm", lambda *_: expire)
    e.owner._place_order_impl = lambda *_: delayed_send(e, sent)
    output = e.run(inputs(e, buy=False))
    assert not output.symbol_results[SELL].success
    sent.assert_not_called()
