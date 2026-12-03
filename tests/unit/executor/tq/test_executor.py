from __future__ import annotations

import asyncio
from collections.abc import Coroutine
from concurrent.futures import ThreadPoolExecutor
from dataclasses import replace
from datetime import date, timedelta
from threading import Event
from types import SimpleNamespace
from typing import Any
from unittest.mock import Mock

import pytest

from axile.executor.algorithms.utils.clock import clock_now
from axile.executor.algorithms.utils.order_tracker import OrderTracker
from axile.executor.execution_session import ExecutionSession
from axile.executor.instrument_catalog import InstrumentCatalog, LocalInstrumentCatalogProvider
from axile.executor.instrument_catalog_records import Instrument
from axile.executor.models.execution_result import AlgorithmResult, ExecutionStatus
from axile.executor.models.unified_account_assets import UnifiedAccountAssets
from axile.executor.models.unified_input import TQAccountConfig, UnifiedStandardInput
from axile.executor.models.unified_order import OrderDirection, OrderType
from axile.executor.termination import ExecutionTerminated
from axile.executor.tq import TQExecutor
from axile.executor.tq.tq_execute import TQTradingTimeCheck, TQTradingTimeStatus
from tests.unit.executor.tq._catalog_test_support import CatalogApiMixin


def test_injected_catalog_registers_existing_tq_connection_once(executor, monkeypatch):
    instance, _ = executor
    original = instance._instrument_provider
    catalog = InstrumentCatalog()
    provider = LocalInstrumentCatalogProvider(catalog)
    bind = Mock(wraps=provider.bind)
    monkeypatch.setattr(provider, "bind", bind)
    instance.set_instrument_catalog_provider(provider)
    instance.set_instrument_catalog_provider(provider)
    bind.assert_called_once()
    assert original.catalog.status()["sources"] == 0
    assert catalog.status()["sources"] == 1
    assert provider.ensure(["SHFE.rb2610"])["SHFE.rb2610"].multiplier is None


def test_reconcile_terminal_order_requires_matching_actual_terminal(executor, monkeypatch):
    instance, api = executor
    assert instance.reconcile_terminal_order("rb2610", "o1") is None
    api.order.update(status="FINISHED", volume_left=1)
    runtime = instance._require_runtime()
    call = Mock(wraps=runtime.call)
    monkeypatch.setattr(runtime, "call", call)
    session = ExecutionSession(owner=instance, symbol="rb2610")
    actual = session.reconcile_terminal_order("rb2610", "o1", timeout=0.5)
    assert call.call_args.kwargs == {"timeout": 0.5, "read_only": True}
    assert actual is not None and actual.status == "已撤销" and actual.filled_volume == 1
    assert instance.reconcile_terminal_order("rb2610", "missing") is None
    assert instance.reconcile_terminal_order("ag2612", "o1") is None


def test_first_cancellation_query_stops_at_execution_deadline(executor, monkeypatch):
    owner, api = executor
    runtime = owner.prepare_execution_runtime()
    session = ExecutionSession(owner=owner, symbol="rb2610", runtime=runtime)
    tracker = OrderTracker(session)
    order = session.get_pending_orders()[0]
    tracker.add_order(order)
    sdk = owner._require_runtime()
    call = sdk.call
    started, release = Event(), Event()

    def delayed_call(operation, **kwargs):
        def delayed(api):
            started.set()
            release.wait(2)
            return operation(api)

        return call(delayed, **kwargs)

    monkeypatch.setattr(sdk, "call", delayed_call)
    runtime.reset_for_execute(execution_timeout=1)
    with ThreadPoolExecutor(max_workers=1) as pool:
        future = pool.submit(tracker.wait_for_completion, timeout=0, settle_on_timeout=True)
        try:
            assert started.wait(0.5)
            with pytest.raises(ExecutionTerminated) as stopped:
                future.result(timeout=1.5)
        finally:
            release.set()

    assert stopped.value.trigger == "timeout"
    assert stopped.value.cancel_unconfirmed
    assert set(stopped.value.cancel_details) == {f"{order.symbol}:{order.order_id}"}
    assert api.canceled == []
    assert call(lambda _api: "ready") == "ready"


