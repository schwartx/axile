"""复用已有账户查询统一阶段与收尾结果，保持各渠道正常调度路径。"""

import json
from dataclasses import replace
from unittest.mock import Mock

import pytest

from axile.common.serialization import copy_data, to_payload
from axile.common.trade_channel import TradeChannel
from axile.executor.algorithms.utils.outcome import TARGET_NOT_REACHED, summarize_outcome
from axile.executor.constants.order_status import OrderStatus
from axile.executor.execution_engine import ExecutionEngine
from axile.executor.models.execution_result import AlgorithmResult, ExecutionStatus
from axile.executor.models.unified_account_assets import PositionDirection
from axile.executor.models.unified_input import UnifiedStandardInput
from axile.executor.models.unified_input_accounts import GMAccountConfig
from axile.executor.models.unified_order import OrderDirection, OrderType, TradeRecord, UnifiedOrder
from axile.executor.session_closed import COMMON_SESSION_CLOSED, SESSION_CLOSED_MESSAGE
from tests.unit.executor.test_base_executor_symbol_dispatch import _assets, _price, _TestExecutor

SELL = "rb2610"
BUY = "ag2612"


def assets(sell=500, buy=0):
    return _assets(
        total_asset=280000,
        positions=[
            (SELL, sell, PositionDirection.LONG),
            (BUY, buy, PositionDirection.LONG),
        ],
    )


def result(
    symbol=SELL,
    start=900,
    observed=500,
    target=500,
    filled=400,
    direction=OrderDirection.SELL,
    status=OrderStatus.FILLED,
    error=None,
):
    order = UnifiedOrder(
        order_id=symbol,
        symbol=symbol,
        direction=direction,
        order_type=OrderType.LIMIT,
        price=100,
        volume=abs(target - start),
        filled_volume=filled,
        status=status,
    )
    return AlgorithmResult(
        **summarize_outcome(start, observed, target, [order], [], explicit_error=error),
        symbol=symbol,
        algorithm="TEST",
        target_volume=target,
        orders=[order],
        memory={"debug": "unchanged"},
    )


def engine(snapshots, channel="ctp"):
    # 验证通用编排契约；各渠道均使用同一个离线替身，不连接柜台。
    owner = _TestExecutor(account_assets_snapshots=snapshots)
    owner.channel_type = TradeChannel(channel)
    owner._normalize_symbol = lambda symbol: symbol
    owner.reconcile_terminal_order = Mock(side_effect=AssertionError("不应新增订单补查"))
    runtime = Mock(memory={})
    runtime.elapsed_seconds.return_value = 1
    runtime.deadline_remaining_seconds.return_value = None
    return ExecutionEngine(owner, runtime)


def inputs(e, buy=True, sell_target=500):
    targets = {SELL: sell_target / 2800}
    if buy:
        targets[BUY] = 0.5
    return UnifiedStandardInput(channel_type="ctp", account_config=e._owner.account_config, curr_target=targets)


def buy_result():
    return result(symbol=BUY, start=0, observed=1400, target=1400, filled=1400, direction=OrderDirection.BUY)


