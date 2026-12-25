"""运行多进程执行 worker 的命令分派入口.

该文件只保留 worker 命令级骨架：解析请求、准备执行器、写审计、
回传响应和清理运行时。状态复用与响应规范化逻辑下沉到相邻辅助模块。
"""

from __future__ import annotations

import os
import threading
import traceback
from functools import partial
from multiprocessing.connection import Connection
from typing import cast

from loguru import logger

from axile.common.config import settings
from axile.common.python_output import capture_python_output
from axile.common.serialization import from_payload, to_payload
from axile.domain.execution import ExecutionKind
from axile.executor.abstract_executor.base import AbstractExecutor
from axile.executor.account_control.models import AccountControlContextKind, AccountControlSource
from axile.executor.algorithms.utils.clock import clock_monotonic, get_default_clock
from axile.executor.instrument_catalog import CatalogError
from axile.executor.live_risk import LiveRiskBudget
from axile.executor.models.portfolio_target import PortfolioTarget
from axile.executor.models.unified_account_assets import UnifiedAccountAssets
from axile.executor.models.unified_input import UnifiedStandardInput
from axile.executor.models.unified_output import UnifiedStandardOutput
from axile.executor.session_closed import session_closed_scope
from axile.executor.termination import ExecutionTerminated
from axile.server.context import Context, ContextSettings, PortfolioExecutor
from axile.server.db.models import now_str
from axile.server.db.models.account import AccountSnapshot
from axile.server.execution.authority import account_lock_path, exclusive_owner, require_authority
from axile.server.execution.execution_algorithms import resolve_account_leverages, resolve_execution_algorithm_name
from axile.server.execution.input_persistence import sanitize_execution_input
from axile.server.execution.records import stage_execute_result_sync
from axile.server.execution.resident_connection import disconnect_resident_executor, executor_config_signature
from axile.server.execution.worker_backend.catalog import RemoteCatalogProvider
from axile.server.execution.worker_backend.protocol import (
    WorkerBackendErrorPayload,
    WorkerBackendRequest,
    WorkerBackendResponse,
    WorkerReplayControl,
    WorkerReplayStatus,
    WorkerTerminationSignal,
)
from axile.server.execution.worker_backend.worker_audit import (
    _append_empty_positions_pre_execute_audit,
    _append_failed_audit,
    _append_success_audit,
    _append_trade_pre_execute_audit,
)
from axile.server.execution.worker_backend.worker_responses import (
    _build_error_payload,
    _build_result_response,
    _build_terminated_response,
    _dump_output_payload,
    _handle_worker_command_failure,
)
from axile.server.execution.worker_backend.worker_state import (
    _activate_worker_termination,
    _clear_worker_termination,
    _close_executor,
    _close_state_executor,
    _finalize_executor,
    _request_worker_termination,
    _resolve_prepared_executor,
    _WorkerBackendState,
)
from axile.server.native_store import native_operation_sync
from axile.server.portfolio_function import PortfolioFunctionError, calculate_portfolio_target
from axile.server.portfolio_runner import PORTFOLIO_FUNCTION_TIMEOUT_SECONDS

_SYMBOL_FIELDS = (
    "curr_target",
    "symbol_algorithms",
    "trade_rules",
    "forbidden_symbols",
    "risk_symbols",
)


def _finalize_with_orders(executor: object | None, state: _WorkerBackendState) -> None:
    """人工操作增量刷盘结束后，再收尾本次交易 guard。"""
    if executor is not None and hasattr(executor, "_live_order_authority"):
        setattr(executor, "_live_order_authority", None)
        setattr(executor, "_live_deadline", None)
        setattr(executor, "_live_risk_budget", None)
    with state.resource_lock:
        try:
            _finalize_executor(executor if executor is not None else state.executor)
        except Exception:
            state.requires_worker_restart = True
            logger.exception("执行上下文清理失败，保留当前结果并回收 worker")


