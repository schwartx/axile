"""只读调仓规划：复用交易渠道和常驻账本，不启动执行状态机。"""

import json
from dataclasses import replace
from decimal import Decimal

from axile.common.china_stock import SHANGHAI
from axile.common.market_calendar import evaluate_channel_calendar_moment
from axile.common.serialization import to_payload
from axile.executor import pricing
from axile.executor.algorithms.utils.clock import clock_monotonic, clock_now
from axile.executor.catalog_execution import catalog_frozen, resolve_plan_symbols
from axile.executor.models.execution_result import TargetSizingDecision
from axile.executor.models.portfolio_target import PortfolioTarget, normalize_target_weights
from axile.executor.planning import market_window
from axile.executor.pricing import ConvertedPricing
from axile.server._native._trading import position_targets, preview_weights, product_deadlines
from axile.server.account_runtime import account_pb2 as pb
from axile.server.account_runtime.transport import encode
from axile.server.execution.inputs import resolve_account_leverages
from axile.server.native_store import native_call, native_operation
from axile.server.portfolio_runner import PORTFOLIO_FUNCTION_TIMEOUT_SECONDS, calculate_portfolio


def _rows(owner, assets, target, channel, rules, forbidden, risk):
    held = owner.ledger.held_symbols()
    values = position_targets(target.targets, held, forbidden, risk, channel)
    closed = set(target.closed_symbols)
    if channel in ("ctp", "tq"):
        now = clock_now(tz=SHANGHAI)
        market = evaluate_channel_calendar_moment(channel, now)
        closed.update(
            values.keys() - product_deadlines(market_window(market, now), list(values.keys() - closed)).keys()
        )
    blocks = {s: ("COMMON.SESSION.CLOSED", "休市，保留原仓") if s in closed else None for s in values}
    symbols = [s for s, value in values.items() if value and not blocks[s]]
    quotes = owner.get_market_data(symbols) if symbols else {}
    inputs = []
    decisions = {}
    for symbol, value in values.items():
        if blocks[symbol]:
            continue
        rule = dict(rules.get(symbol, {}))
        if target.mode == "quantity":
            rule["sizing_mode"] = "quantity"
        spec = pricing.pricing(owner, symbol, value, assets, quotes.get(symbol), rule)
        if isinstance(spec, TargetSizingDecision):
            decisions[symbol] = spec
        else:
            inputs.append((symbol, value, spec))
    decisions.update(preview_weights(owner.ledger, inputs))
    if held != owner.ledger.held_symbols():
        raise ValueError("预览期间持仓品种发生变化，请重新预览")
    for symbol, _, spec in inputs:
        if isinstance(spec, ConvertedPricing):
            spec.annotate(decisions[symbol])
    rows = [_row(s, decisions.get(s), blocks[s], channel) for s in values]
    for symbol in sorted((held | target.targets.keys() | set(target.closed_symbols)) - values.keys()):
        reason = "休市，保留原仓" if symbol in target.closed_symbols else "禁止交易，保留原仓"
        rows.append(dict(symbol=symbol, error=reason, delta=None))
    return rows


def _row(symbol, decision, block, channel):
    if block:
        return dict(symbol=symbol, reason_code=block[0], error=block[1], delta=None)
    current, target = decision.current_quantity, decision.target_quantity
    if channel == "gm" and ((target or 0) < 0 or (current or 0) < 0):
        return dict(symbol=symbol, current_quantity=current, error="股票多头账户不能持有或建立空仓", delta=None)
    delta = None if current is None or target is None else float(Decimal(str(target)) - Decimal(str(current)))
    return {**to_payload(decision, mode="json"), "delta": delta}


def plan_rebalance(owner, account, portfolio, request):
    """以组合原始结果计算目标净仓；不拆单、不撤单、不写执行快照。"""
    target = PortfolioTarget.from_result({"mode": portfolio.mode, "targets": dict(portfolio.targets)})
    target.closed_symbols = list(portfolio.closed_symbols)
    if target.mode == "weight":
        long, short = resolve_account_leverages(account)
        target = replace(
            target,
            targets=normalize_target_weights(
                target.targets,
                request.long_leverage if request.HasField("long_leverage") else long,
                request.short_leverage if request.HasField("short_leverage") else short,
                account.weight_precision,
            ),
        )
    normalized, rules, forbidden, risk, _ = resolve_plan_symbols(
        owner,
        target,
        account,
        account.forbidden_symbols or [],
        account.risk_symbols or [],
        {},
    )
    token = catalog_frozen.set(account.trade_channel in ("ctp", "tq"))
    try:
        return _rows(
            owner,
            owner.ledger.read_assets(None, execution=None),
            normalized,
            account.trade_channel,
            rules,
            forbidden,
            risk,
        )
    finally:
        catalog_frozen.reset(token)


async def preview_portfolio(runtime, request, *, preview=False):
    """在同一账户槽内计算组合和预览，期间不能切换配置。"""
    if preview:
        await runtime.require_idle()
    async with runtime.slot:
        account = await runtime.current()
        if preview and not request.HasField("draft_source") and not request.portfolio_id:
            if account.portfolio_id is None:
                raise ValueError("账户未绑定组合")
            request.portfolio_id = account.portfolio_id
        if not runtime.ready:
            if preview and not request.trial:
                raise ConnectionError("账户账本尚未就绪")
            portfolio = await _calculate(None, request, account, preview)
            if not preview:
                return portfolio
            result = pb.RebalancePlan(portfolio=portfolio)
            if not portfolio.HasField("validation_error_json"):
                result.planning_error = "请连接账户后预览调仓"
            return result

        deadline = clock_monotonic() + PORTFOLIO_FUNCTION_TIMEOUT_SECONDS

        def checkpoint():
            if clock_monotonic() >= deadline:
                raise TimeoutError("组合计算超时")

        portfolio = await _calculate(runtime, request, account, preview, checkpoint)
        if not preview:
            return portfolio
        result = pb.RebalancePlan(portfolio=portfolio)
        if portfolio.HasField("validation_error_json"):
            return result
        try:
            rows = await native_call(
                runtime.read_sync, account, lambda owner: plan_rebalance(owner, account, portfolio, request)
            )
            checkpoint()
            result.rows_json = encode(rows)
        except (ValueError, RuntimeError, ConnectionError, TimeoutError) as exc:
            result.planning_error = str(exc) or "调仓规划失败"
        return result


async def _calculate(runtime, request, account, preview, checkpoint=None):
    """读取选定组合并计算一次目标。"""
    from axile.server.portfolio_function import PortfolioFunctionError

    if request.HasField("draft_source"):
        code = request.draft_source
    else:
        data = await native_operation("portfolio_query_json", {"op": "get", "portfolio_id": request.portfolio_id})
        code = json.loads(data)["custom_calc_py_code"]
    overrides = {key: getattr(request, key) for key in ("long_leverage", "short_leverage") if request.HasField(key)}
    output = {} if request.capture_output else None
    try:
        target = await calculate_portfolio(
            runtime,
            account,
            code,
            trial=request.trial,
            leverage_overrides=overrides,
            output=output,
            preview=preview,
            checkpoint=checkpoint,
        )
    except PortfolioFunctionError as exc:
        from axile.server.error_details import json_error_value

        return pb.Portfolio(
            output=output, validation_error_json=encode(json_error_value({"message": str(exc), **vars(exc)}))
        )
    return pb.Portfolio(
        mode=target.mode,
        targets=target.targets,
        closed_symbols=target.closed_symbols,
        reference_quotes_json=encode(target.reference_quotes),
        output=output,
    )