@pytest.mark.parametrize(
    "reference", ["missing", "fresh", "stale", "ahead", "last_only", "invalid_price", "late_order", "closed_symbol"]
)
def test_common_planning_does_not_wait_for_unchanged_quantity_quote(monkeypatch, reference):
    e = engine([assets(sell=900, buy=1), assets(sell=900, buy=1), assets(buy=1)], "external-plugin")
    owner = e._owner
    now = owner.market_data_now()
    order_quote = replace(_price(SELL), timestamp=int(now * 1000))
    reference_age = {"stale": 11_000, "ahead": -65}.get(reference, 1000)
    cached = replace(_price(BUY), timestamp=order_quote.timestamp - reference_age)
    if reference == "last_only":
        cached = replace(cached, bids=[], asks=[])
    if reference == "invalid_price":
        cached = replace(cached, last_price=float("nan"))

    targets = {SELL: 500, BUY: 1}
    closed = "hc2610"
    if reference == "closed_symbol":
        targets[closed] = 1
        closed_quote = replace(_price(closed), timestamp=order_quote.timestamp - 60_000)
        monkeypatch.setattr(owner, "_quotes", {closed: closed_quote}, raising=False)
        monkeypatch.setattr(
            e,
            "_symbol_session_block",
            lambda symbol: (COMMON_SESSION_CLOSED, SESSION_CLOSED_MESSAGE) if symbol == closed else None,
        )

    def planning_quotes(symbols, reference_symbols, capture):
        assert symbols == [SELL]
        assert reference_symbols == tuple(targets)
        market_data = owner.get_market_data(symbols)
        capture(now, {} if reference == "missing" else {BUY: cached})
        return market_data

    def dispatch(tasks):
        assert [task.symbol for task in tasks] == [SELL]
        reduction = result()
        delay = 20_000 if reference == "late_order" else 0
        reduction.first_tick = replace(order_quote, timestamp=order_quote.timestamp + delay)
        return [reduction]

    monkeypatch.setattr(owner, "_get_planning_market_data", planning_quotes)
    monkeypatch.setattr(
        owner,
        "_calculate_quantity_without_market_data",
        lambda target, assets, rule, *, symbol: owner._calculate_generic_sizing(target, 0, assets, rule, symbol=symbol),
    )
    monkeypatch.setattr(e, "_run_prepared_symbol_algorithms", dispatch)

    output = e.run(replace(inputs(e), target_mode="quantity", curr_target=targets))

    if reference == "closed_symbol":
        assert output.symbol_results[closed].reason_code == COMMON_SESSION_CLOSED
        assert output.first_ticks[closed] == closed_quote

    assert owner.market_data_requests == [[SELL]]
    assert output.symbol_results[SELL].status == ExecutionStatus.SUCCEEDED
    noop = output.symbol_results[BUY]
    assert noop.status == ExecutionStatus.NOOP
    assert noop.sizing is not None and noop.sizing.target_quantity == 1
    if reference not in {"missing", "invalid_price"}:
        assert output.extra["replay_reference_quotes"] == {
            BUY: {"price": cached.last_price, "timestamp": cached.timestamp}
        }
        assert noop.sizing.unit_notional == cached.last_price
    else:
        assert "replay_reference_quotes" not in output.extra
        assert noop.sizing.unit_notional == 0


@pytest.mark.parametrize("channel", ["gm", "ctp", "tq", "external-plugin"])
@pytest.mark.parametrize("observed", [500, 900])
def test_two_phase_snapshot_reuse_preserves_normal_query_order(monkeypatch, channel, observed):
    e = engine([assets(sell=900), assets(sell=900), assets(), assets(buy=1400), assets(sell=1)], channel)
    trace = []
    read = e._owner.get_account_assets
    cancel = e._owner.cancel_all_orders
    monkeypatch.setattr(e._owner, "get_account_assets", lambda: trace.append("assets") or read())
    monkeypatch.setattr(e._owner, "cancel_all_orders", lambda: trace.append("cancel") or cancel())
    reduction = result(observed=observed)
    original = to_payload(reduction)
    sizing = []

    def dispatch(tasks):
        trace.append([task.symbol for task in tasks])
        sizing.extend(task.sizing for task in tasks)
        return [reduction] if tasks[0].symbol == SELL else [buy_result()]

    monkeypatch.setattr(e, "_run_prepared_symbol_algorithms", dispatch)
    output = e.run(inputs(e))
    assert trace == ["assets", "cancel", "assets", [SELL], "assets", [BUY], "assets"]
    assert e._owner.account_assets_calls == 4
    assert e._owner.market_data_requests == [[SELL, BUY], [BUY]]
    assert sizing[1].current_quantity == 0 and sizing[1].target_quantity == 1400
    assert output.status == ExecutionStatus.SUCCEEDED
    assert output.symbol_results[SELL].final_volume == 500
    assert output.symbol_results[BUY].final_volume == 1400
    assert output.symbol_results[SELL].account_assets is output.account_assets
    assert output.account_assets.get_position(BUY).volume == 1400
    assert to_payload(reduction) == original
    assert output.symbol_results[SELL].memory == {"debug": "unchanged"}
    assert output.symbol_results[SELL].outcome_reason is None
    e._owner.reconcile_terminal_order.assert_not_called()
    e._runtime.sleep_or_terminate.assert_not_called()
    decision = next(call.kwargs for call in e._runtime.emit_audit_event.call_args_list if call.kwargs["symbol"] == SELL)
    assert decision["details"]["decision"]["status"] == "SUCCEEDED"