def _handle_prepare(request: WorkerBackendRequest, state: _WorkerBackendState) -> WorkerBackendResponse:
    """创建或复用账户执行器，并返回通道准备结果。"""
    account = from_payload(AccountSnapshot, request.account_payload)
    expected = str(request.payload.get("expected_trading_day", "") or "") or None
    executor = None
    termination_controller = _activate_worker_termination(state, request.execution_id)
    try:
        executor = _resolve_prepared_executor(
            state=state,
            account=account,
            execution_id=request.execution_id or request.request_id,
            audit_context={"request_id": request.request_id, "trigger_source": "prepare"},
            context_kind=AccountControlContextKind.EXECUTION
            if request.execution_id
            else AccountControlContextKind.ACCOUNT_OPERATION,
            source=AccountControlSource.ALGORITHM if request.execution_id else AccountControlSource.CONNECTION_PREPARE,
            termination_controller=termination_controller,
            force_reconnect=bool(request.payload.get("force_reconnect", False)),
        )
        if expected and str(account.trade_channel) == "ctp":
            trading_day = str(getattr(executor, "_trading_day", "") or "")
            if trading_day != expected:
                raise RuntimeError(f"柜台交易日不匹配: expected={expected}, actual={trading_day or 'unknown'}")
        return WorkerBackendResponse(
            request_id=request.request_id,
            kind="result",
            output_payload={
                "ready": True,
                "trading_day": str(getattr(executor, "_trading_day", "") or ""),
            },
        )
    except ExecutionTerminated as exc:
        return _build_terminated_response(
            request_id=request.request_id,
            account=account,
            exc=exc,
        )
    except Exception as exc:  # noqa: BLE001 - IPC 边界统一返回结构化错误
        error = _build_error_payload(exc)
        if error.reason_code != "CTP_NOT_INITIALIZED":
            # IPC 只传安全文案；故障的技术上下文保留在 worker 日志。
            logger.opt(exception=exc).error("账户通道准备失败 account_id={}", account.id)
        return WorkerBackendResponse(
            request_id=request.request_id,
            kind="error",
            channel_type=account.trade_channel,
            error=error,
        )
    finally:
        _finalize_with_orders(executor, state)
        _clear_worker_termination(state, request.execution_id)


def _capture_before_account_snapshot(
    executor: object, *, standard_input: UnifiedStandardInput | None = None
) -> dict[str, object] | None:
    """执行前拉取一次账户快照作为对账基线（worker 同步路径）.

    Parameters
    ----------
    executor : object
        已就绪的执行器实例。
    standard_input : UnifiedStandardInput or None
        调仓输入，供渠道选择账户快照的取价方式。

    Returns
    -------
    dict[str, object] | None
        账户快照的 JSON 化内容；读取失败或执行器不支持时返回 ``None``（由下游按
        ``unavailable`` 处理），不影响执行主线。
    """
    get_account_assets = getattr(executor, "get_account_assets", None)
    if not callable(get_account_assets):
        return None
    try:
        if standard_input is not None and isinstance(executor, AbstractExecutor):
            assets = executor._get_pre_execute_account_assets(standard_input)
        else:
            assets = cast(UnifiedAccountAssets, get_account_assets())
    except Exception as exc:  # noqa: BLE001
        if bool(getattr(exc, "requires_session_recovery", False)):
            raise
        logger.warning(f"执行前账户快照读取失败，将标记为 unavailable: {exc}")
        return None
    return cast("dict[str, object]", to_payload(assets, mode="json"))


def _handle_account_read(
    request: WorkerBackendRequest,
    state: _WorkerBackendState,
) -> WorkerBackendResponse:
    """通过已就绪的账户连接查询数据。"""
    account = from_payload(AccountSnapshot, request.account_payload)
    executor = None
    try:
        executor = _resolve_prepared_executor(
            state=state,
            account=account,
            execution_id=request.execution_id or request.request_id,
            audit_context={"request_id": request.request_id, "trigger_source": "account_assets"},
            context_kind=AccountControlContextKind.EXECUTION
            if request.execution_id
            else AccountControlContextKind.ACCOUNT_OPERATION,
            source=AccountControlSource.ALGORITHM if request.execution_id else AccountControlSource.ACCOUNT_ASSETS,
            allow_recovery=False,
            allow_connect=False,
        )
        if request.command in {
            "query_margin_rates",
            "query_signal_rates",
            "query_commission_rates",
            "query_settlement_info",
            "query_valuation_quotes",
            "query_product_instruments",
        }:
            from axile.executor.ctp.ctp_execute import CTPExecutor

            ctp = cast(CTPExecutor, executor)
            if request.command == "query_product_instruments":
                rows = ctp._query_catalog(
                    cast(list[str], request.payload["argument"]),
                    cast(float, request.payload["timeout_seconds"]),
                    by_product=True,
                )
                output = {"rows": [row.wire() for row in rows]}
            elif request.command == "query_valuation_quotes":
                deadline = clock_monotonic() + cast(float, request.payload["timeout_seconds"])
                output = {}
                for symbol in cast(list[str], request.payload["argument"]):
                    if clock_monotonic() >= deadline:
                        break
                    try:
                        quote = ctp.get_valuation_quote(symbol)
                    except (CatalogError, ValueError):
                        continue
                    output[symbol] = to_payload(quote, mode="json")
            else:
                query = {
                    "query_margin_rates": ctp.query_margin_rates,
                    "query_signal_rates": ctp.query_signal_rates,
                    "query_commission_rates": ctp.query_commission_rates,
                    "query_settlement_info": ctp.query_settlement_info,
                }[request.command]
                output = query(str(request.payload["argument"]))
        elif request.command == "get_income_statement":
            entries = cast(AbstractExecutor, executor).get_income_statement(str(request.payload["day"]))
            output = {"rows": [to_payload(entry, mode="json") for entry in entries]}
        elif request.command == "get_account_cash_flows":
            flows = cast(AbstractExecutor, executor).get_account_cash_flows()
            output = {"rows": [to_payload(flow, mode="json") for flow in flows]}
        else:
            assets = cast(AbstractExecutor, executor).get_account_assets()
            output = to_payload(assets, mode="json")
        return WorkerBackendResponse(
            request_id=request.request_id,
            kind="result",
            output_payload=cast("dict[str, object]", output),
            channel_type=account.trade_channel,
        )
    except Exception as exc:  # noqa: BLE001 - IPC 边界统一返回结构化错误
        return WorkerBackendResponse(
            request_id=request.request_id,
            kind="error",
            channel_type=account.trade_channel,
            error=_build_error_payload(exc),
        )
    finally:
        _finalize_with_orders(executor, state)


