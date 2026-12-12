"""首单复用持仓时仍须遵守委托终态和成交回报边界。"""

from datetime import datetime
from types import SimpleNamespace

import pytest
from openctp_ctp import thosttraderapi as td

from axile.executor.models.unified_input import UnifiedStandardInput
from axile.executor.models.unified_order import OrderDirection, OrderType
from tests.unit.executor.ctp._quote_test_support import fresh_quote
from tests.unit.executor.ctp.test_requests import _SHANGHAI, _at_clock, _submit_point_executor, config  # noqa: F401


@pytest.fixture
def market(config, monkeypatch):  # noqa: F811
    owner = _submit_point_executor(config)
    owner.account_orders.replace([], owner.account_orders.begin_sync())
    _at_clock(monkeypatch, datetime(2026, 8, 24, 21, 29, tzinfo=_SHANGHAI))
    symbol = "ag2612"
    owner._instruments[symbol].VolumeMultiple = 15
    case = SimpleNamespace(owner=owner, calls=[], volume=0, other_volume=0, symbol=symbol)

    def query(name, req, **kwargs):
        case.calls.append(name)
        if name == "ReqQryTradingAccount":
            return [SimpleNamespace(Available=90000, Balance=100000)]
        if name == "ReqQryInvestorPosition":
            if getattr(case, "fail_final", False) and case.calls.count("ReqOrderInsert") == 2:
                raise RuntimeError("柜台最终持仓查询失败")
            return [
                SimpleNamespace(
                    InstrumentID=instrument,
                    PosiDirection=td.THOST_FTDC_PD_Long,
                    Position=volume,
                    YdPosition=volume,
                    TodayPosition=0,
                )
                for instrument, volume in [
                    (case.symbol, case.volume),
                    (getattr(case, "other_symbol", "bu2612"), case.other_volume),
                ]
                if volume
            ]
        if name == "ReqQryOrder":
            return []
        raise AssertionError(name)

    monkeypatch.setattr(owner, "_query", query)
    monkeypatch.setattr(owner, "initialize_websocket", lambda symbols: None)
    monkeypatch.setattr(owner, "_position_valuation_quotes", lambda positions: (owner._quotes, {}))
    return case