def test_unknown_native_order_is_retained_and_never_confirmed_as_canceled(executor):
    instance, api = executor
    api.order.update(status="UNKNOWN", volume_left=1)
    orders = instance.get_pending_orders(None)
    assert len(orders) == 1 and orders[0].status == "状态未知"
    assert instance.reconcile_terminal_order("rb2610", "o1") is None


def test_recent_queries_include_terminals_and_preserve_independent_fills(executor):
    instance, api = executor
    api.order.update(status="FINISHED", volume_left=1)
    orders = instance.query_recent_orders()
    assert len(orders) == 1 and orders[0].status == "已撤销"
    trades = instance.query_recent_trades()
    assert len(trades) == 1 and trades[0].trade_id == "t1"
    assert instance.query_recent_orders("ag2612") == []


def test_cancel_failure_notifications_without_identity_remain_account_events(executor):
    instance, _ = executor
    notification = {"content": "撤单被拒绝", "notification_id": "one"}
    instance._on_runtime_event("notification", notification)
    instance._on_runtime_event("notification", notification)
    result = instance.account_orders.activity.snapshot()
    assert len(result["failures"]) == 1
    assert result["failures"][0]["order_id"] is None
    assert result["failures"][0]["symbol"] == ""


class FakeApi(CatalogApiMixin):
    def __init__(self) -> None:
        self.quote = {
            "exchange_id": "SHFE",
            "instrument_id": "rb2610",
            "last_price": 3200,
            "bid_price1": 3199,
            "ask_price1": 3201,
            "bid_volume1": 2,
            "ask_volume1": 3,
            "price_tick": 1,
            "volume_multiple": 10,
            "datetime": 1_700_000_000_000_000_000,
        }
        self.order = {
            "order_id": "o1",
            "exchange_id": "SHFE",
            "instrument_id": "rb2610",
            "direction": "BUY",
            "offset": "OPEN",
            "price_type": "LIMIT",
            "volume_orign": 2,
            "volume_left": 2,
            "limit_price": 3200,
            "status": "ALIVE",
        }
        self.trade = {
            "trade_id": "t1",
            "order_id": "o1",
            "exchange_id": "SHFE",
            "instrument_id": "rb2610",
            "direction": "BUY",
            "offset": "OPEN",
            "volume": 1,
            "price": 3200,
            "trade_date_time": 1_700_000_000_000_000_000,
        }
        self.insert_args: dict[str, object] = {}
        self.order_lookups: list[str] = []
        self.canceled: list[str] = []
        self.quote_calls = 0
        self.closed = False
        self.loop: asyncio.AbstractEventLoop | None = None

    def create_task(self, coroutine: Coroutine[Any, Any, Any]) -> asyncio.Task:
        if self.loop is None:
            self.loop = asyncio.new_event_loop()
            asyncio.set_event_loop(self.loop)
        return self.loop.create_task(coroutine)

    def wait_update(self, *, deadline: float) -> bool:
        del deadline
        if self.loop is not None:
            self.loop.run_until_complete(asyncio.sleep(0.001))
        return False

    def is_changing(self, _entity: object) -> bool:
        return False

    async def get_quote(self, _symbol: str) -> dict[str, object]:
        self.quote_calls += 1
        return self.quote

    def get_trading_calendar(self, start: date, end: date) -> object:
        rows = []
        current = start
        while current <= end:
            rows.append({"date": current, "trading": current.weekday() < 5})
            current += timedelta(days=1)
        return SimpleNamespace(to_dict=lambda _orient: rows)

    def get_account(self) -> dict[str, object]:
        return {"available": 900_000, "balance": 1_000_000}

    def get_position(self) -> dict[str, object]:
        return {
            "SHFE.rb2610": SimpleNamespace(
                pos_long_today=1,
                pos_long_his=2,
                pos_short_today=0,
                pos_short_his=0,
                volume_long_frozen=0,
                position_cost_long=30_000,
                open_price_long=3000,
            )
        }

    def insert_order(self, **kwargs: object) -> dict[str, object]:
        self.insert_args = kwargs
        self.order = {
            **self.order,
            "order_id": kwargs["order_id"],
            "direction": kwargs["direction"],
            "offset": kwargs["offset"],
            "volume_orign": kwargs["volume"],
            "volume_left": kwargs["volume"],
            "limit_price": kwargs["limit_price"] or 0,
        }
        return self.order

    def cancel_order(self, order_id: str) -> None:
        self.canceled.append(order_id)

    def get_order(self, order_id: str | None = None) -> dict[str, object]:
        if order_id is not None:
            self.order_lookups.append(order_id)
        return self.order if order_id else {"o1": self.order}

    def get_trade(self) -> dict[str, object]:
        return {"t1": self.trade}

    def close(self) -> None:
        if self.loop is not None:
            tasks = asyncio.all_tasks(self.loop)
            for task in tasks:
                task.cancel()
            self.loop.run_until_complete(asyncio.gather(*tasks, return_exceptions=True))
            self.loop.close()
            asyncio.set_event_loop(None)
        self.closed = True


