"""账户控制防护层测试。"""

from concurrent.futures import ThreadPoolExecutor

import pytest

from axile.executor.account_orders import LedgerAdapter
from axile.executor.algorithms.utils import clock as clock_module
from axile.executor.quota import AccountControlBlockedError, Quota
from axile.server._native import _core


def order_guard(limits, clock):
    override = {"operations": {"place_order": {"account": limits}}}
    return Quota(
        account_id=1,
        execution_id="guard",
        channel="ctp",
        policy=_core.resolve_control_policy("default", override),
        wait_clock=clock,
    )


def _reserve(guard):
    try:
        guard.dispatch("place_order", lambda confirm: confirm(), symbol="rb2610")
    except AccountControlBlockedError:
        return "blocked"
    return "allowed"


@pytest.fixture
def quota_guard():
    io = order_guard({"per_day": {"limit": 1, "on_trigger": "block"}}, clock_module.get_default_clock())
    io.bind(LedgerAdapter())
    return io


def test_guard_atomically_checks_and_reserves_concurrent_account_quota(quota_guard):
    with ThreadPoolExecutor(max_workers=2) as pool:
        outcomes = list(pool.map(_reserve, [quota_guard, quota_guard]))
    assert sorted(outcomes) == ["allowed", "blocked"]
