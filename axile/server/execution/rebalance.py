"""
编排调仓 execution 的输入解析与入口流程.

该模块准备调仓输入、调用账户 worker 并归档结果。队列认领与任务收尾由 lifecycle 负责。
"""

import re
from dataclasses import dataclass
from datetime import datetime
from hashlib import sha256
from typing import Any, cast

import loguru

from axile.channels.gm_sessions import SHANGHAI, gm_session_context
from axile.common.gm_symbols import normalize_gm_standard_input
from axile.common.serialization import from_payload, to_payload
from axile.common.trade_channel import TradeChannel
from axile.domain.execution import ExecutionKind
from axile.executor.algorithms.exceptions import execution_error_message
from axile.executor.algorithms.utils.clock import clock_now
from axile.executor.ctp_product_sessions import decide_ctp_product_session, get_ctp_product_sessions
from axile.executor.models.portfolio_target import PortfolioTarget, TargetMode, normalize_target_weights
from axile.executor.models.unified_input import UnifiedStandardInput
from axile.executor.session_closed import COMMON_SESSION_CLOSED
from axile.executor.termination import ExecutionTerminated
from axile.server.business_facts.assets import latest_asset_snapshot
from axile.server.core.log_config import execution_log_context
from axile.server.db.models import Portfolio
from axile.server.db.models.account import AccountContext, AccountSnapshot
from axile.server.error_details import exception_details
from axile.server.execution.execution_algorithms import (
    resolve_account_leverages,
    resolve_execution_algorithm_name,
    select_rebalance_algorithm,
)
from axile.server.execution.input_persistence import sanitize_execution_input
from axile.server.execution.notification_assets import load_notification_snapshot
from axile.server.execution.notification_data import requires_notification_data
from axile.server.execution.records import (
    append_error_execute_record,
    append_execute_record_from_output,
    append_success_execute_record,
)
from axile.server.execution.worker_backend.manager import get_worker_backend_manager
from axile.server.futures_products import PRODUCTS
from axile.server.native_store import native_operation
from axile.server.portfolio_targets import calculate_portfolio_for_account
from axile.server.repositories import get_account_snapshot
from axile.server.target_weight_snapshots import append_target_weight_snapshot, get_execution_target_snapshot
from axile.server.utils import trade_channel_check


@dataclass(frozen=True)
class _ResolvedRebalanceRequest:
    """承载调仓准备阶段解析出的目标权重."""

    portfolio_id: int
    strategy_sha256: str
    curr_target: dict[str, float]
    target_mode: TargetMode = "weight"
    closed_symbols: list[str] | None = None


async def _load_bound_portfolio(
    account: AccountContext,
    account_id: int,
    execution_id: str | None,
) -> Portfolio:
    """
    加载账户当前绑定的最新组合，必要时先落库错误记录.

    Parameters
    ----------
    account : Account
        当前待执行的账户对象。
    account_id : int
        账户 ID。
    execution_id : str | None
        当前 execution 标识；用于关联错误审计。

    Returns
    -------
    Portfolio
        已解析出的组合对象。

    Raises
    ------
    ValueError
        当账户未绑定组合或绑定记录已失效时抛出。
    """
    context = await native_operation("portfolio_operation", {"op": "bound_context", "account_id": account_id})
    curr_portfolio_id = context["portfolio_id"]
    if curr_portfolio_id is None:
        msg = "无法调仓，该账户未绑定组合"
        error = ValueError(msg)
        await append_error_execute_record(account_id=account.id, msg=msg, execution_id=execution_id, error=error)
        raise error

    portfolio = context["portfolio"]

    if portfolio is None:
        msg = f"无法调仓，该账户绑定的组合不存在, 组合id: {curr_portfolio_id}"
        error = ValueError(msg)
        await append_error_execute_record(
            account_id=account.id,
            msg=msg,
            execution_id=execution_id,
            error=error,
        )
        raise error

    return from_payload(Portfolio, portfolio)