def _handle_calculate_portfolio(
    request: WorkerBackendRequest,
    state: _WorkerBackendState,
) -> WorkerBackendResponse:
    """使用账户常驻执行器运行可信的自定义组合函数.

    manager 在试跑返回普通脚本错误后仍保留常驻连接。组合函数超时由 watchdog
    直接终止当前进程。
    """
    account = from_payload(AccountSnapshot, request.account_payload)
    executor = None
    calculation_finished = threading.Event()
    is_account_operation = request.execution_id is None
    try:
        executor = _resolve_prepared_executor(
            state=state,
            account=account,
            execution_id=request.request_id if is_account_operation else request.execution_id,
            audit_context={
                "execution_id": request.execution_id,
                "account_id": account.id,
                "channel": str(account.trade_channel),
                "trigger_source": "portfolio_calculation",
            },
            context_kind=AccountControlContextKind.ACCOUNT_OPERATION
            if is_account_operation
            else AccountControlContextKind.EXECUTION,
            source=AccountControlSource.ACCOUNT_ASSETS if is_account_operation else AccountControlSource.ALGORITHM,
            allow_connect=not is_account_operation,
        )
        code = str(request.payload.get("code", ""))
        watchdog = threading.Thread(
            target=_terminate_stuck_portfolio_calculation,
            args=(calculation_finished, PORTFOLIO_FUNCTION_TIMEOUT_SECONDS),
            name=f"axile-portfolio-watchdog-{account.id}",
            daemon=True,
        )
        watchdog.start()
        long_leverage, short_leverage = resolve_account_leverages(account)
        overrides = cast("dict[str, float]", request.payload.get("leverage_overrides", {}))
        is_trial = request.payload.get("trial") is True
        reference_quote_reader = None
        session_closed_symbol = None
        if str(account.trade_channel) == "ctp":
            from axile.executor.ctp.ctp_execute import CTPExecutor

            ctp = cast(CTPExecutor, executor)
            if is_account_operation:
                reference_quote_reader = partial(ctp.get_valuation_quote, require_specs=is_trial)
            else:
                session_closed_symbol = ctp.closed_portfolio_symbol
        context = Context(
            cast("PortfolioExecutor", executor),
            reference_quote_reader=reference_quote_reader,
            use_reference_quotes=reference_quote_reader is not None and not is_trial,
            session_closed_symbol=session_closed_symbol,
            settings=ContextSettings(
                long_leverage=overrides.get("long_leverage", long_leverage),
                short_leverage=overrides.get("short_leverage", short_leverage),
                weight_precision=account.weight_precision,
            ),
        )
        try:
            output: dict[str, str] | None = {} if request.payload.get("capture_output") else None
            with capture_python_output(output):
                prefix = request.payload.get("cache_prefix") if is_trial and not request.execution_id else None
                result = calculate_portfolio_target(
                    code, context, cache_prefix=prefix if isinstance(prefix, str) else None, output=output
                )
        except PortfolioFunctionError as exc:
            result = exc
        reference_quotes = context.reference_quotes
        return WorkerBackendResponse(
            request_id=request.request_id,
            kind="result",
            output_payload={
                "portfolio_result": {"mode": result.mode, "targets": result.targets}
                if isinstance(result, PortfolioTarget)
                else result,
                **({"portfolio_closed_symbols": sorted(context.closed_symbols)} if context.closed_symbols else {}),
                **({"reference_quotes": reference_quotes} if reference_quotes else {}),
                **({"output": output} if output is not None else {}),
            },
            channel_type=account.trade_channel,
        )
    except Exception as exc:  # noqa: BLE001 - IPC 边界统一返回结构化错误
        return WorkerBackendResponse(
            request_id=request.request_id,
            kind="error",
            channel_type=account.trade_channel,
            error=_build_error_payload(exc),
        )
    finally:
        calculation_finished.set()
        _finalize_with_orders(executor, state)


