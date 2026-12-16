"""实盘执行适配。采集换算输入、驱动策略协程并组装最终报告。"""

from __future__ import annotations

import asyncio
from dataclasses import dataclass
from math import isfinite
from typing import TYPE_CHECKING, Any, cast

from axile.common.order_param_model import OrderParamModel
from axile.common.serialization import copy_data, from_payload, to_payload
from axile.domain.execution import (
    ExecutionEventStatus,
    ExecutionEventType,
    ExecutionReasonFamily,
)
from axile.executor.account_control.context import quota_wait_budget
from axile.executor.algorithms.core.base import resolve_algorithm
from axile.executor.algorithms.core.context import ExecutionError
from axile.executor.algorithms.exceptions import execution_error_message
from axile.executor.execution_pump import Strategy
from axile.executor.execution_runtime import ExecutionRuntime
from axile.executor.execution_venue import ExecutionVenue, answer
from axile.executor.models.execution_result import (
    AlgorithmResult,
    ExecutionStatus,
    TargetSizingDecision,
    TargetSizingStatus,
)
from axile.executor.models.unified_account_assets import (
    UnifiedAccountAssets,
    is_degraded_snapshot_source,
)
from axile.executor.models.unified_input import UnifiedStandardInput
from axile.executor.models.unified_order import OrderType, UnifiedOrder
from axile.executor.models.unified_output import UnifiedStandardOutput
from axile.executor.models.unified_price import UnifiedPriceData, clone_price_data
from axile.executor.order_terminal_audit import order_terminal_details
from axile.executor.session_closed import COMMON_SESSION_CLOSED, SESSION_CLOSED_MESSAGE
from axile.executor.termination import ExecutionTerminated
from axile.executor.termination_cleanup import termination_cleanup_scope
from axile.server._native import _simulation

if TYPE_CHECKING:
    from axile.executor.abstract_executor.base import AbstractExecutor


type ObjectDict = dict[str, object]
type AuditContext = ObjectDict
type TradeRule = ObjectDict
type TargetVolumeValue = int | float


# 品种执行状态 → 审计事件状态的映射；成功/无操作记 SUCCESS，部分/阻塞记 WARNING，失败记 ERROR。
_SYMBOL_EVENT_STATUS_MAP: dict[ExecutionStatus, ExecutionEventStatus] = {
    ExecutionStatus.SUCCEEDED: ExecutionEventStatus.SUCCESS,
    ExecutionStatus.NOOP: ExecutionEventStatus.SUCCESS,
    ExecutionStatus.PARTIAL: ExecutionEventStatus.WARNING,
    ExecutionStatus.BLOCKED: ExecutionEventStatus.WARNING,
    ExecutionStatus.FAILED: ExecutionEventStatus.ERROR,
}


# 品种执行状态 → 审计原因族的映射；用于让审计能区分系统失败、账户阻塞与策略性跳过。
_SYMBOL_EVENT_REASON_FAMILY_MAP: dict[ExecutionStatus, ExecutionReasonFamily] = {
    ExecutionStatus.SUCCEEDED: ExecutionReasonFamily.EXECUTION_STRATEGY,
    ExecutionStatus.NOOP: ExecutionReasonFamily.EXECUTION_STRATEGY,
    ExecutionStatus.PARTIAL: ExecutionReasonFamily.SYSTEM,
    ExecutionStatus.BLOCKED: ExecutionReasonFamily.ACCOUNT_STATE,
    ExecutionStatus.FAILED: ExecutionReasonFamily.SYSTEM,
}


def _coerce_object_dict(value: object) -> ObjectDict:
    """将任意字典值收敛为 `dict[str, object]`."""
    if not isinstance(value, dict):
        return {}
    return {str(key): item for key, item in value.items()}


@dataclass(frozen=True)
class _PlannedSymbolAlgorithm:
    """按品种规划后的执行计划."""

    symbol: str
    algorithm_name: str
    params: object | None
    trade_rule: TradeRule
    audit_context: AuditContext | None
    final_target_volume: TargetVolumeValue
    sizing: TargetSizingDecision


