"""目标权重快照的原生持久化与显式读取。"""

from __future__ import annotations

from typing import Any, Literal

from axile.executor.models.portfolio_target import TargetMode
from axile.server.db.models.base import now_str
from axile.server.native_store import native_operation


async def get_execution_target_snapshot(execution_id: str) -> dict[str, Any] | None:
    """读取 execution 已冻结的目标，供重试复用同一组权重。"""
    return await native_operation("target_operation", {"op": "execution", "execution_id": execution_id})


async def append_target_weight_snapshot(
    *,
    portfolio_id: int,
    account_id: int | None,
    raw_weights: dict[str, float] | None,
    target_mode: TargetMode = "weight",
    normalized_weights: dict[str, float] | None,
    source: Literal["manual", "execution"],
    by_account: bool = True,
    execution_id: str | None = None,
    signal_quantities: dict[str, float] | None = None,
    sizing_prices: dict[str, float] | None = None,
    portfolio_closed_symbols: list[str] | None = None,
    reference_quotes: dict[str, dict[str, str]] | None = None,
) -> dict[str, Any]:
    """一次提交快照和明细。组合入口直接返回公开的原始目标视图。"""
    return await native_operation(
        "target_operation",
        {
            "op": "append",
            "by_account": by_account,
            "portfolio_id": portfolio_id,
            "account_id": account_id,
            "raw_weights": raw_weights,
            "target_mode": target_mode,
            "normalized_weights": normalized_weights,
            "source": source,
            "execution_id": execution_id,
            "calculated_at": now_str(),
            **({"signal_quantities": signal_quantities} if signal_quantities is not None else {}),
            **({"sizing_prices": sizing_prices} if sizing_prices is not None else {}),
            **({"portfolio_closed_symbols": portfolio_closed_symbols} if portfolio_closed_symbols else {}),
            **({"reference_quotes": reference_quotes} if reference_quotes else {}),
        },
    )


async def get_latest_account_target_snapshot(account_id: int, portfolio_id: int) -> dict[str, Any] | None:
    """读取账户在当前组合下最近一条归一化权重快照。"""
    return await native_operation(
        "target_operation", {"op": "latest_account", "account_id": account_id, "portfolio_id": portfolio_id}
    )


async def get_previous_account_target_snapshots(
    account_id: int,
    portfolio_id: int,
    *,
    before_id: int,
    target_mode: TargetMode,
) -> list[dict[str, Any]]:
    """读取同一账户、组合与目标模式下早于指定编号的执行目标。"""
    return await native_operation(
        "target_operation",
        {
            "op": "previous_account",
            "account_id": account_id,
            "portfolio_id": portfolio_id,
            "id": before_id,
            "target_mode": target_mode,
        },
    )