def _terminate_stuck_portfolio_calculation(finished: threading.Event, timeout: float) -> None:
    """组合函数超过墙钟上限时立即终止其所在 worker."""
    if not get_default_clock().event_wait(finished, timeout):
        os._exit(124)


def _execute_trade_with_audit(
    *,
    account: AccountSnapshot,
    execution_id: str | None,
    algorithm_name: str,
    trigger_source: str,
    audit_input: dict[str, object],
    standard_input: UnifiedStandardInput,
    executor: object,
    notification_snapshot: dict[str, object] | None,
) -> UnifiedStandardOutput:
    """同步冻结调仓证据，内置 CTP 使用首次规划读取的账户快照。"""
    execute = getattr(executor, "execute")
    options = {"notification_snapshot": notification_snapshot} if notification_snapshot else {}
    started = None
    if (
        execution_id
        and account.trade_channel == "ctp"
        and getattr(execute, "__func__", None) is AbstractExecutor.execute
    ):
        from axile.executor.ctp.ctp_execute import CTPExecutor

        if type(executor) is CTPExecutor:
            started = executor.next_audit_seq(), now_str()

    def write_audit(before_account_assets: dict[str, object] | None) -> bool:
        return _append_trade_pre_execute_audit(
            account=account,
            execution_id=execution_id,
            algorithm_name=algorithm_name,
            trigger_source=trigger_source,
            audit_input=audit_input,
            standard_input=standard_input,
            executor=executor,
            before_account_assets=before_account_assets,
            started=started,
        )

    if started is None:
        if not write_audit(_capture_before_account_snapshot(executor, standard_input=standard_input)):
            raise RuntimeError("调仓执行前审计未完整写入")
        return cast(UnifiedStandardOutput, execute(standard_input, cleanup=False, retain_runtime=True, **options))

    audit_attempted = False

    def persist_planning_assets(assets: UnifiedAccountAssets) -> None:
        nonlocal audit_attempted
        if audit_attempted:  # 撤单期间成交会重新规划，执行前快照只写一次。
            return
        audit_attempted = True
        if not write_audit(cast("dict[str, object]", to_payload(assets, mode="json"))):
            raise RuntimeError("调仓执行前审计未完整写入")

    try:
        output = cast(
            UnifiedStandardOutput,
            execute(
                standard_input,
                cleanup=False,
                retain_runtime=True,
                _on_planning_assets=persist_planning_assets,
                **options,
            ),
        )
    except Exception:
        if not audit_attempted:
            # 连接恢复和提前终止应保留原始原因，此时没有可复用的规划快照。
            try:
                if not write_audit(None):
                    logger.error("规划前退出的调仓审计未完整写入 execution_id={}", execution_id)
            except Exception:
                logger.exception("规划前退出的调仓审计写入失败 execution_id={}", execution_id)
        raise

    if not audit_attempted and not write_audit(_capture_before_account_snapshot(executor)):
        raise RuntimeError("休市调仓审计未完整写入")
    return output


def _pending_evidence(account: AccountSnapshot) -> dict[str, object]:
    evidence = native_operation_sync("execution_read", {"op": "reconciliation", "account_id": account.id})
    if evidence["pending_positions"] or evidence["pending_order_terminals"]:
        logger.warning("账户存在待核对证据，核对通过前禁止报单 account_id={}", account.id)
    return evidence


def _bind_execution_authority(executor: object, account: AccountSnapshot, request: WorkerBackendRequest) -> None:
    deadline = cast("float | None", request.payload.get("execution_deadline"))

    def authorize() -> None:
        if getattr(executor, "_live_order_authority", None) is not authorize:
            raise RuntimeError("委托所属执行已结束，禁止迟到报单")
        require_authority(
            account,
            request.execution_id,
            deadline,
            kind="clear_positions" if request.command == "empty_positions" else "rebalance",
        )

    if settings.live_risk_limits:
        limits = settings.live_risk_limits.get(str(account.id))
        if limits is None:
            raise RuntimeError("账户未配置实盘风险限额，拒绝执行")
        setattr(executor, "_live_risk_budget", LiveRiskBudget(limits, clearing=request.command == "empty_positions"))
    setattr(executor, "_live_order_authority", authorize)
    authorize()
    setattr(executor, "_live_deadline", deadline)


