"""读取信号账户或交易账户的组合目标，保留试跑输出和脚本错误位置。"""

from __future__ import annotations

import asyncio
import json

from axile.channels.rebalance_signal import SIGNAL_CHANNEL
from axile.common.serialization import parse_input
from axile.executor.models.portfolio_target import PortfolioTarget
from axile.server.account_runtime import account_pb2 as pb
from axile.server.account_runtime.supervisor import existing, get_supervisor
from axile.server.account_runtime.transport import rpc
from axile.server.db.models.account import AccountContext
from axile.server.portfolio_function import (
    PortfolioFunctionError,
    _error_from_exception,
    calculate_portfolio_target,
)
from axile.server.portfolio_runner import PORTFOLIO_FUNCTION_IPC_GRACE_SECONDS, PORTFOLIO_FUNCTION_TIMEOUT_SECONDS


async def calculate_portfolio_for_account(
    account: AccountContext,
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
        if account.trade_channel == SIGNAL_CHANNEL:
            from axile.server.signal_service import calculate_signal

            target = (
                await calculate_signal(account, code, leverage_overrides=leverage_overrides, trial=trial, output=output)
            ).target
            assert target is not None
            return target
        assert account.id is not None
        handle = await get_supervisor().get(account.id) if trial else existing(account)
        request = pb.PortfolioRequest(
            portfolio_id=portfolio_id or 0,
            draft_source=code if portfolio_id is None else None,
            trial=trial,
            capture_output=output is not None,
            **(leverage_overrides or {}),
        )
        result = await rpc(
            handle.stub.PlanRebalance if preview is not None else handle.stub.CalculatePortfolio,
            request,
            timeout=PORTFOLIO_FUNCTION_TIMEOUT_SECONDS
            + PORTFOLIO_FUNCTION_IPC_GRACE_SECONDS
            + (30 if preview is not None else 0),
        )
        if preview is not None:
            preview.update(rows=json.loads(result.rows_json or b"[]"), error=result.planning_error or None)
            result = result.portfolio
        if output is not None:
            output.update(result.output)
        if result.HasField("validation_error_json"):
            raise PortfolioFunctionError(**json.loads(result.validation_error_json))
        return parse_input(
            PortfolioTarget,
            {
                "mode": result.mode,
                "targets": dict(result.targets),
                "closed_symbols": list(result.closed_symbols),
                "reference_quotes": json.loads(result.reference_quotes_json),
            },
        )
    except (asyncio.CancelledError, PortfolioFunctionError):
        raise
    except BaseException as exc:  # noqa: BLE001 - 账户进程故障也使用结构化函数错误
        raise _error_from_exception(exc) from exc


__all__ = [
    "PortfolioFunctionError",
    "calculate_portfolio_for_account",
    "calculate_portfolio_target",
]
