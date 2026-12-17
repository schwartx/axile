"""编译并执行用户提供的组合目标函数."""

from __future__ import annotations

import asyncio
import json
from typing import cast

from axile.channels.rebalance_signal import SIGNAL_CHANNEL
from axile.executor.models.portfolio_target import PortfolioTarget
from axile.server.account_runtime import account_pb2 as pb
from axile.server.account_runtime.supervisor import existing, get_supervisor
from axile.server.account_runtime.transport import rpc
from axile.server.portfolio_function import (
    PortfolioFunctionError,
    _error_from_exception,
    calculate_portfolio_target,
)
from axile.server.portfolio_runner import PORTFOLIO_FUNCTION_IPC_GRACE_SECONDS, PORTFOLIO_FUNCTION_TIMEOUT_SECONDS


async def calculate_portfolio_for_account(
    account: object,
    code: str,
    *,
    portfolio_id: int | None = None,
    leverage_overrides: dict[str, float] | None = None,
    trial: bool = False,
    output: dict[str, str] | None = None,
) -> PortfolioTarget:
    """运行自定义组合函数，试跑可在交易未就绪时只取行情。"""
    from axile.server.db.models import Account

    resolved_account = cast("Account", account)
    try:
        if resolved_account.trade_channel == SIGNAL_CHANNEL:
            from axile.server.signal_service import calculate_signal

            target = (
                await calculate_signal(
                    resolved_account, code, leverage_overrides=leverage_overrides, trial=trial, output=output
                )
            ).target
            assert target is not None
            return target
        assert resolved_account.id is not None
        handle = await get_supervisor().get(resolved_account.id) if trial else existing(resolved_account)
        request = pb.PortfolioRequest(
            portfolio_id=portfolio_id or 0,
            draft_source=code if portfolio_id is None else None,
            trial=trial,
            capture_output=output is not None,
            **(leverage_overrides or {}),
        )
        result = await rpc(
            handle.stub.CalculatePortfolio,
            request,
            timeout=PORTFOLIO_FUNCTION_TIMEOUT_SECONDS + PORTFOLIO_FUNCTION_IPC_GRACE_SECONDS,
        )
        if output is not None:
            output.update(result.output)
        if result.HasField("validation_error_json"):
            raise PortfolioFunctionError(**json.loads(result.validation_error_json))
        return PortfolioTarget(
            mode=result.mode,
            targets=dict(result.targets),
            closed_symbols=list(result.closed_symbols),
            reference_quotes=json.loads(result.reference_quotes_json),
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