def _handle_execute_trade(
    request: WorkerBackendRequest,
    state: _WorkerBackendState,
) -> WorkerBackendResponse:
    """处理单次 `execute_trade` 命令.

    Parameters
    ----------
    request : WorkerBackendRequest
        主进程发来的调仓命令。
    state : _WorkerBackendState
        worker 当前缓存状态。

    Returns
    -------
    WorkerBackendResponse
        对应的成功、终止或失败响应。
    """
    account = from_payload(AccountSnapshot, request.account_payload)
    standard_input = UnifiedStandardInput.from_dict(
        cast(dict[str, object], request.payload["standard_input"]),
        channel_type=account.trade_channel,
    )
    audit_context = cast(dict[str, object], cast(dict[str, object], standard_input.extra).get("audit", {}))
    algorithm_name = resolve_execution_algorithm_name(account, ExecutionKind.REBALANCE)
    trigger_source = cast(str, request.payload["trigger_source"])
    audit_input = cast(dict[str, object], request.payload["audit_input"])
    notification_snapshot = cast("dict[str, object] | None", request.payload.get("notification_snapshot"))
    executor = None
    state.progress.begin(request.execution_id, state.connection_collector.binding)
    termination_controller = _activate_worker_termination(state, request.execution_id)
    normalized_symbol_fields: dict[str, object] | None = None
    replay_end_reason = "completed"
    from axile.server.execution.worker_backend.replay import begin_worker_replay_execution, end_worker_replay_execution

    try:
        # worker 入口只保留命令级主线，具体的状态准备和审计细节都下沉到专用模块。
        executor = _resolve_prepared_executor(
            state=state,
            account=account,
            execution_id=request.execution_id,
            audit_context=audit_context,
            termination_controller=termination_controller,
        )
        _bind_execution_authority(executor, account, request)
        # 登录与排队期间可能有迟到回报。以 worker 获得独占权后的同一读事务为准。
        standard_input.extra.update(_pending_evidence(account))
        normalize = getattr(executor, "_normalize_standard_input", lambda value: value)
        normalize_connected = getattr(executor, "_normalize_connected_standard_input", lambda value: value)
        standard_input = cast(UnifiedStandardInput, normalize(standard_input))
        standard_input = cast(UnifiedStandardInput, normalize_connected(standard_input))
        begin_worker_replay_execution(state, request.execution_id, tuple(standard_input.curr_target))
        normalized_symbol_fields = {field: getattr(standard_input, field) for field in _SYMBOL_FIELDS}
        normalized_audit = sanitize_execution_input(standard_input.to_dict())
        if not standard_input.last_target:
            normalized_audit.pop("last_target", None)
        audit_input = {**audit_input, **normalized_audit}
        state.progress.report(request.execution_id, "snapshot")
        output = _execute_trade_with_audit(
            account=account,
            execution_id=request.execution_id,
            algorithm_name=algorithm_name,
            trigger_source=trigger_source,
            audit_input=audit_input,
            standard_input=standard_input,
            executor=executor,
            notification_snapshot=notification_snapshot,
        )
        replay_end_reason = str(output.status)
        result = _dump_output_payload(output)
        if session_closed_scope(result) != "all":
            state.progress.report(request.execution_id, "settling")
        _append_success_audit(
            account=account,
            execution_id=request.execution_id,
            algorithm_name=algorithm_name,
            output=output,
            result=result,
            executor=executor,
        )
        return _build_result_response(
            request_id=request.request_id,
            result=result,
            normalized_symbol_fields=normalized_symbol_fields,
        )
    except ExecutionTerminated as exc:
        replay_end_reason = "terminated"
        if request.execution_id and exc.raw_result is not None:
            stage_execute_result_sync(
                account_id=cast(int, account.id),
                execution_id=request.execution_id,
                result={**exc.raw_result, "outcome": "terminated"},
            )
        return _build_terminated_response(
            request_id=request.request_id,
            account=account,
            exc=exc,
        )
    except Exception as exc:  # noqa: BLE001
        replay_end_reason = "failed"
        return _handle_worker_command_failure(
            request=request,
            account=account,
            algorithm_name=algorithm_name,
            executor=executor,
            trigger_source=trigger_source,
            exc=exc,
            log_message="worker backend execute_trade 失败",
            append_failed_audit=_append_failed_audit,
            normalized_symbol_fields=normalized_symbol_fields,
        )
    finally:
        end_worker_replay_execution(state, replay_end_reason)
        _finalize_with_orders(executor, state)
        _clear_worker_termination(state, request.execution_id)