def test_old_order_fill_during_cancellation_does_not_invalidate_completed_reduction(monkeypatch):
    e = engine([assets()])
    state = {"sell": 900, "buy": 0}
    read = Mock(side_effect=lambda: assets(**state))
    monkeypatch.setattr(e._owner, "get_account_assets", read)
    monkeypatch.setattr(e._owner, "cancel_all_orders", lambda: state.update(sell=800))
    dispatched = []

    def dispatch(tasks):
        dispatched.append([task.symbol for task in tasks])
        if tasks[0].symbol == SELL:
            state["sell"] = 500
            return [result(start=800, filled=300)]
        state["buy"] = 1400
        return [buy_result()]

    monkeypatch.setattr(e, "_run_prepared_symbol_algorithms", dispatch)
    output = e.run(inputs(e))
    assert dispatched == [[SELL], [BUY]]
    assert output.status == ExecutionStatus.SUCCEEDED
    assert output.account_assets.source == "real"
    assert output.symbol_results[SELL].final_volume == 500
    assert read.call_count == 4


@pytest.mark.parametrize("error", ["报单失败", "撤单失败", "账户控制受限"])
def test_real_error_is_preserved_and_blocks_open_even_when_target_is_reached(monkeypatch, error):
    e = engine([assets(sell=900), assets()])
    reduction = result(observed=900, error=error)
    dispatch = Mock(return_value=[reduction])
    monkeypatch.setattr(e, "_run_prepared_symbol_algorithms", dispatch)
    output = e.run(inputs(e))
    assert dispatch.call_count == 1
    assert output.symbol_results[SELL].status == reduction.status
    assert output.symbol_results[SELL].final_volume == 500
    assert output.symbol_results[SELL].error == error
    assert output.symbol_results[SELL].reason_code == reduction.reason_code
    assert output.symbol_results[BUY].status == ExecutionStatus.BLOCKED
    assert e._owner.account_assets_calls == 3


def test_confirmed_unreached_target_stays_blocked_without_polling(monkeypatch):
    e = engine([assets(sell=900), assets(sell=900), assets(sell=700)])
    reduction = result(observed=900, filled=200, status=OrderStatus.CANCELED)

    def dispatch_reduction(tasks):
        reduction.sizing = tasks[0].sizing
        return [reduction]

    dispatch = Mock(side_effect=dispatch_reduction)
    monkeypatch.setattr(e, "_run_prepared_symbol_algorithms", dispatch)
    output = e.run(inputs(e))
    assert dispatch.call_count == 1
    assert output.symbol_results[SELL].reason_code == TARGET_NOT_REACHED
    assert output.symbol_results[SELL].final_volume == 700
    assert output.symbol_results[BUY].status == ExecutionStatus.BLOCKED
    assert e._owner.account_assets_calls == 3
    e._runtime.sleep_or_terminate.assert_not_called()


