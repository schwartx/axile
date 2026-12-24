"""编译并执行用户提供的组合目标函数."""

from __future__ import annotations

import asyncio
from typing import cast

from axile.channels.rebalance_signal import SIGNAL_CHANNEL
from axile.executor.models.portfolio_target import PortfolioTarget
from axile.server.portfolio_function import (
    PortfolioFunctionError,
    _error_from_exception,
    calculate_portfolio_target,
)


async def calculate_portfolio_for_account(
    account: object,
    code: str,
    *,
    execution_id: str | None = None,
    leverage_overrides: dict[str, float] | None = None,
    trial: bool = False,
    output: dict[str, str] | None = None,
    cache_prefix: str | None = None,
) -> PortfolioTarget:
    """运行自定义组合函数，试跑可在交易未就绪时只取行情。"""
    from axile.server.db.models import Account
    from axile.server.execution.worker_backend.manager import get_worker_backend_manager

    resolved_account = cast("Account", account)
    try:
        if resolved_account.trade_channel == SIGNAL_CHANNEL:
            from axile.server.signal_service import calculate_signal

            target = (
                await calculate_signal(
                    resolved_account,
                    code,
                    leverage_overrides=leverage_overrides,
                    trial=trial,
                    output=output,
                    cache_prefix=cache_prefix if trial else None,
                )
            ).target
            assert target is not None
            return target
        return await get_worker_backend_manager().calculate_portfolio(
            resolved_account,
            code,
            execution_id=execution_id,
            leverage_overrides=leverage_overrides,
            trial=trial,
            output=output,
            cache_prefix=cache_prefix if trial else None,
        )
    except asyncio.CancelledError:
        # 任务取消必须原样上抛：在这里转成失败结果会截断终止协议，
        # 被终止的执行会被误记成「自定义脚本失败」，并与终止收尾并发落库。
        raise
    except BaseException as exc:  # noqa: BLE001 - worker 故障也使用结构化函数错误
        raise exc if isinstance(exc, PortfolioFunctionError) else _error_from_exception(exc)


__all__ = [
    "PortfolioFunctionError",
    "calculate_portfolio_for_account",
    "calculate_portfolio_target",
]