def _handle_empty_positions(
    request: WorkerBackendRequest,
    state: _WorkerBackendState,
) -> WorkerBackendResponse:
    """处理单次 `empty_positions` 命令.

    Parameters
    ----------
    request : WorkerBackendRequest
        主进程发来的清仓命令。
    state : _WorkerBackendState
        worker 当前缓存状态。

    Returns
    -------
    WorkerBackendResponse
        对应的成功、终止或失败响应。
    """
    account = from_payload(AccountSnapshot, request.account_payload)
    empty_kwargs = cast(dict[str, object], request.payload["empty_kwargs"])
    resolved_algorithm = cast(dict[str, object], empty_kwargs["algorithm"])
    audit_context = cast(
        dict[str, object],
        cast(dict[str, object], cast(dict[str, object], empty_kwargs["extra"])["audit"]),
    )
    algorithm_name = str(resolved_algorithm.get("method", "SINGLE-MAKER"))
    audit_input = cast(dict[str, object], request.payload["audit_input"])
    notification_snapshot = cast("dict[str, object] | None", request.payload.get("notification_snapshot"))
    executor = None
    state.progress.begin(request.execution_id, state.connection_collector.binding)
    termination_controller = _activate_worker_termination(state, request.execution_id)
    replay_end_reason = "completed"
    from axile.server.execution.worker_backend.replay import begin_worker_replay_execution, end_worker_replay_execution

    try:
        # 清仓和调仓共用同一套外层骨架，差异只保留在请求解析、pre-audit 和真实调用上。
        executor = _resolve_prepared_executor(
            state=state,
            account=account,
            execution_id=request.execution_id,
            audit_context=audit_context,
            termination_controller=termination_controller,
        )
        _bind_execution_authority(executor, account, request)
        cast(dict, empty_kwargs["extra"]).update(_pending_evidence(account))
        audit_input = sanitize_execution_input(empty_kwargs)
        state.progress.report(request.execution_id, "snapshot")
        before_account_assets = _capture_before_account_snapshot(executor)
        positions = before_account_assets.get("positions", []) if before_account_assets is not None else []
        positions = positions if isinstance(positions, list) else []
        symbols = tuple(str(row["symbol"]) for row in positions if isinstance(row, dict) and row.get("symbol"))
        begin_worker_replay_execution(state, request.execution_id, symbols)
        _append_empty_positions_pre_execute_audit(
            account=account,
            execution_id=request.execution_id,
            algorithm_name=algorithm_name,
            executor=executor,
            audit_input=audit_input,
            before_account_assets=before_account_assets,
        )
        empty_positions = getattr(executor, "empty_positions")
        output = cast(
            UnifiedStandardOutput,
            empty_positions(
                cleanup=False,
                retain_runtime=True,
                **({"notification_snapshot": notification_snapshot} if notification_snapshot else {}),
                **empty_kwargs,
            ),
        )
        replay_end_reason = str(output.status)
        result = _dump_output_payload(output)
        if session_closed_scope(result) != "all":
            state.progress.report(request.execution_id, "settling")
        _append_success_audit(
            account=account,
            execution_id=request.execution_id,
            algorithm_name=algorithm_name,
            output=output,
            result=result,
            executor=executor,
        )
        return _build_result_response(request_id=request.request_id, result=result)
    except ExecutionTerminated as exc:
        replay_end_reason = "terminated"
        return _build_terminated_response(
            request_id=request.request_id,
            account=account,
            exc=exc,
        )
    except Exception as exc:  # noqa: BLE001
        replay_end_reason = "failed"
        return _handle_worker_command_failure(
            request=request,
            account=account,
            algorithm_name=algorithm_name,
            executor=executor,
            trigger_source="empty_positions",
            exc=exc,
            log_message="worker backend empty_positions 失败",
            append_failed_audit=_append_failed_audit,
        )
    finally:
        end_worker_replay_execution(state, replay_end_reason)
        _finalize_with_orders(executor, state)
        _clear_worker_termination(state, request.execution_id)


def _handle_shutdown(
    request: WorkerBackendRequest,
    state: _WorkerBackendState,
) -> WorkerBackendResponse:
    """处理 worker 显式关闭请求.

    Parameters
    ----------
    request : WorkerBackendRequest
        当前关闭请求。
    state : _WorkerBackendState
        worker 运行时状态。

    Returns
    -------
    WorkerBackendResponse
        关闭确认响应。
    """
    reason = str(request.payload.get("reason", "manager_shutdown"))
    with state.resource_lock:
        if state.executor is not None:
            _close_state_executor(state)
            state.executor = None
            state.account_id = None
            state.config_signature = None
    try:
        replay_draining = (
            state.replay_recorder is not None and state.replay_recorder.status().get("recording_id") is not None
        )
    except Exception:  # noqa: BLE001 - 状态不可用时保留收尾机会
        replay_draining = state.replay_recorder is not None
    return WorkerBackendResponse(
        request_id=request.request_id,
        kind="result",
        output_payload={
            "shutdown": True,
            "reason": reason,
            "replay_draining": replay_draining,
        },
    )