async def _execute_portfolio_function(
    account: AccountContext,
    portfolio: Portfolio,
    execution_id: str | None,
    logger: "loguru.Logger",
) -> PortfolioTarget:
    """
    执行账户绑定的组合函数并返回目标权重.

    Parameters
    ----------
    account : Account
        当前待执行的账户对象。
    portfolio : Portfolio
        账户当前绑定的组合。
    execution_id : str | None
        当前 execution 标识；用于关联错误审计。
    logger : loguru.Logger
        当前执行使用的日志对象。

    Returns
    -------
    dict[str, float]
        用户函数计算出的目标权重。

    Raises
    ------
    ValueError
        当自定义脚本执行失败时抛出。

    """
    try:
        return PortfolioTarget.from_result(
            await calculate_portfolio_for_account(
                account,
                portfolio.custom_calc_py_code,
                execution_id=execution_id,
            )
        )
    except Exception as e:
        # 脚本错误行号对用户有定位价值；异常原文属于技术证据，只进 technical_detail 与日志。
        line = getattr(e, "error_line", None)
        where = f"（第 {line} 行）" if isinstance(line, int) else ""
        msg = f"自定义组合脚本执行失败{where}，具体原因见执行证据"
        await append_error_execute_record(
            account_id=account.id,
            msg=msg,
            execution_id=execution_id,
            raw_result=exception_details(e),
            error=e,
        )
        raise ValueError(msg) from e


async def _load_rebalance_account(
    account_id: int,
    logger: "loguru.Logger",
) -> AccountSnapshot:
    """读取不持有数据库会话的独立执行快照。"""
    account = await get_account_snapshot(account_id)
    if account is None:
        msg = f"无法执行任务 账户id: {account_id} 不存在"
        logger.error("{}", msg)
        raise ValueError(msg)
    return account


async def _resolve_rebalance_request(
    account: AccountContext,
    execution_id: str | None,
    logger: "loguru.Logger",
) -> _ResolvedRebalanceRequest:
    """解析本次调仓实际要执行的目标权重."""
    portfolio = await _load_bound_portfolio(account, cast("int", account.id), execution_id)
    if execution_id:
        from axile.server.execution.intents import get_intent

        intent = await get_intent(execution_id)
        if intent is None or datetime.fromisoformat(portfolio.updated_at) > datetime.fromisoformat(intent.created_at):
            raise ValueError("入队后组合发生变更，需重新授权")
    curr_target = await _execute_portfolio_function(account, portfolio, execution_id, logger)
    return _ResolvedRebalanceRequest(
        portfolio_id=cast("int", portfolio.id),
        strategy_sha256=sha256(portfolio.custom_calc_py_code.encode()).hexdigest(),
        curr_target=curr_target.targets,
        target_mode=curr_target.mode,
        closed_symbols=curr_target.closed_symbols or None,
    )


