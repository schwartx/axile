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
from axile.common.serialization import to_payload
from axile.executor.algorithms.utils.clock import clock_now
from axile.executor.ctp_product_sessions import decide_ctp_product_session, get_ctp_product_sessions
from axile.executor.models.portfolio_target import TargetMode, normalize_target_weights
from axile.executor.session_closed import COMMON_SESSION_CLOSED
from axile.server._native._trading import StandardInput
from axile.server.account_runtime.transport import encode
from axile.server.business_facts.assets import latest_asset_snapshot
from axile.server.db.models.account import AccountContext
from axile.server.execution.inputs import (
    account_inputs,
    resolve_account_leverages,
    select_rebalance_algorithm,
)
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
    if request.target_weights:
        return json.loads(request.algorithm_json)["method"]
    if account.algorithm_schedule or account.product_algorithms:
        return None
    return str(account.algorithm.get("method", "SINGLE-MAKER"))


async def _portfolio_target(runtime, account, execution_id):
    context = await native_operation("portfolio_operation", {"op": "bound_context", "account_id": account.id})
    portfolio_id = context["portfolio_id"]
    if portfolio_id is None:
        raise ValueError("无法调仓，该账户未绑定组合")
    portfolio = context["portfolio"]
    if portfolio is None:
        raise ValueError(f"无法调仓，该账户绑定的组合不存在, 组合id: {portfolio_id}")
    try:
        target = await calculate_portfolio(
            runtime, account, portfolio["custom_calc_py_code"], execution_id=execution_id
        )
    except Exception as exc:
        line = getattr(exc, "error_line", None)
        where = f"（第 {line} 行）" if isinstance(line, int) else ""
        raise PortfolioCalculationError(f"自定义组合脚本执行失败{where}，具体原因见执行证据") from exc
    return portfolio_id, target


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


async def prepare_rebalance(
    runtime, account: AccountContext, request
) -> tuple[StandardInput, dict[str, Any], dict[str, Any] | None]:
    """优先复用冻结目标，计算结束后再选择实际执行算法。"""
    execution_id = request.execution_id
    account_id = account.id
    trigger_source = request.trigger_source
    snapshot = await get_execution_target_snapshot(execution_id)
    if request.target_weights:
        portfolio_id = closed_symbols = None
        target_mode = "weight"
        curr_target = dict(request.target_weights)
        normalized_target = _normalize_rebalance_target(account, curr_target)
    elif snapshot is not None:
        if (
            snapshot["account_id"] != account_id
            or snapshot["raw_weights"] is None
            or snapshot["normalized_weights"] is None
        ):
            raise ValueError("执行目标快照不完整或不属于当前账户")
        target_mode = snapshot.get("target_mode", "weight")
        curr_target = snapshot["raw_weights"]
        normalized_target = snapshot["normalized_weights"]
        portfolio_id = None
        closed_symbols = snapshot.get("portfolio_closed_symbols")
    else:
        portfolio_id, target = await _portfolio_target(runtime, account, execution_id)
        curr_target = target.targets
        target_mode = target.mode
        normalized_target = _normalize_rebalance_target(account, curr_target, target_mode=target_mode)
        closed_symbols = target.closed_symbols or None
    last_target = await _load_last_target_snapshot(account) or {}
    gm_session = (
        json.loads(request.session_json) if str(account.trade_channel) == "gm" and request.session_json else None
    )
    is_supplement_step = bool(
        account.supplement and await native_operation("supplement_has_execution_steps", {"execution_id": execution_id})
    )
    algorithm, products, algorithm_selection = select_rebalance_algorithm(account, request.algorithm_json)
    params = await account_inputs(account, supplement=is_supplement_step)
    if str(account.trade_channel) == "gm" and gm_session is None and trigger_source == "scheduler":
        sessions = GMSessionSettings.from_channel_options(account.channel_options) or GMSessionSettings()
        gm_session = gm_session_context(to_payload(sessions), clock_now(tz=SHANGHAI))
    standard_input = StandardInput.from_dict(
        {
            **params,
            "channel_type": str(account.trade_channel),
            "account_config": account.account_config,
            "curr_target": normalized_target,
            "target_mode": target_mode,
            "algorithm": algorithm,
            "product_algorithms": products,
            "forbidden_symbols": account.forbidden_symbols,
            "risk_symbols": account.risk_symbols,
            "execution_timeout": account.execution_timeout,
            "require_portfolio_positions": portfolio_id is not None,
            "portfolio_closed_symbols": closed_symbols,
            "gm_session": gm_session,
        }
    )
    long_leverage, short_leverage = resolve_account_leverages(account)
    # 历史目标供记录和通知对比，旧合约不参与渠道解析。
    evidence = {
        "last_target": last_target,
        "algorithm_selection": algorithm_selection,
        "strategy_target": curr_target,
        "sizing_context": {
            "long_leverage": long_leverage,
            "short_leverage": short_leverage,
            "weight_precision": account.weight_precision,
        },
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
    return standard_input, evidence, snapshot_data