def _handle_worker_request(
    request: WorkerBackendRequest,
    state: _WorkerBackendState,
) -> WorkerBackendResponse:
    """分派并执行单个 worker 请求.

    Parameters
    ----------
    request : WorkerBackendRequest
        主进程发来的请求。
    state : _WorkerBackendState
        worker 当前运行时状态。

    Returns
    -------
    WorkerBackendResponse
        对应响应对象。
    """
    if request.command == "prepare":
        return _handle_prepare(request, state)
    if request.command in {
        "get_account_assets",
        "get_account_cash_flows",
        "get_income_statement",
        "query_margin_rates",
        "query_signal_rates",
        "query_commission_rates",
        "query_settlement_info",
        "query_valuation_quotes",
        "query_product_instruments",
    }:
        return _handle_account_read(request, state)
    if request.command == "calculate_portfolio":
        return _handle_calculate_portfolio(request, state)
    if request.command in {"execute_trade", "empty_positions"}:
        account = from_payload(AccountSnapshot, request.account_payload)
        with exclusive_owner(account_lock_path(account)):
            require_authority(
                account,
                request.execution_id,
                cast("float | None", request.payload.get("execution_deadline")),
                kind="clear_positions" if request.command == "empty_positions" else "rebalance",
            )
            if request.command == "execute_trade":
                return _handle_execute_trade(request, state)
            return _handle_empty_positions(request, state)
    if request.command == "disconnect":
        account = from_payload(AccountSnapshot, request.account_payload)
        with state.resource_lock:
            state.account_id, state.config_signature = account.id, executor_config_signature(account)
            state.connection_observer = state.connection_collector.observe_session
            disconnect_resident_executor(state, close=_close_executor)
        return WorkerBackendResponse(
            request_id=request.request_id, kind="result", output_payload={"disconnected": True}
        )
    return _handle_shutdown(request, state)


def _sample_equity(state: _WorkerBackendState, subscribed: bool) -> dict[str, object] | None:
    """CTP 页面订阅可在执行期间从监控线程采样。"""
    executor = state.executor

    def can_sample() -> bool:
        if state.disconnected or state.executor is not executor:
            return False
        if subscribed and getattr(executor, "channel_type", None) == "ctp":
            return True
        return not state.request_active and state.active_execution_id is None

    estimate = getattr(executor, "estimate_equity", None)
    if not estimate or not can_sample():
        return None
    sample = estimate(subscribed=subscribed)
    return sample if can_sample() else None


def _run_termination_control_loop(connection: Connection, state: _WorkerBackendState) -> None:
    """监听独立控制管道，使业务请求阻塞时仍能接收终止信号."""
    try:
        while True:
            signal = connection.recv()
            if signal is None:
                return
            if isinstance(signal, WorkerTerminationSignal):
                _request_worker_termination(state, signal)
            elif isinstance(signal, WorkerReplayControl):
                from axile.server.execution.worker_backend.replay import configure_worker_replay, worker_replay_status

                status = (
                    configure_worker_replay(state, signal.config)
                    if signal.config is not None
                    else worker_replay_status(state)
                )
                if signal.request_id is not None:
                    connection.send(WorkerReplayStatus(signal.request_id, status))
    except (EOFError, OSError):
        return
    except BaseException as exc:  # noqa: BLE001 - IPC 最外层必须保留所有进程退出原因
        # 线程异常默认只走 threading.excepthook 写 stderr，多进程管道下容易被
        # 其他输出撕碎；必须兜底写入 loguru，完整堆栈才能落进日志文件。
        logger.opt(exception=exc).error(
            "控制管道监听线程异常退出 | account_id={}",
            state.account_id,
        )


def _bind_worker_session(state, binding, request) -> None:
    """新 worker 继承持久化的主动断开意愿，旧实例不再参与当前状态。"""
    from axile.server.connection_state import ConnectionCollector

    with state.resource_lock:
        if state.connection_collector.binding == binding:
            return
        state.connection_collector = ConnectionCollector(binding)
        if binding and binding.manually_disconnected and not state.connection_attempted:
            account = from_payload(AccountSnapshot, request.account_payload)
            state.account_id, state.config_signature = account.id, executor_config_signature(account)
            state.disconnected = state.connection_attempted = True


def _start_worker_state(
    account_id: int,
    quota_connection: Connection | None,
    orders_connection: Connection | None,
    monitor_connection: Connection | None,
) -> _WorkerBackendState:
    """初始化账户状态和独立的流控、委托与监控管道。"""
    from axile.server.execution.worker_backend.quota import QuotaClient

    state = _WorkerBackendState(account_id=account_id)
    if quota_connection is not None:
        state.quota_client = QuotaClient(quota_connection)
    if orders_connection is not None:
        from axile.server.execution.worker_backend.orders import serve_orders

        threading.Thread(
            target=serve_orders, args=(orders_connection, state), daemon=True, name=f"axile-worker-orders-{account_id}"
        ).start()
    if monitor_connection is not None:
        from axile.server.account_control.ipc import serve
        from axile.server.execution.worker_backend.order_monitor import sample_orders

        threading.Thread(
            target=serve,
            args=(
                monitor_connection,
                account_id,
                lambda: state.connection_collector.snapshot(),
                lambda: sample_orders(state),
                state.progress.snapshot,
                lambda subscribed: _sample_equity(state, subscribed),
            ),
            daemon=True,
            name=f"axile-worker-monitor-{account_id}",
        ).start()
    return state


