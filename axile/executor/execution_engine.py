"""实盘执行适配。采集换算输入、驱动策略协程并组装最终报告。"""

from __future__ import annotations

from typing import TYPE_CHECKING, Any

from axile.common.order_param_model import OrderParamModel
from axile.common.serialization import to_payload
from axile.domain.execution import (
    ExecutionEventStatus,
    ExecutionEventType,
    ExecutionReasonFamily,
)
from axile.executor.algorithms.core.base import resolve_algorithm
from axile.executor.algorithms.core.context import ExecutionError
from axile.executor.algorithms.exceptions import execution_error_message
from axile.executor.constants.trading import OrderType
from axile.executor.execution_pump import Strategy
from axile.executor.execution_runtime import ExecutionRuntime
from axile.executor.execution_venue import ExecutionVenue, answer
from axile.executor.models.execution_result import (
    AlgorithmResult,
    ExecutionStatus,
    TargetSizingDecision,
)
from axile.executor.order_terminal_audit import order_terminal_details
from axile.executor.order_volume_limits import user_max_single_order_size
from axile.executor.pricing import Pricing
from axile.executor.termination import ExecutionTerminated
from axile.executor.termination_cleanup import termination_cleanup_scope
from axile.server._native import _trading
from axile.server._native._trading import AccountAssets, PriceData, StandardInput, StandardOutput

if TYPE_CHECKING:
    from axile.executor.abstract_executor.base import AbstractExecutor