@pytest.fixture
def executor(monkeypatch: pytest.MonkeyPatch) -> tuple[TQExecutor, FakeApi]:
    api = FakeApi()
    monkeypatch.setattr(TQExecutor, "_build_api", staticmethod(lambda _config: api))
    instance = TQExecutor(TQAccountConfig(account_mode="kq", tq_username="user", tq_password="secret"))
    try:
        yield instance, api
    finally:
        instance.close()


@pytest.mark.parametrize("offset_flag,offset", [("3", "CLOSETODAY"), ("0", "OPEN"), ("1", "CLOSE")])
def test_executor_converts_queries_and_order_primitives(
    executor: tuple[TQExecutor, FakeApi], monkeypatch: pytest.MonkeyPatch, offset_flag, offset
) -> None:
    instance, api = executor
    monkeypatch.setattr(
        instance,
        "_check_tq_symbol_trading_time",
        lambda _api, _sessions, _now: TQTradingTimeCheck(TQTradingTimeStatus.OPEN),
    )

    market = instance.get_market_data(["rb2610"])
    assets = instance.get_account_assets()
    order = instance._place_order_impl(
        "rb2610",
        OrderDirection.SELL,
        OrderType.LIMIT,
        2,
        3199,
        offset_flag=offset_flag,
    )

    assert market["rb2610"].last_price == 3200
    assert assets.positions[0].symbol == "rb2610"
    assert assets.positions[0].extra["long_yd"] == 2
    assert assets.positions[0].market_value == 3 * 3200 * 10
    assert assets.market_value == 3 * 3200 * 10
    assert assets.positions[0].extra["position_cost"] == 30_000
    assert assets.total_asset == 1_000_000
    assert assets.available_cash == 900_000
    assert order.symbol == "rb2610"
    assert {key: value for key, value in api.insert_args.items() if key != "order_id"} == {
        "symbol": "SHFE.rb2610",
        "direction": "SELL",
        "offset": offset,
        "volume": 2,
        "limit_price": 3199.0,
    }
    native_order_id = api.insert_args["order_id"]
    assert isinstance(native_order_id, str) and len(native_order_id) == 32
    assert order.order_id == native_order_id
    assert api.order_lookups == []
    assert instance._cancel_order_impl("rb2610", "o1") is True
    assert api.canceled == ["o1"]
    assert instance._query_trades_impl("rb2610", "o1")[0].symbol == "rb2610"


@pytest.mark.parametrize("symbol", ["rb2610", "SHFE.rb2610"])
def test_public_order_matches_qualified_and_local_quote(executor, monkeypatch, symbol):
    instance, api = executor
    api.quote["datetime"] = int(instance.market_data_now() * 1_000_000_000)
    monkeypatch.setattr(
        instance, "_check_tq_symbol_trading_time", lambda *_: TQTradingTimeCheck(TQTradingTimeStatus.OPEN)
    )
    order = instance.place_order(symbol, OrderDirection.BUY, OrderType.LIMIT, 1, 3199)
    assert order.symbol == "rb2610"
    assert api.insert_args["symbol"] == "SHFE.rb2610"


@pytest.mark.parametrize("symbol", ["CF2701", "CZCE.CF2701", "CF701", "CZCE.CF701"])
def test_public_order_resolves_czce_alias(executor, monkeypatch, symbol):
    instance, api = executor
    api.futures = ["CZCE.CF701"]
    api.quote.update(
        exchange_id="CZCE", instrument_id="CF701", datetime=int(instance.market_data_now() * 1_000_000_000)
    )
    api.order.update(exchange_id="CZCE", instrument_id="CF701")
    monkeypatch.setattr(
        instance, "_check_tq_symbol_trading_time", lambda *_: TQTradingTimeCheck(TQTradingTimeStatus.OPEN)
    )
    instance.place_order(symbol, OrderDirection.BUY, OrderType.LIMIT, 1, 3199)
    assert api.insert_args["symbol"] == "CZCE.CF701"