@pytest.mark.parametrize(
    ("start", "target", "other", "stale"),
    [
        (0, 1, 0, False),
        (1, 0, 0, False),
        (3, 1, 0, False),
        (0, 1, 1, False),
        (1, 0, 1, False),
        (1, 0, 1, True),
        (1, 0, 1, "fail_final"),
    ],
)
def test_first_single_maker_order_uses_one_account_observation(market, start, target, other, stale, monkeypatch):
    owner, symbol = market.owner, market.symbol
    if start == 3 or other:
        symbol = market.symbol = "c2703"
        owner._instruments[symbol] = SimpleNamespace(
            ExchangeID="DCE", ProductID="c", PriceTick=1, VolumeMultiple=10, ProductClass=td.THOST_FTDC_PC_Futures
        )
        owner._quotes[symbol] = fresh_quote(symbol, owner._trading_day)
        owner._subscription_acks.add(symbol)
    other_symbol = market.other_symbol = "m2705"
    owner._instruments[other_symbol] = SimpleNamespace(
        ExchangeID="DCE", ProductID="m", PriceTick=1, VolumeMultiple=10, ProductClass=td.THOST_FTDC_PC_Futures
    )
    owner._quotes[other_symbol] = fresh_quote(other_symbol, owner._trading_day)
    owner._subscription_acks.add(other_symbol)
    market.fail_final = stale == "fail_final"
    market.volume = start
    owner.set_audit_context({"execution_id": "E", "trigger_source": "portfolio_calculation"})
    owner.get_account_assets()
    owner.set_audit_context({"execution_id": "E", "trigger_source": "trade"})
    monkeypatch.setattr(owner, "_extend_execution_catalog", lambda *args, **kwargs: False)
    command = UnifiedStandardInput(
        channel_type=owner.channel_type,
        account_config=owner.account_config,
        target_mode="quantity",
        curr_target={symbol: target, other_symbol: other},
        algorithm={"method": "SINGLE-MAKER"},
    )

    def fill(req, _rid):
        market.calls.append("ReqOrderInsert")
        if req.InstrumentID == symbol:
            if stale is not True:
                market.volume += 1 if target > start else -1
        else:
            market.other_volume += 1
        row = SimpleNamespace(
            TradingDay=owner._trading_day,
            InstrumentID=req.InstrumentID,
            FrontID=owner._front_id,
            SessionID=owner._session_id,
            OrderRef=req.OrderRef,
            ExchangeID=owner._instruments[req.InstrumentID].ExchangeID,
            OrderSysID=req.OrderRef,
            Direction=req.Direction,
            OrderPriceType=req.OrderPriceType,
            LimitPrice=req.LimitPrice,
            VolumeTotalOriginal=req.VolumeTotalOriginal,
            VolumeTraded=1,
            OrderStatus=td.THOST_FTDC_OST_AllTraded
            if req.InstrumentID != symbol or market.volume == target
            else td.THOST_FTDC_OST_Canceled,
            CombOffsetFlag=req.CombOffsetFlag,
        )
        owner._on_order(row)
        owner._on_trade(
            SimpleNamespace(
                **vars(row), TradeID=req.OrderRef, OffsetFlag=req.CombOffsetFlag, Price=req.LimitPrice, Volume=1
            )
        )
        return 0

    projected = []
    read = owner.get_account_assets

    def record_assets(**kwargs):
        assets = read(**kwargs)
        if assets.source == "ctp_local_positions":
            projected.append((owner.get_current_volume(symbol, assets), owner.get_current_volume(other_symbol, assets)))
        return assets

    monkeypatch.setattr(owner, "get_account_assets", record_assets)
    owner._trader_api.ReqOrderInsert.side_effect = fill
    output = owner._execution_engine().run(command)
    if market.fail_final:
        expected = {symbol: 0, other_symbol: 1}
        assert owner.pending_positions == expected
        assert all(output.symbol_results[key].position_confirmed is False for key in expected)
        assert market.calls.count("ReqOrderInsert") == 2
        market.fail_final = False
        market.volume = 1
        blocked = owner._execution_engine().run(command)
        assert blocked.symbol_results[symbol].status == "BLOCKED"
        assert market.calls.count("ReqOrderInsert") == 2
        market.volume = 0
        owner._execution_engine().run(command)
        assert not owner.pending_positions
        assert market.calls.count("ReqOrderInsert") == 2
        return
    if stale:
        assert output.symbol_results[symbol].position_confirmed is False
        assert output.symbol_results[other_symbol].status == "SUCCEEDED"
        assert market.calls.count("ReqOrderInsert") == 2
        return
    assert output.success, (output.error, output.symbol_results)
    assert market.calls[:3] == ["ReqQryTradingAccount", "ReqQryInvestorPosition", "ReqOrderInsert"]
    assert market.calls.count("ReqOrderInsert") == abs(target - start) + other
    assert "ReqQryOrder" not in market.calls
    result = output.symbol_results[symbol]
    second = output.symbol_results[other_symbol]
    assert second.final_volume == other
    assert second.status == ("SUCCEEDED" if other else "NOOP")
    assert result.final_volume == target
    assert len(result.trades) == abs(target - start)
    if other:
        first = market.calls.index("ReqOrderInsert")
        last = len(market.calls) - 1 - market.calls[::-1].index("ReqOrderInsert")
        assert market.calls[last + 1 :] == ["ReqQryTradingAccount", "ReqQryInvestorPosition"]
        assert market.calls.count("ReqQryInvestorPosition") == 2
        if start:
            assert (0, 0) in projected
            assert "ReqQryTradingAccount" in market.calls[first + 1 : last]
        return
    assert market.calls[3:] == ["ReqOrderInsert"] * (abs(target - start) - 1) + [
        "ReqQryTradingAccount",
        "ReqQryInvestorPosition",
    ]


@pytest.mark.parametrize("event", ["trade_during_query", "active_order", "disconnect", "book_invalid"])
def test_position_baseline_requires_uninterrupted_idle_account(market, monkeypatch, event):
    owner = market.owner
    engine = owner._execution_engine()
    if event == "trade_during_query":
        owner._on_order(
            SimpleNamespace(
                InstrumentID=market.symbol,
                OrderRef="15",
                OrderSysID="late",
                ExchangeID="SHFE",
                VolumeTraded=1,
                VolumeTotalOriginal=1,
                OrderStatus=td.THOST_FTDC_OST_AllTraded,
            )
        )
        read = owner._query

        def read_with_trade(name, req, **kwargs):
            if name == "ReqQryInvestorPosition":
                owner._on_trade(
                    SimpleNamespace(
                        TradingDay=owner._trading_day,
                        InstrumentID=market.symbol,
                        ExchangeID="SHFE",
                        OrderSysID="late",
                        TradeID="T2",
                        Volume=1,
                        Price=9000,
                    )
                )
            return read(name, req, **kwargs)

        monkeypatch.setattr(owner, "_query", read_with_trade)
    engine._read_execution_account_assets(initial=True)
    if event == "active_order":
        owner._on_order(
            SimpleNamespace(
                InstrumentID=market.symbol,
                OrderRef="15",
                OrderSysID="15",
                ExchangeID="SHFE",
                VolumeTotalOriginal=1,
                OrderStatus=td.THOST_FTDC_OST_NoTradeQueueing,
            )
        )
    elif event == "disconnect":
        owner._trader_connected = False
    elif event == "book_invalid":
        owner.account_orders.invalidate("恢复中")
    assert engine._cached_position_assets() is None
    if event != "disconnect":
        market.volume = 1
        session = engine._create_symbol_session(market.symbol, None)
        session.cached_position_assets = engine._cached_position_assets
        assert session.get_current_volume(session.get_account_assets()) == 1
        assert market.calls.count("ReqQryInvestorPosition") == 2


