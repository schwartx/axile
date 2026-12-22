"""账户交易参数与算法选择。调仓计算目标，清仓从账本取仓位。"""

from datetime import time
from typing import Any

from axile.algorithms.utils.clock import SCHEDULER_TIMEZONE, clock_now
from axile.brokers import get_broker_plugin
from axile.shared._native._trading import session_contains
from axile.shared.db.models.account import Account
from axile.shared.db.models.algorithm_schedule import AlgorithmSchedule
from axile.shared.serialization import to_payload


def _select_algorithm(
    algorithm: dict[str, Any], schedule: AlgorithmSchedule, clock: time
) -> tuple[dict[str, Any], dict[str, object]]:
    """使用同一选择时刻解析完整配置，不合并其他范围的参数。"""
    for rule in schedule:
        start, end = time.fromisoformat(rule.start), time.fromisoformat(rule.end)
        if session_contains(start, end, clock):
            return rule.algorithm, {"start": rule.start, "end": rule.end}
    return algorithm, {"start": None, "end": None}


def select_rebalance_algorithm(account: Account):
    """按同一个时刻选择账户与品种算法，保留选择依据，不复制或改动账户。"""
    selected_at = clock_now(tz=SCHEDULER_TIMEZONE)
    clock = selected_at.time()
    algorithm, period = _select_algorithm(account.algorithm, account.algorithm_schedule, clock)
    selection: dict[str, object] = {
        "selected_at": selected_at.isoformat(),
        "timezone": str(SCHEDULER_TIMEZONE),
        **period,
    }
    products = {}
    product_selection = {}
    for key, profile in account.product_algorithms.items():
        selected, period = _select_algorithm(profile.algorithm, profile.algorithm_schedule, clock)
        products[key] = selected if selected.get("params") is not None else {**selected, "params": {}}
        product_selection[key] = period
    if products:
        selection["product_algorithms"] = product_selection
    return algorithm, products, selection


def resolve_account_leverages(account: Account) -> tuple[float, float]:
    """账户未设置的杠杆沿用交易接口默认值，显式零值保持不变。"""
    defaults = get_broker_plugin(account.broker_type).descriptor.defaults
    return (
        float(account.long_leverage if account.long_leverage is not None else defaults.long_leverage),
        float(account.short_leverage if account.short_leverage is not None else defaults.short_leverage),
    )


def clear_algorithm(account: Account) -> dict[str, object]:
    """清仓采用账户配置，未配置时使用交易接口默认算法。"""
    if account.empty_positions_algorithm is not None:
        return dict(account.empty_positions_algorithm)
    default = get_broker_plugin(account.broker_type).descriptor.defaults.empty_positions_algorithm
    if default is None:
        return {"method": "SINGLE-MAKER", "params": {}}
    return to_payload(default)


def admission_algorithm(account: Account, *, clear: bool) -> str | None:
    """受理时只记已确定的算法，动态调仓等实际执行再选择。"""
    if not clear and (account.algorithm_schedule or account.product_algorithms):
        return None
    algorithm = clear_algorithm(account) if clear else account.algorithm
    method = algorithm.get("method")
    return str(method) if method else None


def public_account(account):
    """通知与执行审计共用的公开账户字段。"""
    return {
        "id": account.id,
        "name": account.name,
        "market": account.market,
        "broker_type": str(account.broker_type),
        "brokerage": account.brokerage,
        "remark": account.remark,
        "portfolio_id": account.portfolio_id,
        "weight_precision": account.weight_precision,
        "long_leverage": account.long_leverage,
        "short_leverage": account.short_leverage,
    }
