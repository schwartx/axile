"""在账户的常驻执行器上运行原有组合、调仓和清仓业务。"""

from __future__ import annotations

from typing import TYPE_CHECKING, cast

from axile.common.python_output import capture_python_output
from axile.common.serialization import to_payload
from axile.domain.execution import ExecutionKind
from axile.executor.session_closed import session_closed_scope
from axile.executor.termination import ExecutionTerminated
from axile.server._native._trading import StandardInput
from axile.server.account_runtime.replay import begin_replay_execution, end_replay_execution
from axile.server.account_runtime.runtime import AccountRuntime, bounded
from axile.server.context import Context, ContextSettings, PortfolioExecutor
from axile.server.execution.execution_algorithms import resolve_account_leverages, resolve_execution_algorithm_name
from axile.server.execution.input_persistence import (
    persist_post_execute_assets_sync,
    persist_pre_execute_input_sync,
    sanitize_execution_input,
)
from axile.server.execution.records import stage_execute_result_sync
from axile.server.native_store import native_call
from axile.server.portfolio_function import calculate_portfolio_target
from axile.server.portfolio_runner import PORTFOLIO_FUNCTION_TIMEOUT_SECONDS, calculate_market_portfolio

if TYPE_CHECKING:
    from axile.executor.ctp.ctp_execute import CTPExecutor


def _normalize(executor, account, data):
    standard = StandardInput.from_dict(data, channel_type=account.trade_channel)
    for name in ("_normalize_standard_input", "_normalize_connected_standard_input"):
        normalize = getattr(executor, name, None)
        if normalize:
            standard = normalize(standard)
    normalized = sanitize_execution_input(standard.to_dict())
    if not standard.last_target:
        normalized.pop("last_target", None)
    return standard, normalized


async def calculate_portfolio(
    runtime: AccountRuntime, account, code, *, execution_id=None, leverage_overrides=None, trial=False, output=None
):
    """复用同一轮的起始资产，离线试跑只提供独立行情。"""
    long, short = resolve_account_leverages(account)
    overrides = leverage_overrides or {}
    settings = ContextSettings(
        long_leverage=overrides.get("long_leverage", long),
        short_leverage=overrides.get("short_leverage", short),
        weight_precision=account.weight_precision,
    )
    if not execution_id and not runtime.ready:
        from axile.channels import get_channel
        from axile.server.execution.resident_connection import AccountConnectionUnavailable
        from axile.server.market_data import read_market_data

        if not trial or get_channel(str(account.trade_channel)).configure_market_data is None:
            raise AccountConnectionUnavailable("账户当前未就绪，无法读取组合资产")

        return await native_call(
            calculate_market_portfolio,
            code,
            settings,
            lambda symbols, timeout: read_market_data(
                str(account.trade_channel), account.account_config, symbols, timeout=timeout
            ),
            output=output,
        )

    def run():
        with runtime.prepared(account, execution_id, trigger_source="portfolio_calculation") as executor:
            ctp = cast("CTPExecutor", executor) if str(account.trade_channel) == "ctp" else None
            reference = ctp.get_valuation_quote if ctp is not None and not execution_id else None
            context = Context(
                cast(PortfolioExecutor, executor),
                settings=settings,
                reference_quote_reader=reference,
                use_reference_quotes=reference is not None and not trial,
                session_closed_symbol=ctp.closed_portfolio_symbol if ctp is not None and execution_id else None,
            )
            if execution_id:
                _ = context.account
            with capture_python_output(output):
                target = calculate_portfolio_target(code, context)
            target.closed_symbols = sorted(context.closed_symbols)
            target.reference_quotes = context.reference_quotes
            return target

    return await bounded(run, seconds=PORTFOLIO_FUNCTION_TIMEOUT_SECONDS)


async def execute(runtime: AccountRuntime, account, *, execution_id, frozen, data, trigger_source, notification, clear):
    """共用同步交易线程、冻结输入与暂存结果，调用前已通过交易准入。"""
    algorithm = (
        data["algorithm"].get("method", "SINGLE-MAKER")
        if clear
        else resolve_execution_algorithm_name(account, ExecutionKind.REBALANCE)
    )
    controller = runtime.controller
    assert controller is not None
    if not controller.is_requested():
        runtime.state.progress.status = "RUNNING"
        runtime.state.changed.set()

    def run():
        with runtime.prepared(
            account,
            execution_id,
            algorithm=algorithm,
            trigger_source=trigger_source,
            termination_controller=controller,
        ) as executor:
            return _trade(runtime, executor, account, execution_id, frozen, data, notification, clear)

    timeout = data.get("execution_timeout")
    return await bounded(run, seconds=timeout + 60 if timeout and timeout > 0 else 600)


def _trade(runtime: AccountRuntime, executor, account, execution_id, frozen, data, notification, clear):
    standard, normalized = (None, {}) if clear else _normalize(executor, account, data)
    runtime.state.report(execution_id, "snapshot")
    assets = to_payload(executor.initial_account_assets(standard), mode="json")
    symbols = tuple(row["symbol"] for row in assets["positions"]) if clear else tuple(standard.curr_target)
    begin_replay_execution(runtime, execution_id, symbols)
    identity = {"account_id": account.id, "execution_id": execution_id}
    reason = "failed"
    try:
        persist_pre_execute_input_sync(**identity, payload={**frozen, **normalized}, before_account_assets=assets)
        options = {"cleanup": False, "retain_runtime": True}
        if notification:
            options["notification_snapshot"] = notification
        if clear:
            output = executor.empty_positions(**options, **data)
            fields = None
        else:
            fields = {
                name: getattr(standard, name)
                for name in ("curr_target", "symbol_algorithms", "trade_rules", "forbidden_symbols", "risk_symbols")
            }
            output = executor.execute(standard, **options)
        result = to_payload(output, mode="json", exclude={"inputs"})
        reason = str(output.status)
        if session_closed_scope(result) != "all":
            runtime.state.report(execution_id, "settling")
        persist_post_execute_assets_sync(**identity, payload=result)
        stage_execute_result_sync(**identity, result=result)
        return output, fields
    except ExecutionTerminated as exc:
        reason = "terminated"
        if exc.raw_result is not None:
            stage_execute_result_sync(**identity, result={**exc.raw_result, "outcome": reason})
        raise
    finally:
        end_replay_execution(runtime, reason)