def test_unknown_terminal_does_not_erase_another_completed_symbol(monkeypatch):
    e = engine([assets(sell=900, buy=900), assets(sell=900, buy=900), assets(buy=500)])
    unknown = result(status=OrderStatus.UNKNOWN)
    completed = result(symbol=BUY)
    monkeypatch.setattr(e, "_run_prepared_symbol_algorithms", lambda tasks: [unknown, completed])
    request = inputs(e)
    request.curr_target[BUY] = 500 / 2800
    output = e.run(request)
    assert output.status == ExecutionStatus.PARTIAL
    assert output.symbol_results[SELL].error == unknown.error
    assert output.symbol_results[SELL].orders[0].status == OrderStatus.UNKNOWN
    assert output.symbol_results[BUY].status == ExecutionStatus.SUCCEEDED
    assert output.symbol_results[BUY].final_volume == 500
    assert output.account_assets.source == "real"
    assert e._owner.account_assets_calls == 3
    e._owner.reconcile_terminal_order.assert_not_called()


def test_query_failure_preserves_existing_evidence_and_blocks_open(monkeypatch):
    e = engine([assets()])
    read = Mock(side_effect=[assets(sell=900), assets(sell=900), RuntimeError("account query failed")])
    monkeypatch.setattr(e._owner, "get_account_assets", read)
    dispatch = Mock(return_value=[result()])
    monkeypatch.setattr(e, "_run_prepared_symbol_algorithms", dispatch)
    output = e.run(inputs(e))
    assert dispatch.call_count == 1
    assert read.call_count == 3
    assert output.account_assets.source == "unavailable"
    assert output.symbol_results[SELL].final_volume == 500
    assert output.symbol_results[SELL].orders[0].filled_volume == 400
    assert output.symbol_results[BUY].status == ExecutionStatus.BLOCKED
    assert output.error


@pytest.mark.parametrize("invalid", [float("nan"), float("inf"), float("-inf")])
def test_invalid_position_blocks_open_and_preserves_serializable_evidence(monkeypatch, invalid):
    bad = assets()
    bad.positions[0].volume = invalid
    e = engine([assets(sell=900), assets(sell=900), bad])
    reduction = result()
    reduction.trades.append(
        TradeRecord.create(
            trade_id="confirmed-fill",
            symbol=SELL,
            order_id=SELL,
            trade_volume=400,
            trade_price=100,
        )
    )
    original = to_payload(reduction)
    dispatch = Mock(side_effect=[[reduction], [buy_result()]])
    monkeypatch.setattr(e, "_run_prepared_symbol_algorithms", dispatch)

    output = e.run(inputs(e))

    assert dispatch.call_count == 1
    assert output.account_assets.source == "unavailable"
    assert output.symbol_results[BUY].status == ExecutionStatus.BLOCKED
    assert output.symbol_results[BUY].error == "最终持仓尚未确认"
    assert output.symbol_results[SELL].final_volume == 500
    assert output.symbol_results[SELL].orders == reduction.orders
    assert output.symbol_results[SELL].trades == reduction.trades
    assert to_payload(reduction) == original
    assert e._owner.account_assets_calls == 3
    e._runtime.sleep_or_terminate.assert_not_called()
    e._owner.reconcile_terminal_order.assert_not_called()
    json.dumps(to_payload(output, mode="json"), allow_nan=False)


def test_final_snapshot_also_corrects_a_previously_successful_result(monkeypatch):
    e = engine([assets(sell=900), assets()])
    monkeypatch.setattr(e._owner, "_place_order_impl", Mock(side_effect=AssertionError("原本无需下单")))
    output = e.run(inputs(e, buy=False, sell_target=900))
    assert output.status == ExecutionStatus.PARTIAL
    assert output.symbol_results[SELL].final_volume == 500
    assert output.symbol_results[SELL].reason_code == TARGET_NOT_REACHED
    assert e._owner.account_assets_calls == 2


def test_snapshot_does_not_leak_into_a_second_run(monkeypatch):
    e = engine([assets(sell=900), assets(sell=900), assets(), assets(), assets(sell=900)])

    def dispatch(tasks):
        if not tasks:
            return []
        if tasks[0].algorithm_input.target_volume == 500:
            return [result()]
        return [result(start=500, observed=900, target=900, direction=OrderDirection.BUY)]

    monkeypatch.setattr(e, "_run_prepared_symbol_algorithms", dispatch)
    assert e.run(inputs(e, buy=False)).symbol_results[SELL].final_volume == 500
    output = e.run(inputs(e, buy=False, sell_target=900))
    assert output.status == ExecutionStatus.SUCCEEDED
    assert output.symbol_results[SELL].final_volume == 900
    assert e._owner.account_assets_calls == 5