@pytest.mark.parametrize("delivery", ["callback", "query"])
def test_local_insert_waits_for_return_before_trusting_empty_order_book(market, monkeypatch, delivery):
    owner = market.owner
    order = owner._place_order_impl(market.symbol, OrderDirection.BUY, OrderType.LIMIT, 1, 9000, offset_flag="open")
    engine = owner._execution_engine()
    engine._read_execution_account_assets(initial=True)
    assert engine._cached_position_assets() is None
    row = SimpleNamespace(
        InstrumentID=market.symbol,
        OrderRef=order.extra["order_ref"],
        OrderSysID="21",
        ExchangeID="SHFE",
        VolumeTotalOriginal=1,
        VolumeTraded=1,
        OrderStatus=td.THOST_FTDC_OST_AllTraded,
    )
    if delivery == "callback":
        owner._on_order(row)
    else:
        with monkeypatch.context() as patch:
            patch.setattr(owner, "_query", lambda *args, **kwargs: [row])
            assert owner.get_pending_orders() == []
    assert engine._cached_position_assets() is None
    before = list(market.calls)
    assert owner.reconcile_terminal_order(market.symbol, order.order_id).filled_volume == 1
    assert market.calls == before
    assert owner.reconcile_terminal_order(market.symbol, "missing") is None
    assert market.calls == [*before, "ReqQryOrder"]
    engine._read_execution_account_assets(initial=True)
    assert engine._cached_position_assets() is not None


def test_unknown_native_status_requires_broker_reconciliation(market, monkeypatch):
    owner = market.owner
    row = SimpleNamespace(InstrumentID=market.symbol, OrderRef="15", OrderStatus="?")
    owner._on_order(row)
    engine = owner._execution_engine()
    engine._read_execution_account_assets(initial=True)
    assert engine._cached_position_assets() is None
    calls = []

    def orders(name, req, **kwargs):
        calls.append(name)
        return [row]

    monkeypatch.setattr(owner, "_query", orders)
    (pending,) = owner.get_pending_orders()
    assert not pending.is_completed()
    assert owner.reconcile_terminal_order(market.symbol, pending.order_id) is None
    assert calls == ["ReqQryOrder", "ReqQryOrder"]


def test_custom_algorithm_reads_fresh_cash_even_with_builtin_name(market, monkeypatch):
    from axile.executor.algorithms.core.base import AlgorithmInput
    from axile.executor.models.execution_result import AlgorithmResult

    engine = market.owner._execution_engine()
    engine._read_execution_account_assets(initial=True)
    assert engine._cached_position_assets() is not None
    session = engine._create_symbol_session(market.symbol, None)

    def custom(executor, inputs):
        executor.get_account_assets()
        return AlgorithmResult(symbol=inputs.symbol)

    monkeypatch.setattr("axile.executor.execution_engine.resolve_algorithm", lambda *_: custom)
    engine._run_algorithm_with_session(
        session, "SINGLE-MAKER", AlgorithmInput(symbol=market.symbol, target_volume=0, trade_rule={})
    )
    assert market.calls.count("ReqQryTradingAccount") == 2


def test_settlement_reads_broker_with_valid_preorder_snapshot(market):
    from axile.executor.algorithms.utils.final_position import read_final_position

    engine = market.owner._execution_engine()
    engine._read_execution_account_assets(initial=True)
    session = engine._create_symbol_session(market.symbol, None)
    session.cached_position_assets = engine._cached_position_assets
    session.get_account_assets()
    assert market.calls.count("ReqQryTradingAccount") == 1
    assets, _, error = read_final_position(session, session.get_current_volume)
    assert error is None and assets.available_cash == 90000
    assert market.calls.count("ReqQryTradingAccount") == 2