def run_worker_backend_loop(
    connection: Connection,
    account_id: int,
    control_connection: Connection,
    catalog_connection: Connection | None = None,
    monitor_connection: Connection | None = None,
    orders_connection: Connection | None = None,
    quota_connection: Connection | None = None,
) -> None:
    """运行多进程 worker 的阻塞请求循环.

    Parameters
    ----------
    connection : Connection
        与主进程通信的管道连接。
    account_id : int
        该 worker 绑定的账户标识。
    """
    from axile.server.connection_state import ConnectionBinding
    from axile.server.core.log_config import setup_logging, shutdown_logging

    setup_logging()
    state = _start_worker_state(account_id, quota_connection, orders_connection, monitor_connection)
    catalog = RemoteCatalogProvider(catalog_connection) if catalog_connection is not None else None
    state.catalog_provider = catalog
    control_thread = threading.Thread(
        target=_run_termination_control_loop,
        args=(control_connection, state),
        name=f"axile-worker-control-{account_id}",
        daemon=True,
    )
    control_thread.start()
    logger.info("worker 启动 | account_id={}", account_id)
    current_request: WorkerBackendRequest | None = None
    try:
        while True:
            try:
                raw_request = connection.recv()
            except EOFError:
                break

            if raw_request is None:
                break

            current_request = cast(WorkerBackendRequest, raw_request)
            if catalog is not None:
                catalog.request_id = current_request.request_id
            binding = (
                ConnectionBinding(
                    account_id=int(str(current_request.connection_binding["account_id"])),
                    config_key=str(current_request.connection_binding["config_key"]),
                    instance_id=str(current_request.connection_binding["instance_id"]),
                    manually_disconnected=bool(current_request.connection_binding.get("manually_disconnected", False)),
                )
                if current_request.connection_binding
                else None
            )
            state.request_active = True
            try:
                _bind_worker_session(state, binding, current_request)
                if current_request.replay_config is not None:
                    from axile.server.execution.worker_backend.replay import configure_worker_replay

                    configure_worker_replay(state, current_request.replay_config)
                response = _handle_worker_request(current_request, state)
            finally:
                state.request_active = False
            response.connection_snapshot = state.connection_collector.snapshot()
            response.requires_worker_restart = (
                response.requires_worker_restart
                or state.requires_worker_restart
                or (catalog is not None and catalog.failed)
                or (quota_connection is not None and quota_connection.closed)
            )
            if quota_connection is not None and current_request.command == "shutdown":
                quota_connection.close()
            # 先回响应，再按 shutdown 命令退出循环，保证主进程一定能收到确认消息。
            connection.send(response)
            if current_request.command == "shutdown" or response.requires_worker_restart:
                break
            current_request = None
    except BaseException as exc:  # noqa: BLE001 - IPC 最外层必须保留所有进程退出原因
        request_id = current_request.request_id if current_request is not None else "unknown"
        logger.opt(exception=exc).critical(
            "未捕获异常 | account_id={} request_id={} command={}",
            account_id,
            request_id,
            current_request.command if current_request is not None else "unknown",
        )
        try:
            connection.send(
                WorkerBackendResponse(
                    request_id=request_id,
                    kind="error",
                    requires_worker_restart=True,
                    error=WorkerBackendErrorPayload(
                        type=exc.__class__.__name__,
                        message=str(exc) or repr(exc),
                        technical_detail=str(exc),
                        traceback="".join(traceback.format_exception(exc)),
                        retryable=False,
                    ),
                )
            )
        except Exception as send_exc:  # noqa: BLE001 - 管道可能已经断开
            logger.opt(exception=send_exc).error(
                "未捕获异常响应发送失败 | account_id={} request_id={}",
                account_id,
                request_id,
            )
    finally:
        from axile.server.execution.worker_backend.replay import close_worker_replay

        close_worker_replay(state)
        try:
            with state.resource_lock:
                _close_executor(state.executor)
        except BaseException as close_exc:  # noqa: BLE001 - 清理异常也必须可见
            logger.opt(exception=close_exc).error(
                "执行器清理失败 | account_id={}",
                account_id,
            )
        if catalog is not None:
            catalog.stop()
        try:
            connection.close()
        except OSError as close_exc:
            logger.opt(exception=close_exc).error(
                "管道关闭失败 | account_id={}",
                account_id,
            )
        try:
            control_connection.close()
        except OSError:
            pass
        if quota_connection is not None:
            quota_connection.close()
        logger.info("worker 退出 | account_id={}", account_id)
        shutdown_logging()