def _normalize_rebalance_target(
    account: AccountContext,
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
    这里必须先按多空杠杆缩放，再按账户精度离散化；否则审计看到的目标、
    执行器实际收到的目标以及账户界面展示值会产生漂移。
    """
    curr_target = PortfolioTarget.validate_targets(curr_target)
    if target_mode == "quantity":
        return curr_target
    if target_mode != "weight":
        raise ValueError("未知目标口径")
    long_leverage, short_leverage = resolve_account_leverages(account)
    return normalize_target_weights(curr_target, long_leverage, short_leverage, account.weight_precision)


async def _load_last_target_snapshot(account: AccountContext) -> dict[str, object]:
    """加载上一次成功调仓记录中的目标快照."""
    try:
        evidence = await native_operation("execution_read", {"op": "last_target", "account_id": account.id})
    except Exception as e:
        loguru.logger.opt(exception=e).error("{}", e)
        raise

    return cast("dict[str, object]", evidence["target"]) if evidence["present"] else {}


def _build_rebalance_standard_input(
    *,
    account: AccountContext,
    curr_target: dict[str, float],
    execution_id: str | None,
    trigger_source: str,
    gm_session: dict[str, Any] | None = None,
    target_mode: TargetMode = "weight",
) -> UnifiedStandardInput:
    """
    构造调仓执行器所需的标准输入模型.

    Parameters
    ----------
    account : Account
        当前待执行的账户对象。
    curr_target : dict[str, float]
        已规范化的目标权重。
    execution_id : str | None
        当前 execution 标识。
    trigger_source : str
        触发来源。

    Returns
    -------
    UnifiedStandardInput
        传递给执行器的统一标准输入。
    """
    feishu_key = account.feishu_key if account.feishu_key and len(account.feishu_key) else None
    standard_input = UnifiedStandardInput.from_dict(
        {
            "curr_target": curr_target,
            "target_mode": target_mode,
            "account_config": account.account_config,
            "algorithm": account.algorithm,
            "product_algorithms": {key: profile.algorithm for key, profile in account.product_algorithms.items()},
            "trade_rules": account.trade_rules,
            "futures_close_policy": to_payload(account.futures_close_policy),
            "forbidden_symbols": account.forbidden_symbols,
            "risk_symbols": account.risk_symbols,
            "feishu_key": feishu_key,
            "execution_notification_code": account.execution_notification_code,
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
            "execution_timeout": account.execution_timeout,
            "channel_type": str(account.trade_channel),
            "extra": {
                "audit": {
                    "execution_id": execution_id,
                    "account_id": account.id,
                    "channel": str(account.trade_channel),
                    "algorithm": resolve_execution_algorithm_name(account, ExecutionKind.REBALANCE),
                    "trigger_source": trigger_source,
                    "execution_kind": "rebalance",
                },
            },
        }
    )
    if account.trade_channel == TradeChannel("gm"):
        if gm_session is not None or trigger_source == "scheduler":
            from axile.channels.gm_sessions import GMSessionSettings

            sessions = GMSessionSettings.from_channel_options(account.channel_options) or GMSessionSettings()
            cast("dict[str, Any]", standard_input.extra["audit"])["gm_session"] = gm_session or gm_session_context(
                to_payload(sessions), clock_now(tz=SHANGHAI)
            )
        return normalize_gm_standard_input(standard_input)
    return standard_input


async def _run_account_rebalance(
    account_id: int,
    execution_id: str,
    trigger_source: str = "scheduler",
    logger: "loguru.Logger | None" = None,
) -> dict[str, Any]:
    """
    加载账户并执行队列已认领的调仓任务.

    Parameters
    ----------
    account_id : int
        目标账户 ID。
    execution_id : str
        当前队列任务的 execution 标识。
    trigger_source : str, optional
        本次执行的触发来源。
    logger : loguru.Logger | None, optional
        用于输出日志的 logger；未提供时使用全局 logger。

    Returns
    -------
    dict[str, Any]
        本次调仓完成后持久化的执行记录。
    """
    if logger is None:
        logger = loguru.logger

    account = await _load_rebalance_account(account_id, logger)
    with logger.contextualize(
        **execution_log_context(
            account_id=account_id,
            account_name=account.name,
            channel=account.trade_channel,
            execution_id=execution_id,
        )
    ):
        logger.info("执行任务")
        await trade_channel_check(account, execution_id=execution_id)
        snapshot = await get_execution_target_snapshot(execution_id) if execution_id else None
        strategy_sha256 = None
        if snapshot is not None:
            if (
                snapshot["account_id"] != account_id
                or snapshot["raw_weights"] is None
                or snapshot["normalized_weights"] is None
            ):
                raise ValueError("执行目标快照不完整或不属于当前账户")
            target_mode = snapshot.get("target_mode", "weight")
            if target_mode not in ("weight", "quantity"):
                raise ValueError("历史目标口径无效")
            curr_target = PortfolioTarget.validate_targets(snapshot["raw_weights"])
            normalized_target = PortfolioTarget.validate_targets(snapshot["normalized_weights"])
            portfolio_id = None
            closed_symbols = snapshot.get("portfolio_closed_symbols")
        else:
            request = await _resolve_rebalance_request(account, execution_id, logger)
            curr_target = request.curr_target
            target_mode = request.target_mode
            normalized_target = _normalize_rebalance_target(account, curr_target, target_mode=target_mode)
            portfolio_id = request.portfolio_id
            closed_symbols = request.closed_symbols
            strategy_sha256 = request.strategy_sha256
        return await trade(
            account,
            curr_target,
            execution_id=execution_id,
            trigger_source=trigger_source,
            logger=logger,
            normalized_target=normalized_target,
            portfolio_id=portfolio_id,
            strategy_sha256=strategy_sha256,
            target_mode=target_mode,
            portfolio_closed_symbols=closed_symbols,
        )


def _outside_ctp_hours(symbol: str, now: datetime) -> bool:
    """仅静态时段即可确认的休市可提前跳过，未知合约和时段内的日历判断交给执行器。"""
    match = re.fullmatch(r"([a-zA-Z]+)[0-9]{3,4}", symbol)
    product = PRODUCTS.get(match[1].lower()) if match else None
    if not product:
        return False
    sessions = get_ctp_product_sessions(product[0], product[1])
    return (
        decide_ctp_product_session(sessions, now=now, calendar_is_open=lambda _: None).reason_code
        == "CTP.SESSION.CLOSED"
    )


async def _record_closed_session(
    account: AccountContext, standard: UnifiedStandardInput, audit_input: dict[str, object], execution_id: str | None
) -> dict[str, Any] | None:
    """全休市时复用历史资产 ID，保留逐合约休市证据，不派发交易。"""
    if (
        str(account.trade_channel) != "ctp"
        or standard.extra["pending_order_terminals"]
        or standard.extra.get("pending_positions")
    ):
        return None
    symbols = set(standard.curr_target) | set(cast("list[str]", standard.extra.get("portfolio_closed_symbols", [])))
    now = clock_now(tz=SHANGHAI)
    if not symbols or not all(_outside_ctp_hours(symbol, now) for symbol in symbols):
        return None
    snapshot = await latest_asset_snapshot(cast("int", account.id))
    if snapshot is None:
        return None
    held = {p["symbol"] for p in snapshot["assets"]["positions"] if p["volume"]}
    if not all(_outside_ctp_hours(symbol, now) for symbol in held - symbols):
        return None
    skipped = {"status": "NOOP", "reason_code": COMMON_SESSION_CLOSED, "success": True, "outcome": "completed"}
    return await append_success_execute_record(
        account,
        audit_input,
        {
            **skipped,
            "channel_type": "ctp",
            "symbol_results": {symbol: {**skipped, "symbol": symbol} for symbol in sorted(symbols | held)},
        },
        execution_id,
        execution_kind=ExecutionKind.REBALANCE,
        asset_snapshot_id=snapshot["id"],
    )


async def trade(
    account: AccountContext,
    curr_target: dict[str, float],
    execution_id: str | None = None,
    trigger_source: str = "scheduler",
    logger: "loguru.Logger | None" = None,
    normalized_target: dict[str, float] | None = None,
    target_mode: TargetMode = "weight",
    portfolio_id: int | None = None,
    strategy_sha256: str | None = None,
    portfolio_closed_symbols: list[str] | None = None,
) -> dict[str, Any]:
    """
    为账户执行一次调仓任务，并持久化结果.

    Parameters
    ----------
    account : Account
        待执行的账户对象。
    curr_target : dict[str, float]
        本次调仓目标权重。
    execution_id : str | None, optional
        当前 execution 标识。
    trigger_source : str, optional
        本次执行的触发来源。
    logger : loguru.Logger | None, optional
        用于输出日志的 logger；未提供时使用全局 logger。
    portfolio_id : int | None, optional
        调仓绑定的组合；认领成功后、派发 worker 前保存目标快照。
    portfolio_closed_symbols : list[str] | None, optional
        组合取价前确认休市、本轮保留原仓的合约。

    Returns
    -------
    dict[str, Any]
        本次调仓对应的执行记录。
    """
    if logger is None:
        logger = loguru.logger

    if normalized_target is None:
        normalized_target = _normalize_rebalance_target(account, curr_target, target_mode=target_mode)
    PortfolioTarget.validate_targets(curr_target)
    PortfolioTarget.validate_targets(normalized_target)
    if any(curr_target.values()) and not any(normalized_target.values()):
        raise ValueError("规整后所有非零目标都变为零，请核对精度或明确提交空仓目标")
    last_target = await _load_last_target_snapshot(account) or {}
    notification_snapshot = await load_notification_snapshot(account)
    if last_target:
        notification_snapshot = {**(notification_snapshot or {}), "last_target": last_target}
    gm_session = None
    if execution_id and str(account.trade_channel) == "gm":
        from axile.server.execution.intents import get_intent

        intent = await get_intent(execution_id)
        gm_session = intent.payload.get("gm_session") if intent else None
    is_supplement_step = bool(
        execution_id
        and account.supplement
        and await native_operation("supplement_has_execution_steps", {"execution_id": execution_id})
    )
    # 审计输入、执行器输入与回传给调用方的 curr_target 必须共享同一份
    # 规范化结果，避免回放执行时出现“显示目标”和“实际下单目标”不一致。
    # 目标和通知准备可能跨时段，直到即将开跑才选择；worker 与审计共用这份账户快照。
    account, algorithm_selection = select_rebalance_algorithm(account)
    standard_input = _build_rebalance_standard_input(
        account=account,
        curr_target=normalized_target,
        execution_id=execution_id,
        trigger_source=trigger_source,
        gm_session=gm_session,
        target_mode=target_mode,
    )
    standard_input.extra = {
        **standard_input.extra,
        **({"portfolio_closed_symbols": portfolio_closed_symbols} if portfolio_closed_symbols else {}),
        "algorithm_selection": algorithm_selection,
        **await native_operation("execution_read", {"op": "reconciliation", "account_id": account.id}),
    }
    if is_supplement_step or (execution_id and requires_notification_data(account.execution_notification_code)):
        standard_input.execution_notification_code = None
        standard_input.extra = {**standard_input.extra, "server_notification": True}
    long_leverage, short_leverage = resolve_account_leverages(account)
    standard_input_dict = standard_input.to_dict()
    # 历史目标供审计和通知对比，旧合约不参与渠道解析。
    record_input = {**standard_input_dict, "last_target": last_target}
    audit_input = sanitize_execution_input(record_input)
    audit_input["strategy_target"] = dict(curr_target)
    audit_input["target_source"] = {
        "portfolio_id": portfolio_id,
        "strategy_sha256": strategy_sha256,
        "account_revision": account.updated_at,
        "restored": portfolio_id is None,
    }
    audit_input["sizing_context"] = {
        "long_leverage": long_leverage,
        "short_leverage": short_leverage,
        "weight_precision": account.weight_precision,
    }
    if execution_id is not None:
        from axile.server.execution.intents import promote_intent_to_running

        await promote_intent_to_running(
            execution_id,
            cast("int", account.id),
            algorithm=resolve_execution_algorithm_name(account, ExecutionKind.REBALANCE),
        )
    try:
        if portfolio_id is not None:
            await append_target_weight_snapshot(
                portfolio_id=portfolio_id,
                account_id=cast("int", account.id),
                raw_weights=curr_target,
                target_mode=target_mode,
                normalized_weights=normalized_target,
                source="execution",
                execution_id=execution_id,
                portfolio_closed_symbols=portfolio_closed_symbols,
            )
        closed = await _record_closed_session(account, standard_input, audit_input, execution_id)
        if closed is not None:
            return closed
        output, normalized_symbol_fields = await get_worker_backend_manager().execute_trade(
            account=account,
            standard_input_dict=standard_input_dict,
            audit_input=audit_input,
            execution_id=execution_id,
            trigger_source=trigger_source,
            **({"notification_snapshot": notification_snapshot} if notification_snapshot else {}),
        )
        record = await append_execute_record_from_output(
            account=account,
            raw_input={**record_input, **(normalized_symbol_fields or {})},
            output=output,
            execution_id=execution_id,
            execution_kind=ExecutionKind.REBALANCE,
        )
        logger.info(f"交易完成 record_id={record['record_id']} success={record['is_success']}")
        return record
    except ExecutionTerminated:
        logger.warning(f"交易被终止 trigger={trigger_source}")
        raise
    except Exception as exc:
        # 摘要说明执行阶段；原文与实际 traceback 单独留存。
        msg = execution_error_message(exc, "调仓执行")
        await append_error_execute_record(
            account_id=account.id,
            raw_input=record_input,
            msg=msg,
            raw_result=exception_details(exc),
            execution_id=execution_id,
            error=exc,
        )
        logger.opt(exception=exc).error("{}", msg)
        raise
