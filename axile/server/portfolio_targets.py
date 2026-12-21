"""读取交易账户的组合目标，保留试跑输出和脚本错误位置。"""

from __future__ import annotations

import asyncio

from axile.common.serialization import parse_input
from axile.executor.models.portfolio_target import PortfolioTarget
from axile.server.account_runtime.supervisor import get_supervisor, session
from axile.server.account_runtime.transport import rpc
from axile.server.db.models.account import Account
from axile.server.portfolio_function import (
    PortfolioFunctionError,
    _error_from_exception,
    calculate_portfolio_target,
)
from axile.server.portfolio_runner import PORTFOLIO_RPC_TIMEOUT


async def calculate_portfolio_for_account(
    account: Account,
    code: str,
    *,
    portfolio_id: int | None = None,
    leverage_overrides: dict[str, float] | None = None,
    trial: bool = False,
    output: dict[str, str] | None = None,
    preview: dict | None = None,
) -> PortfolioTarget:
    """运行自定义组合函数，试跑可在交易未就绪时只取行情。"""
    try:
        assert account.id is not None
        result = await rpc(
            get_supervisor().portfolio(
                session(account),
                PORTFOLIO_RPC_TIMEOUT,
                preview=preview is not None,
                portfolio_id=portfolio_id or 0,
                draft_source=code if portfolio_id is None else None,
                trial=trial,
                capture_output=output is not None,
                **(leverage_overrides or {}),
            )
        )
        if preview is not None:
            preview.update(rows=result["rows"], error=result["error"])
        if output is not None:
            output.update(result["output"])
        if result["validation_error"] is not None:
            raise PortfolioFunctionError(**result["validation_error"])
        return parse_input(PortfolioTarget, result["target"])
    except (asyncio.CancelledError, PortfolioFunctionError):
        raise
    except BaseException as exc:  # noqa: BLE001 - 账户进程故障也使用结构化函数错误
        raise _error_from_exception(exc) from exc


__all__ = [
    "PortfolioFunctionError",
    "calculate_portfolio_for_account",
    "calculate_portfolio_target",
]