def test_direct_quantity_survives_equity_change_between_phases(monkeypatch):
    after_reduce = assets()
    after_reduce.total_asset = 560_000
    final = assets(buy=7.5)
    final.total_asset = 560_000
    e = engine([assets(sell=900), assets(sell=900), after_reduce, final])
    planned = []

    def dispatch(tasks):
        planned.extend(tasks)
        if tasks[0].symbol == SELL:
            return [result()]
        return [result(symbol=BUY, start=0, observed=7.5, target=7.5, filled=7.5, direction=OrderDirection.BUY)]

    monkeypatch.setattr(e, "_run_prepared_symbol_algorithms", dispatch)
    request = copy_data(inputs(e), update={"target_mode": "quantity", "curr_target": {SELL: 500.0, BUY: 7.5}})
    output = e.run(request)
    assert [task.algorithm_input.target_volume for task in planned] == [500, 7.5]
    assert all(task.sizing.sizing_mode == "quantity" for task in planned)
    assert output.status == ExecutionStatus.SUCCEEDED


@pytest.mark.parametrize("channel", ["gm", "ctp"])
@pytest.mark.parametrize("settled", [True, False])
def test_full_buy_fills_complete_without_waiting_for_account_snapshot(monkeypatch, channel, settled):
    before = assets(sell=0, buy=0)
    after = assets(sell=500, buy=1400) if settled else before
    e = engine([before, after], channel)

    def dispatch(tasks):
        rows = []
        for task in tasks:
            target = task.algorithm_input.target_volume
            row = result(
                symbol=task.symbol, start=0, observed=0, target=target, filled=target, direction=OrderDirection.BUY
            )
            row.sizing = task.sizing
            rows.append(row)
        return rows

    monkeypatch.setattr(e, "_run_prepared_symbol_algorithms", dispatch)
    account_config = e._owner.account_config
    if channel == "gm":
        account_config = GMAccountConfig(
            connection_mode="service", account_id="test-account", token="test-token", serv_addr="localhost:7001"
        )
    request = UnifiedStandardInput(
        channel_type=TradeChannel(channel),
        account_config=account_config,
        target_mode="quantity",
        curr_target={SELL: 500, BUY: 1400},
    )
    output = e.run(request)

    delays = [call.args[0] for call in e._runtime.sleep_or_terminate.call_args_list]
    assert delays == []
    assert e._owner.account_assets_calls == 2
    assert output.status == ExecutionStatus.SUCCEEDED
    assert output.error is None
    for symbol, target in [(SELL, 500), (BUY, 1400)]:
        row = output.symbol_results[symbol]
        assert row.orders[0].filled_volume == target
        assert row.final_volume == (target if settled else None)
        assert row.reason_code is None
        assert row.expected_volume == target
        assert row.position_confirmed is settled
    e._owner.reconcile_terminal_order.assert_not_called()


@pytest.mark.parametrize("settled", [True, False])
def test_confirm_reduction_before_opening_without_reusing_stale_position(monkeypatch, settled):
    before = assets(sell=900)
    after = assets() if settled else before
    e = engine([before, before, after, assets(buy=1400)], channel="gm")
    if not settled:
        e._runtime.deadline_remaining_seconds.return_value = 0.25
    dispatched = []

    def dispatch(tasks):
        task = tasks[0]
        dispatched.append(task.symbol)
        row = result(observed=900) if task.symbol == SELL else buy_result()
        row.sizing = task.sizing
        return [row]

    monkeypatch.setattr(e, "_run_prepared_symbol_algorithms", dispatch)
    output = e.run(inputs(e))

    assert dispatched == ([SELL, BUY] if settled else [SELL])
    assert output.symbol_results[SELL].final_volume == (500 if settled else None)
    assert output.symbol_results[BUY].status == (ExecutionStatus.SUCCEEDED if settled else ExecutionStatus.BLOCKED)
    if settled:
        e._runtime.sleep_or_terminate.assert_not_called()
    else:
        assert output.symbol_results[SELL].status == ExecutionStatus.SUCCEEDED
        assert output.symbol_results[SELL].position_confirmed is False
        assert "持仓尚待核对" in output.symbol_results[BUY].error
        e._runtime.sleep_or_terminate.assert_not_called()


