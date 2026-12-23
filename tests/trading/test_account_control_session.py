"""账户控制防护层测试。"""

from concurrent.futures import ThreadPoolExecutor

from axile.shared._native import _core
from axile.shared._native._trading import AccountControlBlockedError, Quota


def _reserve(guard):
    try:
        guard.dispatch("place_order", lambda confirm: confirm(), symbol="rb2610")
    except AccountControlBlockedError:
        return "blocked"
    return "allowed"


def test_guard_atomically_checks_and_reserves_concurrent_account_quota():
    """并发申请额度时检查与预留必须原子完成。"""
    limits = {"per_day": {"limit": 1, "on_trigger": "block"}}
    override = {"operations": {"place_order": {"account": limits}}}
    guard = Quota(
        account_id=1,
        execution_id="guard",
        broker_type="ctp",
        policy=_core.resolve_control_policy("default", override),
        wait_clock=_core.AccountClock(0),
    )
    with ThreadPoolExecutor(max_workers=2) as pool:
        outcomes = list(pool.map(_reserve, [guard, guard]))
    assert sorted(outcomes) == ["allowed", "blocked"]