@pytest.mark.parametrize("change", ["new_execution", "order_return"])
def test_planning_requeries_when_portfolio_snapshot_is_obsolete(market, change):
    owner = market.owner
    owner.set_audit_context({"execution_id": "E", "trigger_source": "portfolio_calculation"})
    owner.get_account_assets()
    if change == "order_return":
        owner._on_order(
            SimpleNamespace(InstrumentID=market.symbol, OrderRef="18", OrderStatus=td.THOST_FTDC_OST_Canceled)
        )
    owner.set_audit_context({"execution_id": "F" if change == "new_execution" else "E"})
    owner._execution_engine()._read_execution_account_assets(initial=True)
    assert market.calls.count("ReqQryTradingAccount") == 2


@pytest.mark.parametrize("delivery", ["missing", "late_fill", "restart"])
def test_uncertain_send_does_not_repeat_native_insert(market, monkeypatch, native_database, delivery):
    from axile.server.order_submissions import create_order_submission_recorder
    from tests.conftest import native_store_call
    from tests.unit.server._business_facts_test_support import seed_account

    owner = market.owner
    seed_account(native_database)
    monkeypatch.setattr("axile.server.order_submissions.submission_database", lambda: str(native_database))
    owner.order_submission_recorder = create_order_submission_recorder(1, source="main_program")
    owner.set_audit_context({"execution_id": "old", "account_id": 1})
    sent = owner._place_order_impl(market.symbol, OrderDirection.BUY, OrderType.LIMIT, 1, 3037, offset_flag="open")
    command = UnifiedStandardInput(
        channel_type=owner.channel_type,
        account_config=owner.account_config,
        target_mode="quantity",
        curr_target={market.symbol: 1},
        algorithm={"method": "SINGLE-MAKER"},
    )
    if delivery == "restart":
        # 新执行器没有旧进程的订单表，仅从服务数据库接收待核对订单。
        replacement = _submit_point_executor(owner.account_config)
        replacement._instruments = owner._instruments
        replacement.account_orders.replace([], replacement.account_orders.begin_sync())
        monkeypatch.setattr(replacement, "_query", owner._query)
        monkeypatch.setattr(replacement, "initialize_websocket", lambda symbols: None)
        command.extra["pending_order_terminals"] = native_store_call(
            native_database, "execution_read", {"op": "pending_order_terminals", "account_id": 1}
        )
        assert command.extra["pending_order_terminals"][0]["pending"] == {sent.order_id: None}
        result = replacement._execution_engine().run(command)
        assert result.status == "BLOCKED"
        replacement._trader_api.ReqOrderInsert.assert_not_called()
    else:
        if delivery == "late_fill":
            query = owner._query

            def delayed(name, req, **kwargs):
                if name == "ReqQryOrder":
                    market.volume = 1
                    owner._on_order(
                        SimpleNamespace(
                            InstrumentID=market.symbol,
                            OrderRef=sent.extra["order_ref"],
                            ExchangeID="SHFE",
                            OrderSysID="21",
                            VolumeTotalOriginal=1,
                            VolumeTraded=1,
                            OrderStatus=td.THOST_FTDC_OST_AllTraded,
                        )
                    )
                return query(name, req, **kwargs)

            monkeypatch.setattr(owner, "_query", delayed)
        with pytest.raises(RuntimeError, match="已阻断本次下单"):
            owner._execution_engine().run(command)
        assert "ReqQryOrder" in market.calls
    owner._trader_api.ReqOrderInsert.assert_called_once()


