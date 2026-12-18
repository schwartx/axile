"""账户交易参数与算法选择。调仓计算目标，清仓从账本取仓位。"""

import json
from copy import deepcopy
from datetime import datetime
from typing import Any

from axile.channels import get_channel
from axile.channels.schedule_clock import is_within_schedule_windows
from axile.common.serialization import to_payload
from axile.executor.algorithms.utils.clock import clock_now
from axile.server.cron import SCHEDULER_TIMEZONE
from axile.server.db.models.account import AccountContext
from axile.server.db.models.algorithm_schedule import AlgorithmSchedule
from axile.server.native_store import native_operation


def _select_algorithm(
    algorithm: dict[str, Any], schedule: AlgorithmSchedule, selected_at: datetime
) -> tuple[dict[str, Any], dict[str, object]]:
    """使用同一选择时刻解析完整配置，不合并其他范围的参数。"""
    matched = next(
        (rule for rule in schedule if is_within_schedule_windows(selected_at, [(rule.start, rule.end)])), None
    )
    return deepcopy(matched.algorithm if matched is not None else algorithm), {
        "start": matched.start if matched is not None else None,
        "end": matched.end if matched is not None else None,
    }


def select_rebalance_algorithm(account: AccountContext, override: bytes):
    """按同一个时刻选择账户与品种算法，保留选择依据，不复制或改动账户。"""
    selected_at = clock_now(tz=SCHEDULER_TIMEZONE)
    selection: dict[str, object] = {
        "selected_at": selected_at.isoformat(),
        "timezone": str(SCHEDULER_TIMEZONE),
    }
    if override:
        return json.loads(override), {}, {**selection, "start": None, "end": None}
    algorithm, period = _select_algorithm(account.algorithm, account.algorithm_schedule, selected_at)
    selection.update(period)
    products = {}
    product_selection = {}
    for key, profile in account.product_algorithms.items():
        selected, period = _select_algorithm(profile.algorithm, profile.algorithm_schedule, selected_at)
        products[key] = {**selected, "params": selected.get("params") or {}}
        product_selection[key] = period
    if products:
        selection["product_algorithms"] = product_selection
    return algorithm, products, selection


def resolve_account_leverages(account: AccountContext) -> tuple[float, float]:
    """账户未设置的杠杆沿用渠道默认值，显式零值保持不变。"""
    defaults = get_channel(account.trade_channel).descriptor.defaults
    return (
        float(account.long_leverage if account.long_leverage is not None else defaults.long_leverage),
        float(account.short_leverage if account.short_leverage is not None else defaults.short_leverage),
    )


def clear_algorithm(account: AccountContext, request) -> dict[str, object]:
    """清仓优先采用本次指定的算法，其次取账户或渠道的清仓配置。"""
    algorithm_override = json.loads(request.algorithm_json) if request.algorithm_json else None
    if algorithm_override is not None:
        return algorithm_override
    if account.empty_positions_algorithm is not None:
        return dict(account.empty_positions_algorithm)
    default = get_channel(account.trade_channel).descriptor.defaults.empty_positions_algorithm
    if default is None:
        return {"method": "SINGLE-MAKER", "params": {}}
    return dict(to_payload(default, mode="python"))


async def account_inputs(account: AccountContext, *, supplement=False) -> dict[str, Any]:
    """CTP 登录时已核清未回报的报单，其他渠道读取未结恢复事实。"""
    recovery = {}
    if str(account.trade_channel) != "ctp":
        recovery = await native_operation("execution_read", {"op": "pending_recovery", "account_id": account.id})
    return {
        "trade_rules": account.trade_rules,
        "futures_close_policy": to_payload(account.futures_close_policy),
        "server_notification": supplement or bool(account.execution_notification_code),
        "feishu_account": {
            "id": account.id,
            "name": account.name,
            "market": account.market,
            "trade_channel": str(account.trade_channel),
            "brokerage": account.brokerage,
            "remark": account.remark,
            "portfolio_id": account.portfolio_id,
            "weight_precision": account.weight_precision,
            "long_leverage": account.long_leverage,
            "short_leverage": account.short_leverage,
        },
        **recovery,
    }