def test_phase_two_does_not_open_if_position_checkpoint_cannot_be_saved(monkeypatch):
    before = assets(sell=900)
    e = engine([before, before, assets(sell=500)], channel="gm")
    e._runtime.emit_audit_artifact.return_value = False
    dispatch = Mock(return_value=[result(observed=500)])
    monkeypatch.setattr(e, "_run_prepared_symbol_algorithms", dispatch)

    output = e.run(inputs(e))

    assert e._owner.account_assets_calls == 2
    assert output.symbol_results[SELL].position_confirmed is False
    assert output.symbol_results[BUY].status == ExecutionStatus.BLOCKED
    assert "保存失败" in output.symbol_results[BUY].error
    dispatch.assert_called_once()


@pytest.mark.parametrize("restored", [False, True])
def test_unconfirmed_fills_block_next_execution_until_snapshot_matches(monkeypatch, restored):
    before = assets(sell=0)
    e = engine([before, before, before, assets(sell=500), assets(sell=500)])
    filled = result(start=0, observed=0, target=500, filled=500, direction=OrderDirection.BUY)
    dispatch = Mock(side_effect=lambda tasks: [filled] if tasks else [])
    monkeypatch.setattr(e, "_run_prepared_symbol_algorithms", dispatch)
    request = inputs(e, buy=False)
    first = e.run(request)
    assert first.status == ExecutionStatus.SUCCEEDED
    assert first.symbol_results[SELL].position_confirmed is False
    if restored:
        e._owner.pending_positions.clear()
        request.extra["pending_positions"] = {SELL: 500}
    second = e.run(request)
    assert second.status == ExecutionStatus.BLOCKED
    assert second.symbol_results[SELL].expected_volume == 500
    assert sum(bool(call.args[0]) for call in dispatch.call_args_list) == 1
    third = e.run(request)
    assert third.status == ExecutionStatus.NOOP
    assert third.symbol_results[SELL].position_confirmed is True
    assert not e._owner.pending_positions
    assert sum(bool(call.args[0]) for call in dispatch.call_args_list) == 1


def test_actual_algorithm_start_overrides_planning_position(monkeypatch):
    e = engine([assets(sell=900), assets(sell=800), assets(sell=800)])
    fill = result(start=800, observed=800, target=500, filled=300)

    def dispatch(tasks):
        if not tasks:
            return []
        fill.sizing = tasks[0].sizing
        return [fill]

    monkeypatch.setattr(e, "_run_prepared_symbol_algorithms", dispatch)
    output = e.run(inputs(e, buy=False))
    assert output.status == ExecutionStatus.SUCCEEDED
    assert output.symbol_results[SELL].sizing.current_quantity == 900
    assert output.symbol_results[SELL].start_volume == 800
    assert output.symbol_results[SELL].expected_volume == 500
    assert output.symbol_results[SELL].position_confirmed is False


def test_final_query_failure_does_not_replace_execution_error(monkeypatch):
    e = engine([assets(sell=900)])
    monkeypatch.setattr(
        e._owner,
        "get_account_assets",
        Mock(side_effect=[assets(sell=900), assets(sell=900), RuntimeError("query failed")]),
    )
    monkeypatch.setattr(e, "_run_prepared_symbol_algorithms", lambda tasks: [result(error="撤单失败")] if tasks else [])
    output = e.run(inputs(e, buy=False))
    assert output.status == ExecutionStatus.PARTIAL
    assert output.error == "撤单失败"
    assert output.symbol_results[SELL].error == "撤单失败"