@pytest.mark.parametrize("case", ["active", "unconfirmed", "missing"])
def test_resting_open_recovered_by_fresh_session(market, monkeypatch, native_database, case):
    """新会话查询并撤回旧单，核对成功后才重报。"""
    from axile.common.serialization import to_payload
    from axile.server.execution_audit import build_execution_event
    from tests.conftest import native_store_call
    from tests.unit.server._business_facts_test_support import seed_account

    seed_account(native_database)
    first, symbol = market.owner, market.symbol
    first._front_id, first._session_id = 1, 2

    def append_event(**kwargs):
        return native_store_call(
            native_database, "append_execution_event", to_payload(build_execution_event(**kwargs), mode="json")
        )

    def run(owner, execution_id):
        context = {"execution_id": execution_id, "account_id": 1, "algorithm": "PERSISTENT-MAKER"}
        owner.set_audit_context(context)
        owner.set_audit_sink(SimpleNamespace(append_event=append_event))
        monkeypatch.setattr(owner, "_extend_execution_catalog", lambda *args, **kwargs: False)
        pending = native_store_call(
            native_database, "execution_read", {"op": "pending_order_terminals", "account_id": 1}
        )
        return (
            owner._execution_engine()
            .run(
                UnifiedStandardInput(
                    channel_type=owner.channel_type,
                    account_config=owner.account_config,
                    target_mode="quantity",
                    curr_target={symbol: 3},
                    algorithm={"method": "PERSISTENT-MAKER"},
                    extra={"audit": context, "pending_order_terminals": pending},
                )
            )
            .symbol_results[symbol]
        )

    placed = run(first, "original")
    assert placed.reason_code == "COMMON.ORDER.RESTING", placed
    req = first._trader_api.ReqOrderInsert.call_args.args[0]
    assert req.CombOffsetFlag == td.THOST_FTDC_OF_Open
    row = SimpleNamespace(
        TradingDay=first._trading_day,
        InstrumentID=symbol,
        FrontID=1,
        SessionID=2,
        OrderRef=req.OrderRef,
        ExchangeID="SHFE",
        OrderSysID="23",
        Direction=req.Direction,
        OrderPriceType=req.OrderPriceType,
        LimitPrice=req.LimitPrice,
        VolumeTotalOriginal=3,
        VolumeTraded=0,
        OrderStatus=td.THOST_FTDC_OST_NoTradeQueueing,
        CombOffsetFlag=req.CombOffsetFlag,
    )
    second = _submit_point_executor(first.account_config)
    second._instruments = first._instruments
    second.account_orders.replace([], second.account_orders.begin_sync())

    def query(name, req, **kwargs):
        if name == "ReqQryOrder":
            return [] if case == "missing" else [row]
        return first._query(name, req, **kwargs)

    monkeypatch.setattr(second, "_query", query)
    monkeypatch.setattr(second, "initialize_websocket", lambda symbols: None)
    monkeypatch.setattr(second, "_position_valuation_quotes", lambda positions: (second._quotes, {}))

    def cancel(*args):
        row.OrderStatus = td.THOST_FTDC_OST_Canceled
        return 0

    second._trader_api.ReqOrderAction.side_effect = cancel
    if case == "missing":
        assert run(second, "following").reason_code == "COMMON.ORDER.TERMINAL_UNCONFIRMED"
        second._trader_api.ReqOrderAction.assert_not_called()
        second._trader_api.ReqOrderInsert.assert_not_called()
        return

    if case == "unconfirmed":
        from axile.executor.ctp.ctp_execute import CtpRequestError

        second._awaiting_order_returns.add("missing")
        with pytest.raises(CtpRequestError, match="missing"):
            run(second, "following")
        second._trader_api.ReqOrderInsert.assert_not_called()
    else:
        result = run(second, "following")
        assert result.orders[0].order_id != placed.orders[0].order_id
        second._trader_api.ReqOrderInsert.assert_called_once()
    second._trader_api.ReqOrderAction.assert_called_once()
    assert row.OrderStatus == td.THOST_FTDC_OST_Canceled


@pytest.mark.parametrize("today", [True, False])
def test_resting_close_uses_ctp_offset(market, monkeypatch, today):
    owner, symbol = market.owner, market.symbol
    market.volume = 3
    query = owner._query

    def positions(name, req, **kwargs):
        rows = query(name, req, **kwargs)
        if name == "ReqQryInvestorPosition" and today:
            rows[0].TodayPosition, rows[0].YdPosition = 3, 0
        return rows

    monkeypatch.setattr(owner, "_query", positions)
    monkeypatch.setattr(owner, "_extend_execution_catalog", lambda *args, **kwargs: False)
    context = {"execution_id": "reduce", "account_id": 1, "algorithm": "PERSISTENT-MAKER"}
    owner.set_audit_context(context)
    owner.set_audit_sink(SimpleNamespace(append_event=lambda **kwargs: True))
    command = UnifiedStandardInput(
        channel_type=owner.channel_type,
        account_config=owner.account_config,
        target_mode="quantity",
        curr_target={symbol: 1},
        algorithm={"method": "PERSISTENT-MAKER"},
        extra={"audit": context},
    )
    result = owner._execution_engine().run(command).symbol_results[symbol]
    assert result.reason_code == "COMMON.ORDER.RESTING", result.error
    req = owner._trader_api.ReqOrderInsert.call_args.args[0]
    assert req.VolumeTotalOriginal == 2
    assert req.CombOffsetFlag == (td.THOST_FTDC_OF_CloseToday if today else td.THOST_FTDC_OF_CloseYesterday)
    owner._trader_api.ReqOrderAction.assert_not_called()