def test_public_order_rejects_quote_from_wrong_exchange(executor, monkeypatch):
    from axile.executor.market_data_validation import MarketDataUnavailableError

    instance, api = executor
    api.quote.update(exchange_id="DCE", datetime=int(instance.market_data_now() * 1_000_000_000))
    monkeypatch.setattr(
        instance, "_check_tq_symbol_trading_time", lambda *_: TQTradingTimeCheck(TQTradingTimeStatus.OPEN)
    )
    with pytest.raises(MarketDataUnavailableError):
        instance.place_order("SHFE.rb2610", OrderDirection.BUY, OrderType.LIMIT, 1, 3199)
    assert not api.insert_args


def test_executor_uses_contract_multiplier_and_rejects_fractional_lots(
    executor: tuple[TQExecutor, FakeApi],
) -> None:
    instance, _api = executor
    assets = UnifiedAccountAssets(available_cash=1_000_000, total_asset=1_000_000, market_value=0, positions=[])

    assert instance.get_tick_size("rb2610") == 1
    assert instance._calculate_generic_volume(0.32, 3200, assets, {}, symbol="rb2610") == 10
    with pytest.raises(ValueError, match="正整数手"):
        instance._place_order_impl("rb2610", OrderDirection.BUY, OrderType.LIMIT, 1.5, 3200)


@pytest.mark.parametrize("cached", [False, True])
def test_quantity_execution_never_waits_for_unchanged_tq_position(executor, monkeypatch, cached):
    from axile.server.execution.worker_backend.worker import _capture_before_account_snapshot

    instance, api = executor
    runtime = instance._require_runtime()
    api.futures = ["SHFE.rb2610", "SHFE.ag2612"]
    native_positions = api.get_position()
    native_positions["SHFE.ag2612"] = SimpleNamespace(
        pos_long_today=2, pos_long_his=0, pos_short_today=0, pos_short_his=0, volume_long_frozen=0
    )
    monkeypatch.setattr(api, "get_position", lambda: native_positions)
    now = instance.market_data_now()
    subscriptions = []

    async def quote(symbol):
        subscriptions.append(symbol)
        return {
            **api.quote,
            "instrument_id": symbol.split(".")[1],
            "volume_multiple": 10 if symbol == "SHFE.rb2610" else 15,
            "datetime": int((now - (1 if symbol == "SHFE.rb2610" else 0)) * 1_000_000_000),
        }

    monkeypatch.setattr(api, "get_quote", quote)
    if cached:
        instance.get_market_data(["rb2610"])
    waiting = runtime.quote_snapshots
    batches = []

    def required_quotes(symbols, **kwargs):
        assert symbols == ["SHFE.ag2612"]
        batches.append(symbols)
        return waiting(symbols, **kwargs)

    monkeypatch.setattr(runtime, "quote_snapshots", required_quotes)
    monkeypatch.setattr(instance, "_check_trading_time", lambda: True)
    monkeypatch.setattr(
        instance, "_check_symbol_trading_time", lambda _symbol: TQTradingTimeCheck(TQTradingTimeStatus.OPEN)
    )
    monkeypatch.setattr(instance, "cancel_all_orders", lambda: {})
    trade_symbols = []

    def algorithm(session, value):
        trade_symbols.append(value.symbol)
        assert session.get_account_assets().total_asset == 1_000_000
        native_positions["SHFE.ag2612"].pos_long_today = 1
        if cached:
            m = instance._quotes["rb2610"]
            instance._quotes["rb2610"] = replace(m, extra={**m.extra, "volume_multiple": 99})
        return AlgorithmResult(
            symbol=value.symbol, target_volume=value.target_volume, first_tick=session.get_market_data()
        )

    monkeypatch.setattr("axile.executor.execution_engine.resolve_algorithm", lambda *_args: algorithm)
    standard_input = UnifiedStandardInput(
        channel_type=instance.channel_type,
        account_config=instance.account_config,
        curr_target={"rb2610": 3, "ag2612": 1},
        target_mode="quantity",
    )
    before = _capture_before_account_snapshot(instance, standard_input=standard_input)
    assert before is not None and before["total_asset"] == 1_000_000
    assert before["positions"][0]["volume"] == 3

    output = instance.execute(standard_input, cleanup=False)

    assert batches and trade_symbols == ["ag2612"]
    assert subscriptions == (["SHFE.rb2610"] if cached else []) + ["SHFE.ag2612"]
    assert output.symbol_results["ag2612"].status == ExecutionStatus.SUCCEEDED
    noop = output.symbol_results["rb2610"]
    assert noop.status == ExecutionStatus.NOOP
    assert noop.sizing is not None and noop.sizing.target_quantity == 3
    if cached:
        assert noop.sizing.unit_notional == 32_000
        assert output.extra["replay_reference_quotes"]["rb2610"]["price"] == 3200
    else:
        assert noop.sizing.unit_notional is None
        assert "replay_reference_quotes" not in output.extra


