"""准备调仓目标、算法与执行输入。"""

import json
import re
from datetime import datetime
from typing import Any, cast

import loguru

from axile.channels.gm_sessions import (
    AUCTION_PHASES,
    SHANGHAI,
    GMSessionSettings,
    check_gm_operation,
    gm_phase,
    gm_session_context,
)
from axile.common.gm_symbols import normalize_gm_standard_input
from axile.common.serialization import from_payload, to_payload
from axile.common.trade_channel import TradeChannel
from axile.domain.execution import ExecutionKind
from axile.executor.algorithms.utils.clock import clock_now
from axile.executor.ctp_product_sessions import decide_ctp_product_session, get_ctp_product_sessions
from axile.executor.models.portfolio_target import PortfolioTarget, TargetMode, normalize_target_weights
from axile.executor.session_closed import COMMON_SESSION_CLOSED
from axile.server._native._trading import StandardInput
from axile.server.account_runtime.execution import PreparedTrade
from axile.server.account_runtime.state import encode
from axile.server.business_facts.assets import latest_asset_snapshot
from axile.server.db.models import Portfolio
from axile.server.db.models.account import AccountContext
from axile.server.execution.execution_algorithms import (
    resolve_account_leverages,
    resolve_execution_algorithm_name,
    select_rebalance_algorithm,
)
from axile.server.execution.input_persistence import sanitize_execution_input
from axile.server.execution.notification_assets import load_notification_snapshot
from axile.server.execution.notification_data import requires_notification_data
from axile.server.execution.recovery import pending_recovery
from axile.server.futures_products import PRODUCTS
from axile.server.native_store import native_operation
from axile.server.portfolio_runner import calculate_portfolio
from axile.server.target_weight_snapshots import get_execution_target_snapshot


def admission_algorithm(account, request) -> str | None:
    """受理时检查交易时段，动态算法等到实际执行时选择。"""
    if str(account.trade_channel) == "gm":
        sessions = GMSessionSettings.from_channel_options(account.channel_options) or GMSessionSettings()
        now = clock_now(tz=SHANGHAI)
        context = json.loads(request.session_json) if request.session_json else None
        phase = gm_phase(now)
        if (
            context is not None
            or request.trigger_source == "scheduler"
            or (phase in AUCTION_PHASES and getattr(sessions, phase).enabled)
        ):
            context = context or gm_session_context(to_payload(sessions), now)
            check_gm_operation(now, context=context)
            request.session_json = encode(context)
    if account.algorithm_schedule or account.product_algorithms:
        return None
    return resolve_execution_algorithm_name(account, ExecutionKind.REBALANCE)


async def _portfolio_target(runtime, account, execution_id):
    context = await native_operation("portfolio_operation", {"op": "bound_context", "account_id": account.id})
    portfolio_id = context["portfolio_id"]
    if portfolio_id is None:
        raise ValueError("无法调仓，该账户未绑定组合")
    if context["portfolio"] is None:
        raise ValueError(f"无法调仓，该账户绑定的组合不存在, 组合id: {portfolio_id}")
    portfolio = from_payload(Portfolio, context["portfolio"])
    try:
        target = PortfolioTarget.from_result(
            await calculate_portfolio(runtime, account, portfolio.custom_calc_py_code, execution_id=execution_id)
        )
    except Exception as exc:
        line = getattr(exc, "error_line", None)
        where = f"（第 {line} 行）" if isinstance(line, int) else ""
        raise PortfolioCalculationError(f"自定义组合脚本执行失败{where}，具体原因见执行证据") from exc
    return portfolio.id, target


