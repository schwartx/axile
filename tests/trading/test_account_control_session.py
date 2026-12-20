"""账户控制防护层测试。"""

from concurrent.futures import ThreadPoolExecutor

import pytest

from axile.common.trade_channel import TradeChannel
from axile.executor.algorithms.utils import clock as clock_module
from axile.executor.core import TradingAccount
from axile.executor.quota import AccountControlBlockedError, Quota
from axile.ledger import Ledger
from axile.server._native import _core


def order_guard(limits, clock):
    """按给定时钟和限制创建委托流控。"""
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
    """提供共享的账户额度。"""
    io = order_guard({"per_day": {"limit": 1, "on_trigger": "block"}}, clock_module.get_default_clock())
    io.bind(TradingAccount(TradeChannel("ctp"), ledger=Ledger()))
    return io


def test_guard_atomically_checks_and_reserves_concurrent_account_quota(quota_guard):
    """并发申请额度时检查与预留必须原子完成。"""
    with ThreadPoolExecutor(max_workers=2) as pool:
        outcomes = list(pool.map(_reserve, [quota_guard, quota_guard]))
    assert sorted(outcomes) == ["allowed", "blocked"]
