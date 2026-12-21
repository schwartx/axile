"""准备调仓目标、算法与执行输入。"""

from typing import Any

from axile.common.serialization import parse_input
from axile.executor.models.portfolio_target import PortfolioTarget, TargetMode, normalize_target_weights
from axile.executor.termination import ExecutionTerminated
from axile.server.db.models.account import Account
from axile.server.execution.inputs import (
    resolve_account_leverages,
    select_rebalance_algorithm,
)
from axile.server.native_store import native_operation
from axile.server.target_weight_snapshots import get_execution_target_snapshot


def _normalize_rebalance_target(
    account: Account,
    curr_target: dict[str, float],
    *,
    target_mode: TargetMode = "weight",
) -> dict[str, float]:
    """
    根据账户杠杆与精度约束规范化调仓目标权重.

    Parameters
    ----------
    account : Account
        当前待执行的账户对象。
    curr_target : dict[str, float]
        原始目标权重。

    Returns
    -------
    dict[str, float]
        已按账户杠杆和 ``weight_precision`` 规整后的目标权重。

    Notes
    -----
    这里必须先按多空杠杆缩放，再按账户精度离散化；否则记录中的目标、
    执行器实际收到的目标以及账户界面展示值会产生漂移。
    """
    if target_mode == "quantity":
        return dict(curr_target)
    long_leverage, short_leverage = resolve_account_leverages(account)
    return normalize_target_weights(curr_target, long_leverage, short_leverage, account.weight_precision)