def test_stale_market_refresh_reuses_snapshot_and_remains_stale(executor: tuple[TQExecutor, FakeApi]) -> None:
    instance, api = executor
    first = instance.get_market_data(["rb2610"])["rb2610"]
    # 算法侧使用 symbol 级代理；刷新仍走真实 TQ 取价路径。
    proxy = SimpleNamespace(
        symbol="rb2610",
        logger=instance.logger,
        get_market_data=lambda: instance.get_market_data(["rb2610"])["rb2610"],
    )
    tracker = OrderTracker(executor=proxy)
    tracker.latest_prices["rb2610"] = first
    assert tracker._usable_price("rb2610") is None
    again = instance.get_market_data(["rb2610"])["rb2610"]
    assert again.timestamp == first.timestamp == 1_700_000_000_000
    assert instance.get_tick_size("rb2610") == 1
    assert api.quote_calls == 1


def test_missing_first_quote_keeps_code_directory_but_cannot_supply_specs(
    executor: tuple[TQExecutor, FakeApi], monkeypatch: pytest.MonkeyPatch
) -> None:
    instance, api = executor

    def pending_quote(_symbol: str) -> asyncio.Future:
        return asyncio.get_running_loop().create_future()

    monkeypatch.setattr(api, "get_quote", pending_quote)
    runtime = instance._require_runtime()
    read = runtime.quote_snapshots
    monkeypatch.setattr(runtime, "quote_snapshots", lambda symbols, **_kwargs: read(symbols, timeout=0.02))
    instance._ensure_instrument_symbols(["rb2610"])
    assert instance._catalog_record("rb2610").multiplier is None
    assert instance.get_market_data(["rb2610"]) == {}
    with pytest.raises(TimeoutError, match="首次行情订阅超时"):
        instance.get_tick_size("rb2610")
    assert not api.insert_args


def test_tq_uses_quote_specs_even_when_shared_catalog_contains_ctp_specs(executor):
    from axile.executor.instrument_catalog_records import Instrument

    instance, api = executor
    provider = instance._instrument_provider
    provider.catalog.register(
        "ctp", lambda symbols, timeout: [Instrument("SHFE", "rb2610", "FUTURE", 100, 5)], channel="ctp"
    )
    api.quote["price_tick"] = 2
    api.quote["volume_multiple"] = 20
    assert instance.get_tick_size("rb2610") == 2
    assets = UnifiedAccountAssets(available_cash=1_000_000, total_asset=1_000_000, market_value=0, positions=[])
    assert instance._calculate_generic_volume(0.32, 3200, assets, {}, symbol="rb2610") == 5
    assert instance.get_account_assets().positions[0].market_value == 3200 * 3 * 20


@pytest.mark.parametrize("exchange", ["SHFE", "CZCE"])
@pytest.mark.parametrize("qualified", [False, True])
@pytest.mark.parametrize("warm", [False, True])
def test_pending_orders_match_native_and_qualified_codes_without_querying_catalog(executor, exchange, qualified, warm):
    instance, api = executor
    year = clock_now().year + 1
    local = "rb2610" if exchange == "SHFE" else f"CF{year % 10}01"
    requested = "rb2610" if exchange == "SHFE" else f"CF{year % 100:02}01"
    full = f"{exchange}.{local}"
    api.order.update(exchange_id=exchange, instrument_id=local)
    api.futures = [full]
    if warm:
        instance._ensure_instrument_symbols([full])
    queries = getattr(api, "query_count", 0)
    orders = instance.get_pending_orders(f"{exchange}.{requested}" if qualified else requested)
    assert [order.order_id for order in orders] == ["o1"]
    assert orders[0].symbol == local
    assert orders[0].extra["tq_symbol"] == full
    assert getattr(api, "query_count", 0) == queries


