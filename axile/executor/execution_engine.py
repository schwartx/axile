"""实盘执行适配。采集换算输入、驱动策略协程并组装最终报告。"""

from __future__ import annotations

import asyncio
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
from axile.executor.order_volume_limits import user_max_single_order_size
from axile.executor.pricing import Pricing
from axile.executor.session_closed import COMMON_SESSION_CLOSED, SESSION_CLOSED_MESSAGE
from axile.executor.termination import ExecutionTerminated
from axile.executor.termination_cleanup import termination_cleanup_scope
from axile.server._native import _simulation

if TYPE_CHECKING:
    from axile.executor.abstract_executor.base import AbstractExecutor


type ObjectDict = dict[str, object]
type AuditContext = ObjectDict
type TradeRule = ObjectDict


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


class ExecutionEngine(ExecutionVenue):
    """连接实盘渠道、策略与常驻账本。"""

    def __init__(self, owner: AbstractExecutor, runtime: ExecutionRuntime | None = None) -> None:
        super().__init__(owner)
        self._runtime = runtime or owner.require_execution_runtime()
        self._reference_quotes: dict[str, UnifiedPriceData] = {}

    def run(self, standard_input: UnifiedStandardInput) -> UnifiedStandardOutput:
        """执行通用编排流程."""
        self._reference_quotes = {}
        output = self._execute(standard_input)
        self._attach_replay_references(output)
        return output

    def _attach_replay_references(self, output: UnifiedStandardOutput) -> None:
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
        if references:
            output.extra["replay_reference_quotes"] = references

    prechecked = False

    def _execute(self, standard_input: UnifiedStandardInput) -> UnifiedStandardOutput:
        """采集输入与投影结果，交易推进和结算由常驻账本负责。"""
        self._owner.handle_termination_checkpoint()
        self._runtime.report_progress("planning")
        self._input = standard_input
        self._sizing: dict[str, TargetSizingDecision] = {}
        self._planning_quotes: dict[str, UnifiedPriceData] = {}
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
                if symbol not in self._sizing and row[1] == "NOOP" and row[2][4]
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
        """批量采集报价和外部交易规则，换算与分派使用同一笔账本读取。"""
        rules = {s: dict(self._input.trade_rules.get(s, {})) for s, *_ in candidates}
        if self._input.target_mode == "quantity":
            for rule in rules.values():
                rule["sizing_mode"] = "quantity"
        sessions = {s: self._symbol_session_block(s) for s, _, _, closed, _ in candidates if not closed}
        unchanged = {
            s for s, w, _, closed, _ in candidates if not closed and w and self._unchanged_lots(s, w, rules[s])
        }
        symbols = [
            s
            for s, w, _, closed, held in candidates
            if not closed
            and s not in unchanged
            and (held or w or rules[s].get("sizing_mode") not in {"quantity", "lots"})
        ]
        quotes = self._planning_market_data(symbols, tuple(rules), sessions)
        self._planning_quotes.update(quotes)
        commands = []
        errors = []
        for symbol, weight, _, closed, _ in candidates:
            if closed:
                errors.append((symbol, None, COMMON_SESSION_CLOSED, SESSION_CLOSED_MESSAGE, True))
                continue
            rule = rules[symbol]
            quote = quotes.get(symbol)
            if symbol in unchanged:
                reference = self._reference_quotes.get(symbol)
                price = (
                    reference.last_price
                    if reference
                    and reference.timestamp > 0
                    and isfinite(reference.last_price)
                    and reference.last_price > 0
                    else 0.0
                )
                spec = self.owner.sizing_inputs(symbol, weight, price, self._snapshot, rule)
            else:
                spec = self.owner.pricing(symbol, weight, self._snapshot, quote, rule)
            session = sessions[symbol]
            if isinstance(spec, TargetSizingDecision):
                self._sizing[symbol] = spec
                errors.append(self._reject_input(symbol, quote, spec, session))
            else:
                commands.append(self._strategy(symbol, rule, quote, spec, session))
        return answer(plans=commands, errors=errors)

    def _unchanged_lots(self, symbol: str, weight: float, rule: TradeRule) -> bool:
        if (
            self._input.target_mode != "quantity"
            or self.owner.order_param_model != OrderParamModel.OFFSET
            or not float(weight).is_integer()
        ):
            return False
        spec = self.owner.sizing_inputs(symbol, weight, 0.0, self._snapshot, rule)
        return isinstance(spec, Pricing) and self.owner.ledger.unchanged(symbol, weight, spec)

    def record_sizing(self, plans: list[tuple], projections: list[tuple]) -> None:
        """冻结本次定量证据。目标仓位已经由账本接管。"""
        for (symbol, spec, *_), (weight, values) in zip(plans, projections, strict=True):
            item = spec.evidence(symbol, weight, values)
            if item.status == TargetSizingStatus.SIZED:
                item.value_conversion = self.owner._get_execution_value_conversion(symbol, self._snapshot)
            self._sizing[symbol] = item

    def _reject_input(
        self, symbol: str, quote: UnifiedPriceData | None, item: TargetSizingDecision, session: tuple[str, str] | None
    ) -> tuple:
        if session is not None:
            return (symbol, None, *session, True)
        blocked = item.reason_code == "COMMON.MARKET_DATA.UNAVAILABLE" or item.sizing_mode == "quantity"
        error = self.owner.market_data_error(quote, purpose="sizing") if quote else "缺少行情数据"
        return (symbol, None, item.reason_code, f"{symbol} {error or item.reason_code}，无法换算目标数量", blocked)

    def _strategy(
        self,
        symbol: str,
        rule: TradeRule,
        quote: UnifiedPriceData | None,
        spec: Pricing,
        session: tuple[str, str] | None,
    ) -> tuple:
        model = self.owner.order_param_model
        offset = model == OrderParamModel.OFFSET
        dual = model == OrderParamModel.POSITION_SIDE
        settings = self._input.futures_close_policy
        protect = offset and _simulation.futures_product(symbol) in settings.avoid_close_today
        name = self._get_symbol_algorithm_name(self._input, symbol)
        option = name == "CTP_OPTION_EXERCISE"
        tick = None
        limit = market = (None, None)
        policy = None
        if session is None:
            context = {
                **self._runtime.audit_context,
                **(self._build_symbol_audit_context(self._input, symbol, name) or {}),
                "symbol": symbol,
                "algorithm": name,
            }
            if "gm_session" in context:
                rule["gm_session"] = context["gm_session"]
            self.audit[symbol] = context
            tick = self.owner.get_tick_size(symbol)
            params = self._input.get_resolved_symbol_algorithm(symbol).get("params")
            self.strategies[symbol] = Strategy(
                resolve_algorithm(name, self.owner.channel_type, model), params, rule, tick, clone_price_data(quote)
            )
            if offset:
                policy = (self.owner.futures_exchange(symbol), settings.overrides, settings.fallback)
                limit = self.owner.get_order_volume_bounds(symbol, OrderType.LIMIT, rule)
                market = self.owner.get_order_volume_bounds(symbol, OrderType.MARKET, rule)
            elif spec.kind == "gm":
                limit = market = (None, user_max_single_order_size(rule))
        return (symbol, spec, (offset, dual, protect, option), tick, limit, market, policy, session)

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

    def _planning_market_data(
        self, symbols: list[str], reference_symbols: tuple[str, ...], sessions: dict[str, tuple[str, str] | None]
    ) -> dict[str, UnifiedPriceData]:
        """可下单品种走阻塞行情；时段阻断品种只 peek 缓存，避免 CTP 等全列表合法盘口."""
        blocking = [s for s in symbols if sessions[s] is None]
        blocked = [s for s in symbols if sessions[s] is not None]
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