type ObjectDict = dict[str, object]
type AuditContext = ObjectDict
type TradeRule = ObjectDict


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
        self._reference_quotes: dict[str, PriceData] = {}

    def run(self, standard_input: StandardInput) -> StandardOutput:
        """执行通用编排流程."""
        self._reference_quotes = {}
        return self._execute(standard_input)

    prechecked = False

    def _execute(self, standard_input: StandardInput) -> StandardOutput:
        """采集输入与投影结果，交易推进和结算由常驻账本负责。"""
        self._owner.handle_termination_checkpoint()
        self._runtime.report_progress("planning")
        self._input = standard_input
        self.sizing.clear()
        self._planning_quotes: dict[str, PriceData] = {}
        self.snapshot = self._owner.initial_account_assets(standard_input)
        self.wake_event = self._runtime.wake_event
        self.parallel = self._owner._max_parallel_symbol_workers()
        rows, status, error, reason, (_, unavailable, message) = self.execute_engine(
            request=standard_input,
            deadline=self._runtime.deadline,
            prechecked=self.prechecked,
            persist=self._runtime.audit_sink is not None and bool(self._runtime.audit_context.get("execution_id")),
        )
        self._runtime.report_progress("settling")
        if unavailable:
            self.snapshot = AccountAssets.unavailable()
        results = {}
        for row, decision in rows:
            symbol = row[0]
            algorithm = (
                "POSITION-CONFIRMATION"
                if decision.confirmation
                else self._get_symbol_algorithm_name(standard_input, symbol)
            )
            result = self.project((row, decision), algorithm, self.sizing.get(symbol), self.snapshot)
            if symbol not in self.strategies:
                result.first_tick = self._planning_quotes.get(symbol)
            results[symbol] = result
            self._emit_symbol_decision(standard_input, result, decision)
        memory = self._runtime.memory
        if message:
            memory = {**memory, "message": message}
        return StandardOutput(
            account_assets=self.snapshot,
            memory=memory,
            symbol_results=results,
            status=ExecutionStatus(status),
            error=error,
            reason_code=reason,
            execution_time=self._runtime.elapsed_seconds(),
            channel_type=self._owner.channel_type,
            inputs=standard_input,
            frozen_quotes=self._reference_quotes,
        )

    def plan(self, cmd: Any) -> tuple:
        """提交渠道时段与合约规格，按账本的清单获取报价。"""
        quantity = self._input.target_mode == "quantity"
        candidates = cmd.planning_inputs(quantity and self.owner.order_param_model == OrderParamModel.OFFSET)
        rules = self._input.trade_rules
        sessions = {}
        facts = {}
        for symbol, weight, probe in candidates:
            rule = rules.setdefault(symbol, {})
            if quantity:
                rule["sizing_mode"] = "quantity"
            session = sessions[symbol] = self._symbol_session_block(symbol)
            spec = self.owner.sizing_inputs(symbol, weight, 0.0, self.snapshot, rule) if probe else None
            facts[symbol] = (rule.get("sizing_mode"), session is not None, spec if isinstance(spec, Pricing) else None)
        blocking, cached, references, unchanged = cmd.quote_requests(self.owner.ledger, facts)
        quotes = self._planning_market_data(blocking, cached, tuple(references))
        self._planning_quotes.update(quotes)
        commands = []
        errors = []
        for symbol, weight, _ in candidates:
            rule = rules[symbol]
            quote = quotes.get(symbol)
            if symbol in unchanged:
                reference = self._reference_quotes.get(symbol)
                price = reference.reference_price if reference else 0.0
                spec = self.owner.sizing_inputs(symbol, weight, price, self.snapshot, rule)
            else:
                spec = self.owner.pricing(symbol, weight, self.snapshot, quote, rule)
            session = sessions[symbol]
            if isinstance(spec, TargetSizingDecision):
                self.sizing[symbol] = spec
                error = None
                if session is None:
                    error = self.owner.market_data_error(quote, purpose="sizing") if quote else "缺少行情数据"
                errors.append((symbol, spec.reason_code, spec.sizing_mode, error, session))
            else:
                commands.append(self._strategy(symbol, rule, quote, spec, session))
        return answer(plans=commands, errors=errors)

    def record_sizing(self, plans: list[tuple], projections: list[tuple]) -> None:
        """冻结本次定量证据。目标仓位已经由账本接管。"""
        for (symbol, spec, *_), (weight, values) in zip(plans, projections, strict=True):
            self.sizing[symbol] = spec.evidence(symbol, weight, values)

    def _strategy(
        self,
        symbol: str,
        rule: TradeRule,
        quote: PriceData | None,
        spec: Pricing,
        session: tuple[str, str] | None,
    ) -> tuple:
        model = self.owner.order_param_model
        offset = model == OrderParamModel.OFFSET
        dual = model == OrderParamModel.POSITION_SIDE
        settings = self._input.futures_close_policy
        protect = offset and _trading.futures_product(symbol) in settings.avoid_close_today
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
            if (session_context := self._input.gm_session) is not None:
                rule["gm_session"] = session_context
            self.audit[symbol] = context
            tick = self.owner.get_tick_size(symbol)
            params = self._input.get_resolved_symbol_algorithm(symbol).get("params")
            self.strategies[symbol] = Strategy(
                resolve_algorithm(name, self.owner.channel_type, model), params, rule, tick, quote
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
            strategy.initial = quotes.get(symbol)

    def _check_orders(self) -> None:
        raise RuntimeError("该渠道未提供预核对结果")

    def account_command(self, cmd: Any) -> tuple:
        """执行账户级渠道请求并返回本次回执。"""
        if cmd.kind == "check_orders":
            self._check_orders()
        elif cmd.kind in {"save_terminal", "save_review"}:
            self._save_recovery(cmd)
        elif cmd.kind == "refresh_cash":
            self.snapshot, issue = self._read_result_assets()
            if issue:
                raise ExecutionError("COMMON.POSITION.UNCONFIRMED", issue, True)
        elif cmd.kind.startswith("cleanup_"):
            symbol, order_id = cmd.key
            with termination_cleanup_scope(self._runtime, cmd.cleanup_deadline):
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
        if (guard := self.owner.get_control_session()) is not None:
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

    def _save_recovery(self, cmd: Any) -> None:
        """按原执行归属写入账本选定的终态和核对结果。"""
        execution_id, algorithm, symbol, cursor = cmd.review_origin
        context = self._runtime.audit_context
        origin = {
            "symbol": symbol,
            "intent_id": context.get("execution_id"),
            "audit_context": {**context, "execution_id": execution_id, "algorithm": algorithm},
        }
        if cmd.kind == "save_terminal":
            order = cmd.review_order
            written = self._runtime.emit_audit_event(
                event_type=ExecutionEventType.ORDER_TERMINAL,
                status=ExecutionEventStatus.SUCCESS,
                reason_family=ExecutionReasonFamily.EXCHANGE,
                reason_code="COMMON.ORDER_TERMINAL",
                order_id=order.order_id,
                details=order_terminal_details(order),
                **origin,
            )
        else:
            expected, fills = cmd.reviewed_fills
            written = self._runtime.emit_audit_event(
                event_type=ExecutionEventType.ORDER_POSITION_RECONCILED,
                status=ExecutionEventStatus.INFO,
                reason_family=ExecutionReasonFamily.ACCOUNT_STATE,
                reason_code="COMMON.POSITION.UNCONFIRMED",
                details={"expected_volume": expected, "terminal_cursor": cursor, "reviewed_fills": fills},
                **origin,
            )
        if not written:
            raise ExecutionError("COMMON.ORDER.TERMINAL_UNCONFIRMED", "旧委托核对记录保存失败，已阻断本次下单", True)

    def _symbol_session_block(self, symbol: str) -> tuple[str, str] | None:
        """返回该品种因交易时段不能下单时的 ``(reason_code, message)``；可下单则 ``None``.

        Notes
        -----
        时段只拦 dispatch，不拦换算。默认渠道没有品种级时段。
        """
        _ = symbol
        return None

    def _get_symbol_algorithm_name(self, standard_input: StandardInput, symbol: str) -> str:
        """解析单个 symbol 最终使用的算法名称。"""
        resolved_algorithm = standard_input.get_resolved_symbol_algorithm(symbol)
        return str(resolved_algorithm.get("method", standard_input.algorithm.get("method", "SINGLE-MAKER")))

    def _planning_market_data(
        self, blocking: list[str], blocked: list[str], reference_symbols: tuple[str, ...]
    ) -> dict[str, PriceData]:
        """按账本要求阻塞取价或只读缓存。"""
        market_data = self._owner._get_planning_market_data(blocking, reference_symbols, self._capture_reference_quotes)
        cached = getattr(self._owner, "_quotes", None)
        if not isinstance(cached, dict):
            return market_data
        for symbol in blocked:
            quote = cached.get(symbol)
            if quote is not None and symbol not in market_data:
                market_data[symbol] = quote
        return market_data

    def _capture_reference_quotes(self, _captured_at: float, quotes: dict[str, PriceData]) -> None:
        self._reference_quotes = quotes

    def _build_symbol_audit_context(
        self,
        standard_input: StandardInput,
        symbol: str,
        algorithm_name: str,
    ) -> AuditContext | None:
        """构造单品种执行会话的审计上下文."""
        audit = standard_input.audit
        if audit is None:
            return None

        symbol_audit = _coerce_object_dict(audit)
        symbol_audit["symbol"] = symbol
        symbol_audit["algorithm"] = algorithm_name
        return symbol_audit

    def _emit_symbol_decision(self, standard_input: StandardInput, result: AlgorithmResult, decision: Any) -> None:
        """将账本选定的事件与外部审计上下文一起送交审计出口。"""
        if not result.symbol:
            return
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
            event_type=ExecutionEventType(decision.event),
            status=ExecutionEventStatus(decision.severity),
            reason_family=ExecutionReasonFamily(decision.audit_family),
            reason_code=decision.audit_code,
            symbol=result.symbol,
            details=details,
            audit_context=self._build_symbol_audit_context(standard_input, result.symbol, result.algorithm),
        )

    def _read_result_assets(self) -> tuple[AccountAssets, str | None]:
        """收尾查询失败也保留已生成的品种与订单证据。"""
        if not self._owner.ledger.settled:
            return AccountAssets.unavailable(), "委托与成交尚未核清，暂不可用整户持仓"
        try:
            return self._owner.get_account_assets(positions="local").settlement_snapshot()
        except (ExecutionTerminated, MemoryError):
            raise
        except Exception as exc:  # noqa: BLE001 - 收尾必须保留渠道 SDK 查询失败前的执行证据
            if getattr(exc, "requires_session_recovery", False):
                raise
            self._owner.logger.exception("执行收尾持仓查询失败")
            return AccountAssets.unavailable(), execution_error_message(exc, "最终持仓查询")