@pytest.mark.parametrize("operation", ["market", "tick", "subscribe"])
def test_readonly_complete_code_bypasses_active_catalog_but_cannot_place_orders(executor, operation):
    instance, api = executor
    symbol = "SHFE.rb2501"
    api.quote["instrument_id"] = "rb2501"
    if operation == "market":
        assert instance.get_market_data([symbol])[symbol].last_price == 3200
    elif operation == "tick":
        assert instance.get_tick_size(symbol) == 1
    else:
        instance.initialize_websocket([symbol])
        assert instance._require_runtime().quote_snapshot(symbol)["last_price"] == 3200
    assert api.quote_calls == 1
    assert getattr(api, "query_count", 0) == 0
    assert instance._catalog_records == {}
    with pytest.raises(RuntimeError, match="合约资料"):
        instance._place_order_impl(symbol, OrderDirection.BUY, OrderType.LIMIT, 1, 3200)
    assert not api.insert_args


def test_complete_code_quote_error_is_returned_without_catalog_lookup(executor, monkeypatch):
    instance, api = executor

    async def unavailable(_symbol):
        raise ValueError("quote unavailable")

    monkeypatch.setattr(api, "get_quote", unavailable)
    with pytest.raises(RuntimeError, match="quote unavailable"):
        instance.get_tick_size("SHFE.rb2501")
    assert getattr(api, "query_count", 0) == 0


def test_qualified_pending_order_filter_preserves_exchange(executor, monkeypatch):
    instance, api = executor
    other = {**api.order, "exchange_id": "DCE", "order_id": "o2"}
    monkeypatch.setattr(api, "get_order", lambda: {"o1": api.order, "o2": other})
    assert [order.order_id for order in instance.get_pending_orders("SHFE.rb2610")] == ["o1"]
    assert [order.order_id for order in instance.get_pending_orders("DCE.rb2610")] == ["o2"]
    assert getattr(api, "query_count", 0) == 0


def test_account_access_recovers_before_conversion_failure(executor, monkeypatch):
    from axile.executor.connection_state import connection_monitor
    from axile.executor.tq import tq_execute

    instance, _ = executor
    monitor = connection_monitor(instance)
    observations = []
    monitor.bind(observations.append)
    monitor.failed(RuntimeError("旧连接故障"))

    def fail_conversion(*_args, **_kwargs):
        raise ValueError("业务转换失败")

    monkeypatch.setattr(tq_execute, "account_to_unified", fail_conversion)
    with pytest.raises(ValueError, match="业务转换失败"):
        instance.get_account_assets()
    assert observations[-1].status == "ok"
    assert observations[-1].error is None


@pytest.mark.parametrize("symbol", ["rb2610", "SHFE.rb2610"])
def test_clear_preserves_user_rule_without_adding_conflicting_symbol_alias(executor, symbol):
    instance, _ = executor
    instance._require_runtime().install_catalog(
        [Instrument("SHFE", "rb2610", "FUTURE")], instance._resolve_catalog_symbol
    )
    standard_input = instance._build_empty_positions_standard_input(
        account_config=instance.account_config,
        positions=[],
        curr_target={"rb2610": 0},
        kwargs={"trade_rules": {symbol: {"sizing_mode": "lots"}}},
    )
    normalized = instance._normalize_connected_standard_input(standard_input)
    assert normalized.trade_rules == {"rb2610": {"sizing_mode": "lots"}}
    assert normalized.curr_target == {"rb2610": 0}


def test_user_order_size_limit_is_available_and_checked_before_native_send(executor):
    instance, api = executor
    rule = {"max_single_order_size": 2}
    assert instance.get_order_volume_bounds("rb2610", OrderType.LIMIT, rule) == (1, 2)
    with pytest.raises(ValueError, match="单笔上限"):
        instance._place_order_impl("rb2610", OrderDirection.BUY, OrderType.LIMIT, 3, 3200, trade_rule=rule)
    assert api.insert_args == {}