class ExecutionEngine(ExecutionVenue):
    """连接实盘渠道、策略与常驻账本。"""

    def __init__(self, owner: AbstractExecutor, runtime: ExecutionRuntime | None = None) -> None:
        super().__init__(owner)
        self._runtime = runtime or owner.require_execution_runtime()
        self._reference_quotes: dict[str, UnifiedPriceData] = {}
        self._quantity_only: tuple[UnifiedAccountAssets, dict[str, TargetSizingDecision]] | None = None

    def run(self, standard_input: UnifiedStandardInput) -> UnifiedStandardOutput:
        """执行通用编排流程."""
        self._reference_quotes = {}
        self._quantity_only = None
        output = self._execute(standard_input)
        self._attach_replay_references(standard_input, output)
        return output

    def _attach_replay_references(self, standard_input: UnifiedStandardInput, output: UnifiedStandardOutput) -> None:
        if not self._reference_quotes:
            return
        first_ticks = output.first_ticks
        references = {}
        for symbol, quote in self._reference_quotes.items():
            if symbol in first_ticks and first_ticks[symbol].book_valid:
                continue
            # 回测补价只用已冻结的缓存价，不要求满足下单时的行情条件。
            if quote.timestamp <= 0 or not isfinite(quote.last_price) or quote.last_price <= 0:
                continue
            references[symbol] = {"price": quote.last_price, "timestamp": quote.timestamp}
            self._price_unchanged_quantity(standard_input, symbol, quote)
        if references:
            output.extra["replay_reference_quotes"] = references

    def _price_unchanged_quantity(
        self, standard_input: UnifiedStandardInput, symbol: str, quote: UnifiedPriceData
    ) -> None:
        if self._quantity_only is None:
            return
        assets, unchanged = self._quantity_only
        sizing = unchanged.get(symbol)
        if sizing is None or sizing.raw_quantity is None:
            return
        rule = {**standard_input.trade_rules.get(symbol, {}), "sizing_mode": "quantity"}
        priced = self._owner._price_quantity_from_reference(sizing.raw_quantity, quote, assets, rule)
        sizing.reference_price = priced.reference_price
        sizing.unit_multiplier = priced.unit_multiplier
        sizing.unit_notional = priced.unit_notional
        sizing.target_notional = priced.target_notional

    prechecked = False

    def _execute(self, standard_input: UnifiedStandardInput) -> UnifiedStandardOutput:
        """采集输入与投影结果，交易推进和结算由常驻账本负责。"""
        self._owner.handle_termination_checkpoint()
        self._runtime.report_progress("planning")
        self._input = standard_input
        self._sizing: dict[str, TargetSizingDecision] = {}
        self._planning_quotes: dict[str, UnifiedPriceData] = {}
        self._planned = False
        self._snapshot = self._owner.initial_account_assets(standard_input)
        self._previous = cast("list[ObjectDict]", standard_input.extra.get("pending_order_terminals", []))
        clearing = standard_input.extra.get("close_all_positions") is True
        pending = standard_input.extra.get("pending_positions", {})
        if not isinstance(pending, dict) or any(
            not isinstance(s, str) or not isinstance(v, (int, float)) or isinstance(v, bool) or not isfinite(v)
            for s, v in pending.items()
        ):
            raise ValueError("待核对持仓证据无效")
        self._owner.ledger.begin_recovery(pending)
        self.wake_event = self._runtime.wake_event
        self.parallel = self._owner._max_parallel_symbol_workers()
        scopes = []
        if standard_input.channel_type in {"ctp", "tq"} and (
            standard_input.forbidden_symbols or standard_input.risk_symbols
        ):
            from axile.executor.ctp_product_sessions import CTP_PRODUCT_SESSIONS

            scopes = list(CTP_PRODUCT_SESSIONS)
        targets = (
            list(standard_input.curr_target.items()),
            list(standard_input.last_target),
            set(cast("list[str]", standard_input.extra.get("portfolio_closed_symbols", []))),
            set(standard_input.forbidden_symbols),
            set(standard_input.risk_symbols),
            scopes,
        )
        rows, status, error, reason, refresh_error = asyncio.run(
            self.execute_engine(
                targets=targets,
                deadline=self._runtime.deadline,
                previous=bool(self._previous),
                clearing=clearing,
                prechecked=self.prechecked,
                persist=self._runtime.audit_sink is not None and bool(self._runtime.audit_context.get("execution_id")),
            )
        )
        self._runtime.report_progress("settling")
        if refresh_error and not self.owner.ledger.settled:
            self._snapshot = UnifiedAccountAssets.unavailable()
        results = {}
        for row in rows:
            symbol = row[0]
            algorithm = (
                "POSITION-CONFIRMATION"
                if symbol not in self._planning_quotes and row[1] == "NOOP" and row[2][4]
                else self._get_symbol_algorithm_name(standard_input, symbol)
            )
            result = self.project(row, algorithm, self._sizing.get(symbol), self._snapshot)
            if symbol not in self.strategies:
                result.first_tick = clone_price_data(self._planning_quotes.get(symbol))
            results[symbol] = result
        self._emit_symbol_decision_events(standard_input, list(results.values()))
        memory = self._runtime.memory
        if clearing and not results and not refresh_error and not self._snapshot.positions:
            memory = {**memory, "message": "当前账户无持仓，无需清仓"}
        return UnifiedStandardOutput(
            account_assets=self._snapshot,
            memory=memory,
            symbol_results=results,
            status=ExecutionStatus(status),
            error=error,
            reason_code=reason,
            execution_time=self._runtime.elapsed_seconds(),
            channel_type=self._owner.channel_type,
            inputs=standard_input,
        )

    def plan(self, candidates: list[tuple]) -> tuple:
        """为账本选中的候选品种提供目标换算和交易规则。"""
        if self._planned:
            self._snapshot = self._owner.read_execution_assets(self.run_id)
        self._planned = True
        targets = {s: w for s, w, _, closed, _ in candidates if not closed}
        held = {s for s, _, _, _, owned in candidates if owned}
        quotes, sizing = self._plan_target_volumes_for_symbols(
            standard_input=self._input,
            account_assets=self._snapshot,
            symbols=list(targets),
            effective_curr_target=targets,
            held=held,
            reference_symbols=tuple(c[0] for c in candidates),
        )
        self._sizing.update(sizing)
        self._planning_quotes.update(quotes)
        commands = []
        errors = []
        for symbol, _, risk, closed, _ in candidates:
            result = self._plan_or_block_symbol(
                symbol=symbol,
                standard_input=self._input,
                risk_symbol=risk,
                effective_curr_target=targets,
                planning_market_data=quotes,
                sizing_decisions=sizing,
                closed_in_portfolio=closed,
            )
            if isinstance(result, tuple):
                errors.append(result)
            else:
                commands.append(self._strategy(result, quotes.get(symbol)))
        return answer(plans=commands, errors=errors)

    def _strategy(self, plan: _PlannedSymbolAlgorithm, quote: UnifiedPriceData | None) -> tuple:
        symbol, rule = plan.symbol, plan.trade_rule
        model = self._owner.order_param_model
        algorithm = resolve_algorithm(plan.algorithm_name, self._owner.channel_type, model)
        context = {
            **self._runtime.audit_context,
            **(plan.audit_context or {}),
            "symbol": symbol,
            "algorithm": plan.algorithm_name,
        }
        if "gm_session" in context:
            rule["gm_session"] = context["gm_session"]
        self.audit[symbol] = context
        self._sizing[symbol] = plan.sizing
        tick = self.owner.get_tick_size(symbol)
        self.strategies[symbol] = Strategy(algorithm, plan.params, rule, tick, clone_price_data(quote))
        offset = model == OrderParamModel.OFFSET
        dual = model == OrderParamModel.POSITION_SIDE
        protect = bool(rule.get("avoid_close_today"))
        clear = bool(rule.get("close_all_positions"))
        option = plan.algorithm_name == "CTP_OPTION_EXERCISE"
        policy = None
        limit = market = (None, None)
        if offset:
            setting = self._input.futures_close_policy
            policy = (self.owner.futures_exchange(symbol), setting.overrides, setting.fallback)
            limit = self.owner.get_order_volume_bounds(symbol, OrderType.LIMIT, rule)
            market = self.owner.get_order_volume_bounds(symbol, OrderType.MARKET, rule)
        step, minimum = self.owner.execution_quantity_rule(symbol, plan.sizing)
        if offset:
            step = 1.0
        return (
            symbol,
            plan.final_target_volume,
            (offset, dual, protect, clear, dual, option),
            (step, plan.sizing.min_notional or 0.0, minimum, tick),
            limit,
            market,
            policy,
        )

    def subscribe(self, symbols: list[str]) -> None:
        """为当前阶段的品种准备行情。"""
        self._runtime.report_progress("executing")
        super().subscribe(symbols)
        quotes = self._owner.get_market_data(symbols)
        for symbol in symbols:
            strategy = self.strategies[symbol]
            strategy.initial = clone_price_data(quotes.get(symbol))

    def _check_orders(self) -> None:
        raise RuntimeError("该渠道未提供预核对结果")

    def account_command(self, cmd: Any) -> tuple:
        """执行账户级渠道请求并返回本次回执。"""
        if cmd.kind == "check_orders":
            self._check_orders()
        elif cmd.kind == "review":
            for group in self._previous:
                symbol = cast(str, group["symbol"])
                if (issue := self._reconcile_order_group(symbol, group)) is not None:
                    raise ExecutionError("COMMON.ORDER.TERMINAL_UNCONFIRMED", issue, True)
        elif cmd.kind == "refresh_cash":
            self._snapshot, issue = self._read_result_assets()
            if issue:
                raise ExecutionError("COMMON.POSITION.UNCONFIRMED", issue, True)
        elif cmd.kind.startswith("cleanup_"):
            symbol, order_id = cmd.key
            budget = cmd.cleanup_deadline - self.clock.monotonic()
            guard = self._runtime.account_control_guard
            with (
                termination_cleanup_scope(self._runtime, guard, symbol, seconds=budget),
                quota_wait_budget(cmd.cleanup_deadline, self.clock.monotonic),
            ):
                if budget <= 0:
                    raise TimeoutError("终止清理超过时间预算")
                if cmd.kind == "cleanup_query":
                    self._owner.refresh_pending_orders(symbol)
                elif cmd.kind == "cleanup_cancel":
                    if not self._owner.cancel_order(symbol, order_id):
                        raise ExecutionError("COMMON.CANCEL.FAILED", "撤单失败，订单终态尚未确认")
                else:
                    self._owner.reconcile_terminal_order(symbol, order_id)
        elif cmd.kind == "stop":
            self._stop(*cmd.cancellations)
        else:
            return super().account_command(cmd)
        return answer()

    def wake_calls(self) -> None:
        """打断正在等待账户限频的外部请求。"""
        if (guard := self._runtime.account_control_guard) is not None:
            guard.wake()

    def _stop(self, unconfirmed: bool, cancellations: list[tuple]) -> None:
        try:
            self._runtime.handle_termination_checkpoint()
        except ExecutionTerminated as exc:
            if exc.mode == "cancel_pending":
                exc.cancel_unconfirmed = unconfirmed
                exc.cancel_attempted = any(row[1] != "restricted" for row in cancellations)
                for (symbol, order_id), status, reason, terminal, error in cancellations:
                    key = f"{symbol}:{order_id}"
                    exc.cancel_outcomes[key] = dict(
                        request_status=status, reason=reason, terminal=terminal, query_error=error
                    )
                    if not terminal:
                        exc.cancel_details[key] = error or reason
                    if status == "failed":
                        exc.cancel_failed_order_ids.append(order_id)
            raise
        raise ExecutionTerminated(reason="执行已到截止时间", mode="graceful", trigger="timeout")

    @staticmethod
    def _review_basis(source: ObjectDict) -> tuple:
        rows = from_payload(list[UnifiedOrder], source["orders"] or [])
        return source["start_volume"], [
            (o.symbol, o.order_id, o.direction, o.volume, o.filled_volume, o.status) for o in rows
        ]

    def _reconcile_order_group(self, symbol: str, previous: ObjectDict) -> str | None:
        recovery_intent = cast("str | None", self._runtime.audit_context.get("execution_id"))
        context = {
            **self._runtime.audit_context,
            "execution_id": previous["execution_id"],
            "algorithm": previous["algorithm"],
        }
        recorded = previous.get("recorded_position")
        review = _simulation.OrderReview(
            self._review_basis(previous), self._review_basis(recorded) if isinstance(recorded, dict) else None
        )
        pending = dict(cast("dict[str,ObjectDict|None]", previous["pending"]))
        for order_id in review.missing():
            pending.setdefault(order_id, None)
        for order_id, evidence in pending.items():
            self._owner.handle_termination_checkpoint()
            if evidence is not None:
                review.accept(
                    (
                        symbol,
                        order_id,
                        str(evidence["direction"]).rsplit(".", 1)[-1],
                        evidence["volume"],
                        evidence["filled_volume"],
                        evidence["terminal_status"],
                    )
                )
                continue
            terminal = self._owner.reconcile_terminal_order(symbol, order_id)
            filled = review.accept_terminal(self._owner.ledger, (symbol, order_id))
            if terminal is None or filled is None:
                return f"上一轮委托 {order_id} 终态尚未确认，已阻断本次下单"
            if filled != terminal.filled_volume:
                terminal = copy_data(terminal, update={"filled_volume": filled})
            if not self._runtime.emit_audit_event(
                event_type=ExecutionEventType.ORDER_TERMINAL,
                status=ExecutionEventStatus.SUCCESS,
                reason_family=ExecutionReasonFamily.EXCHANGE,
                reason_code="COMMON.ORDER_TERMINAL",
                symbol=symbol,
                order_id=order_id,
                intent_id=recovery_intent,
                details=order_terminal_details(terminal),
                audit_context=context,
            ):
                return "旧委托终态保存失败，已阻断本次下单"
        try:
            expected, reviewed = self._owner.ledger.recover_orders(symbol, review)
        except RuntimeError as exc:
            return str(exc)
        if not self._runtime.emit_audit_event(
            event_type=ExecutionEventType.ORDER_POSITION_RECONCILED,
            status=ExecutionEventStatus.INFO,
            reason_family=ExecutionReasonFamily.ACCOUNT_STATE,
            reason_code="COMMON.POSITION.UNCONFIRMED",
            symbol=symbol,
            intent_id=recovery_intent,
            details={
                "expected_volume": expected,
                "terminal_cursor": previous.get("terminal_cursor", 0),
                "reviewed_fills": reviewed,
            },
            audit_context=context,
        ):
            return "旧委托核对结果保存失败，已阻断本次下单"
        return None

    def _symbol_session_block(self, symbol: str) -> tuple[str, str] | None:
        """返回该品种因交易时段不能下单时的 ``(reason_code, message)``；可下单则 ``None``.

        Notes
        -----
        时段只拦 dispatch，不拦换算。默认渠道没有品种级时段。
        """
        _ = symbol
        return None

    def _get_symbol_algorithm_name(self, standard_input: UnifiedStandardInput, symbol: str) -> str:
        """解析单个 symbol 最终使用的算法名称。"""
        resolved_algorithm = standard_input.get_resolved_symbol_algorithm(symbol)
        return str(resolved_algorithm.get("method", standard_input.algorithm.get("method", "SINGLE-MAKER")))

    def _plan_or_block_symbol(
        self,
        *,
        symbol: str,
        standard_input: UnifiedStandardInput,
        risk_symbol: bool,
        effective_curr_target: dict[str, float],
        planning_market_data: dict[str, UnifiedPriceData],
        sizing_decisions: dict[str, TargetSizingDecision],
        closed_in_portfolio: bool,
    ) -> _PlannedSymbolAlgorithm | tuple:
        """先换算，再按时段决定是计划下单还是 BLOCKED 带走证据."""
        resolved_algorithm = standard_input.get_resolved_symbol_algorithm(symbol)
        algorithm_name = self._get_symbol_algorithm_name(standard_input, symbol)
        sizing = sizing_decisions.get(symbol)
        target_volume = sizing.target_quantity if sizing is not None else None
        session_block = (
            (COMMON_SESSION_CLOSED, SESSION_CLOSED_MESSAGE)
            if closed_in_portfolio
            else self._symbol_session_block(symbol)
        )
        if session_block is not None:
            reason_code, message = session_block
            if sizing is not None:
                sizing.current_quantity = self._owner.ledger.net(symbol)
            return (symbol, target_volume, reason_code, message, True)
        if sizing is None or target_volume is None:
            code = sizing.reason_code if sizing is not None else "COMMON.SIZING.UNAVAILABLE"
            message = self._build_target_volume_planning_error(symbol, effective_curr_target, planning_market_data)
            blocked = sizing is not None and (
                code == "COMMON.MARKET_DATA.UNAVAILABLE" or sizing.sizing_mode == "quantity"
            )
            return (symbol, None, code, message, blocked)
        if sizing.current_quantity is None:
            sizing.current_quantity = self._owner.ledger.net(symbol)
        trade_rule = dict(standard_input.trade_rules.get(symbol, {}))
        futures_supported = self._owner.order_param_model == OrderParamModel.OFFSET
        avoid_close_today = (
            futures_supported
            and _simulation.futures_product(symbol) in standard_input.futures_close_policy.avoid_close_today
            and not risk_symbol
        )
        close_all_positions = (
            futures_supported or self._owner.order_param_model == OrderParamModel.POSITION_SIDE
        ) and (standard_input.extra.get("close_all_positions") is True or risk_symbol)
        avoid_close_today = avoid_close_today and not close_all_positions
        trade_rule.pop("avoid_close_today", None)
        if avoid_close_today:
            trade_rule["avoid_close_today"] = True
        if close_all_positions or "close_all_positions" in trade_rule:
            trade_rule["close_all_positions"] = close_all_positions
        return _PlannedSymbolAlgorithm(
            symbol=symbol,
            algorithm_name=algorithm_name,
            params=resolved_algorithm.get("params"),
            trade_rule=trade_rule,
            audit_context=self._build_symbol_audit_context(standard_input, symbol, algorithm_name),
            final_target_volume=target_volume,
            sizing=sizing,
        )

    def _planning_market_data(
        self, symbols: list[str], reference_symbols: tuple[str, ...]
    ) -> dict[str, UnifiedPriceData]:
        """可下单品种走阻塞行情；时段阻断品种只 peek 缓存，避免 CTP 等全列表合法盘口."""
        blocking = [symbol for symbol in symbols if self._symbol_session_block(symbol) is None]
        blocked = [symbol for symbol in symbols if symbol not in set(blocking)]
        market_data = self._owner._get_planning_market_data(blocking, reference_symbols, self._capture_reference_quotes)
        cached = getattr(self._owner, "_quotes", None)
        if not isinstance(cached, dict):
            return market_data
        for symbol in blocked:
            quote = cached.get(symbol)
            if quote is not None and symbol not in market_data:
                market_data[symbol] = quote
        return market_data

    def _capture_reference_quotes(self, _captured_at: float, quotes: dict[str, UnifiedPriceData]) -> None:
        self._reference_quotes = quotes

    def _plan_target_volumes_for_symbols(
        self,
        *,
        standard_input: UnifiedStandardInput,
        account_assets: UnifiedAccountAssets,
        symbols: list[str],
        effective_curr_target: dict[str, float],
        held: set[str],
        reference_symbols: tuple[str, ...] = (),
    ) -> tuple[dict[str, UnifiedPriceData], dict[str, TargetSizingDecision]]:
        """基于指定账户快照为一组品种规划目标数量."""
        if not symbols:
            if reference_symbols:
                self._planning_market_data([], reference_symbols)
            return {}, {}

        scoped_curr_target = effective_curr_target
        trade_rules = standard_input.trade_rules
        unchanged = {}
        if standard_input.target_mode == "quantity":
            trade_rules = {symbol: {**trade_rules.get(symbol, {}), "sizing_mode": "quantity"} for symbol in symbols}
            if reference_symbols and not is_degraded_snapshot_source(account_assets.source):
                unchanged = self._size_unchanged_quantities(scoped_curr_target, account_assets, trade_rules)
        if unchanged:
            self._quantity_only = account_assets, unchanged
            symbols = [symbol for symbol in symbols if symbol not in unchanged]
            scoped_curr_target = {
                symbol: scoped_curr_target[symbol] for symbol in symbols if symbol in scoped_curr_target
            }
        quote_symbols = self._planning_quote_symbols(symbols, scoped_curr_target, account_assets, trade_rules, held)
        planning_market_data = self._planning_market_data(quote_symbols, reference_symbols)
        sizing_decisions = self._owner.calculate_target_sizing(
            scoped_curr_target,
            account_assets,
            planning_market_data,
            trade_rules,
        )
        sizing_decisions.update(unchanged)
        return planning_market_data, sizing_decisions

    def _size_unchanged_quantities(
        self, targets: dict[str, float], assets: UnifiedAccountAssets, rules: dict[str, TradeRule]
    ) -> dict[str, TargetSizingDecision]:
        """跳过可信单边持仓已经满足的定手数目标。"""
        unchanged = {}
        for symbol, raw in targets.items():
            if not raw:
                continue
            sizing = self._owner._calculate_quantity_without_market_data(raw, assets, rules[symbol], symbol=symbol)
            if sizing is None or sizing.status != TargetSizingStatus.SIZED or sizing.target_quantity is None:
                continue
            target = sizing.target_quantity
            if not is_degraded_snapshot_source(assets.source) and self._owner.ledger.unchanged(symbol, target):
                unchanged[symbol] = sizing
        return unchanged

    def _planning_quote_symbols(
        self,
        symbols: list[str],
        targets: dict[str, float],
        assets: UnifiedAccountAssets,
        rules: dict[str, dict[str, object]],
        held: set[str],
    ) -> list[str]:
        """仅跳过可信快照中零目标且没有任何方向持仓的定手数合约。"""
        if is_degraded_snapshot_source(assets.source):
            return symbols
        return [
            symbol
            for symbol in symbols
            if symbol in held
            or targets.get(symbol, 0) != 0
            or rules.get(symbol, {}).get("sizing_mode", "weight") not in {"lots", "quantity"}
        ]

    def _build_target_volume_planning_error(
        self,
        symbol: str,
        effective_curr_target: dict[str, float],
        planning_market_data: dict[str, UnifiedPriceData],
    ) -> str:
        """为 target volume 规划失败生成明确错误信息."""
        weight = effective_curr_target.get(symbol, 0.0)
        if symbol not in planning_market_data:
            return f"{symbol} 缺少行情数据，无法规划 target_volume"
        quote_error = self._owner.market_data_error(planning_market_data[symbol], purpose="sizing")
        if quote_error:
            return f"{symbol} 行情不可用于定量：{quote_error}"
        if weight != 0 and planning_market_data[symbol].last_price <= 0:
            return f"{symbol} 价格无效，无法规划 target_volume"
        return f"{symbol} 无法规划 target_volume"

    def _build_symbol_audit_context(
        self,
        standard_input: UnifiedStandardInput,
        symbol: str,
        algorithm_name: str,
    ) -> AuditContext | None:
        """构造单品种执行会话的审计上下文."""
        audit = standard_input.extra.get("audit")
        if not isinstance(audit, dict):
            return None

        symbol_audit = _coerce_object_dict(audit)
        symbol_audit["symbol"] = symbol
        symbol_audit["algorithm"] = algorithm_name
        return symbol_audit

    def _emit_symbol_decision_events(
        self,
        standard_input: UnifiedStandardInput,
        results: list[AlgorithmResult],
    ) -> None:
        """
        为每个品种补发 symbol 级审计事件.

        Parameters
        ----------
        standard_input : UnifiedStandardInput
            本次执行的统一输入，用于构造每个品种的审计上下文。
        results : list[AlgorithmResult]
            合并后的按品种执行结果。

        Notes
        -----
        无操作品种记为 ``SYMBOL_SKIPPED``，其余记为 ``SYMBOL_DECISION_MADE``，
        并把品种级错误写入 ``details.error``，使失败原因能进入事件流被
        前端消费，而不再只躺在执行记录里。未配置审计时 ``emit_audit_event``
        自身静默跳过。
        """
        for result in results:
            if not result.symbol:
                continue
            is_skipped = result.status == ExecutionStatus.NOOP
            event_type = ExecutionEventType.SYMBOL_SKIPPED if is_skipped else ExecutionEventType.SYMBOL_DECISION_MADE
            reason_code = result.reason_code or (
                result.sizing.reason_code
                if is_skipped and result.sizing is not None
                else ("COMMON.SYMBOL_SKIPPED" if is_skipped else "COMMON.SYMBOL_DECISION_MADE")
            )
            reason_family = result.reason_family or _SYMBOL_EVENT_REASON_FAMILY_MAP.get(
                result.status, ExecutionReasonFamily.SYSTEM
            )
            details: dict[str, object] = {
                "decision": {
                    "symbol": result.symbol,
                    "algorithm": result.algorithm,
                    "status": result.status.value,
                    "target_volume": result.target_volume,
                    "orders_count": len(result.orders),
                },
            }
            if result.sizing is not None:
                details["sizing"] = to_payload(result.sizing, mode="json")
            if result.error:
                details["error"] = result.error
            self._runtime.emit_audit_event(
                event_type=event_type,
                status=_SYMBOL_EVENT_STATUS_MAP.get(result.status, ExecutionEventStatus.INFO),
                reason_family=reason_family,
                reason_code=reason_code,
                symbol=result.symbol,
                details=details,
                audit_context=self._build_symbol_audit_context(standard_input, result.symbol, result.algorithm),
            )

    def _read_result_assets(self) -> tuple[UnifiedAccountAssets, str | None]:
        """收尾查询失败也保留已生成的品种与订单证据。"""
        if not self._owner.ledger.settled:
            return UnifiedAccountAssets.unavailable(), "委托与成交尚未核清，暂不可用整户持仓"
        try:
            assets = self._owner.get_account_assets(positions="local")
            if any(not isfinite(position.volume) for position in assets.positions):
                return UnifiedAccountAssets.unavailable(), "最终持仓尚未确认"
            if is_degraded_snapshot_source(assets.source):
                return assets, "最终持仓尚未确认"
            return assets, None
        except (ExecutionTerminated, MemoryError):
            raise
        except Exception as exc:  # noqa: BLE001 - 收尾必须保留渠道 SDK 查询失败前的执行证据
            if getattr(exc, "requires_session_recovery", False):
                raise
            self._owner.logger.exception("执行收尾持仓查询失败")
            return UnifiedAccountAssets.unavailable(), execution_error_message(exc, "最终持仓查询")
