"""账户控制防护层测试。"""

from __future__ import annotations

from concurrent.futures import ThreadPoolExecutor
from contextlib import suppress
from threading import Barrier, BrokenBarrierError

import pytest

from axile.common.serialization import from_payload
from axile.common.trade_channel import TradeChannel
from axile.executor.account_control.exceptions import AccountControlBlockedError
from axile.executor.account_control.guard import (
    AccountControlGuard,
)
from axile.executor.account_control.models import (
    AccountControlOverride,
)
from axile.executor.account_control.presets import resolve_account_control_policy
from axile.executor.account_control.registry import (
    ensure_default_account_control_registry_bootstrapped,
)
from axile.executor.account_control.snapshot import (
    AccountControlCounterSnapshot,
)
from axile.executor.algorithms.utils import clock as clock_module
from axile.executor.algorithms.utils.clock import get_default_clock
from axile.executor.order_submission_context import order_submission_context
from axile.executor.order_submission_context import validate_order_submission
from axile.executor.market_data_validation import MarketDataUnavailableError
from axile.executor.models.unified_order import OrderDirection, OrderType
from tests.support.algorithm_fakes import ClockStub
from tests.trading.test_base_executor_symbol_dispatch import _TestExecutor


def order_guard(limits, clock):
    ensure_default_account_control_registry_bootstrapped()
    override = from_payload(AccountControlOverride, {"operations": {"place_order": {"account": limits}}})
    return AccountControlGuard(
        account_id=1,
        execution_id="guard",
        channel=TradeChannel("ctp"),
        policy=resolve_account_control_policy("default", override),
        baseline=AccountControlCounterSnapshot(),
        wait_clock=clock,
    )


def _reserve(guard):
    try:
        attempt = guard.begin_operation("place_order", symbol="rb2610")
    except AccountControlBlockedError:
        return "blocked"
    attempt.record_outcome("submitted")
    return "allowed"


@pytest.fixture
def quota_guard(monkeypatch):
    guard = order_guard({"per_day": {"limit": 1, "on_trigger": "block"}}, get_default_clock())
    original_resolve = guard._resolve_operation_attempt
    concurrent_resolutions = Barrier(2)

    def resolve_with_old_race_window(*, operation: str, symbol: str | None):
        resolved = original_resolve(operation=operation, symbol=symbol)
        with suppress(BrokenBarrierError):
            concurrent_resolutions.wait(timeout=0.1)
        return resolved

    monkeypatch.setattr(guard, "_resolve_operation_attempt", resolve_with_old_race_window)

    return guard


def test_guard_atomically_checks_and_reserves_concurrent_account_quota(quota_guard):
    with ThreadPoolExecutor(max_workers=2) as pool:
        outcomes = list(pool.map(_reserve, [quota_guard, quota_guard]))
    assert sorted(outcomes) == ["allowed", "blocked"]


def test_submission_revalidates_consumed_quote_after_real_guard_wait(monkeypatch):
    clock = ClockStub()
    clock.current = 1000.0
    monkeypatch.setattr(clock_module, "_default_clock", clock)
    owner = _TestExecutor()
    symbol = "rb2610"
    consumed = owner.get_market_data([symbol])[symbol]
    owner._place_order_impl = lambda *_: validate_order_submission()
    guard = order_guard({"min_interval_ms": {"limit": 31000}}, clock)
    guard.begin_operation("place_order", symbol="other").record_outcome("submitted")
    monkeypatch.setattr(owner, "get_account_control_guard", lambda: guard)

    def validate():
        if reason:=owner.market_data_error(consumed):
            raise MarketDataUnavailableError(symbol,reason)

    with order_submission_context({},validate=validate),pytest.raises(MarketDataUnavailableError, match="已过期"):
        owner.place_order(symbol,OrderDirection.BUY, OrderType.LIMIT, 1, consumed.bids[0][0])
    assert clock.time() - consumed.timestamp / 1000 >= 31