class PortfolioCalculationError(ValueError):
    """用户看到脚本行号，原始异常保留在执行证据中。"""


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
    这里必须先按多空杠杆缩放，再按账户精度离散化；否则记录中的目标、
    执行器实际收到的目标以及账户界面展示值会产生漂移。
    """
    if target_mode == "quantity":
        return dict(curr_target)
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
    trigger_source: str,
    recovery: dict[str, object],
    portfolio_closed_symbols: list[str] | None,
    require_portfolio_positions: bool,
    server_notification: bool,
    gm_session: dict[str, Any] | None = None,
    target_mode: TargetMode = "weight",
) -> StandardInput:
    """
    构造调仓执行器所需的标准输入模型.

    Parameters
    ----------
    account : Account
        当前待执行的账户对象。
    curr_target : dict[str, float]
        已规范化的目标权重。
    trigger_source : str
        触发来源。

    Returns
    -------
    StandardInput
        传递给执行器的统一标准输入。
    """
    feishu_key = account.feishu_key if account.feishu_key and len(account.feishu_key) else None
    if account.trade_channel == TradeChannel("gm") and gm_session is None and trigger_source == "scheduler":
        from axile.channels.gm_sessions import GMSessionSettings

        sessions = GMSessionSettings.from_channel_options(account.channel_options) or GMSessionSettings()
        gm_session = gm_session_context(to_payload(sessions), clock_now(tz=SHANGHAI))
    standard_input = StandardInput.from_dict(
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
            "execution_notification_code": None if server_notification else account.execution_notification_code,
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
            **recovery,
            "require_portfolio_positions": require_portfolio_positions,
            "portfolio_closed_symbols": portfolio_closed_symbols,
            "server_notification": server_notification,
            "gm_session": gm_session,
        }
    )
    if account.trade_channel == TradeChannel("gm"):
        return normalize_gm_standard_input(standard_input)
    return standard_input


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


async def closed_session_result(account: AccountContext, standard: StandardInput) -> tuple[dict[str, Any], int] | None:
    """全休市时复用历史资产 ID，保留逐合约休市证据，不派发交易。"""
    if str(account.trade_channel) != "ctp" or standard.require_portfolio_positions:
        return None
    symbols = set(standard.curr_target) | set(standard.portfolio_closed_symbols)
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
    return {
        **skipped,
        "channel_type": "ctp",
        "symbol_results": {symbol: {**skipped, "symbol": symbol} for symbol in sorted(symbols | held)},
    }, snapshot["id"]


async def prepare_rebalance(runtime, account: AccountContext, request) -> PreparedTrade:
    """优先复用冻结目标，计算结束后再选择实际执行算法。"""
    execution_id = request.execution_id
    account_id = account.id
    trigger_source = request.trigger_source
    snapshot = await get_execution_target_snapshot(execution_id)
    if snapshot is not None:
        if (
            snapshot["account_id"] != account_id
            or snapshot["raw_weights"] is None
            or snapshot["normalized_weights"] is None
        ):
            raise ValueError("执行目标快照不完整或不属于当前账户")
        target_mode = PortfolioTarget(mode=snapshot.get("target_mode", "weight"), targets=snapshot["raw_weights"]).mode
        curr_target = snapshot["raw_weights"]
        normalized_target = PortfolioTarget(mode=target_mode, targets=snapshot["normalized_weights"]).targets
        portfolio_id = None
        closed_symbols = snapshot.get("portfolio_closed_symbols")
    else:
        portfolio_id, target = await _portfolio_target(runtime, account, execution_id)
        curr_target = target.targets
        target_mode = target.mode
        normalized_target = _normalize_rebalance_target(account, curr_target, target_mode=target_mode)
        closed_symbols = target.closed_symbols or None
    last_target = await _load_last_target_snapshot(account) or {}
    notification_snapshot = await load_notification_snapshot(account)
    if last_target:
        notification_snapshot = {**(notification_snapshot or {}), "last_target": last_target}
    gm_session = (
        json.loads(request.session_json) if str(account.trade_channel) == "gm" and request.session_json else None
    )
    is_supplement_step = bool(
        account.supplement and await native_operation("supplement_has_execution_steps", {"execution_id": execution_id})
    )
    # 目标和通知准备可能跨时段，直到即将开跑才选择；执行器与执行记录共用这份账户快照。
    account, algorithm_selection = select_rebalance_algorithm(account)
    standard_input = _build_rebalance_standard_input(
        account=account,
        curr_target=normalized_target,
        trigger_source=trigger_source,
        gm_session=gm_session,
        target_mode=target_mode,
        recovery=await pending_recovery(account),
        portfolio_closed_symbols=closed_symbols,
        require_portfolio_positions=portfolio_id is not None,
        server_notification=is_supplement_step or requires_notification_data(account.execution_notification_code),
    )
    long_leverage, short_leverage = resolve_account_leverages(account)
    # 历史目标供记录和通知对比，旧合约不参与渠道解析。
    record_input = {**standard_input.to_dict(), "last_target": last_target}
    execution_input = sanitize_execution_input(record_input)
    execution_input["algorithm_selection"] = algorithm_selection
    execution_input["strategy_target"] = dict(curr_target)
    execution_input["sizing_context"] = {
        "long_leverage": long_leverage,
        "short_leverage": short_leverage,
        "weight_precision": account.weight_precision,
    }
    snapshot_data = None
    if portfolio_id is not None:
        snapshot_data = dict(
            portfolio_id=portfolio_id,
            account_id=account_id,
            raw_weights=curr_target,
            target_mode=target_mode,
            normalized_weights=normalized_target,
            source="execution",
            execution_id=execution_id,
            portfolio_closed_symbols=closed_symbols,
        )
    return PreparedTrade(
        account,
        execution_input,
        notification_snapshot,
        resolve_execution_algorithm_name(account, ExecutionKind.REBALANCE),
        standard=standard_input,
        record_input=record_input,
        target_snapshot=snapshot_data,
    )
