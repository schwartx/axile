"""把 Rust 发出的单次命令翻译为渠道调用。SDK 请求期间不持有账本借用。"""

from __future__ import annotations

import asyncio
import traceback
from typing import TYPE_CHECKING, Any

from axile.common.order_param_model import OrderParamModel
from axile.domain.execution import (
    ExecutionEventStatus,
    ExecutionEventType,
    ExecutionReasonFamily,
)
from axile.executor.account_control.decorator_support import resolve_control_session
from axile.executor.account_control.scope import account_control_scope
from axile.executor.account_control.transport import ControlIO
from axile.executor.algorithms.core.context import ExecutionError
from axile.executor.algorithms.utils.clock import Clock, clock_now_iso, get_default_clock
from axile.executor.execution_pump import ExecutionPump, Feed, Strategy
from axile.executor.ledger_codec import decode_order, decode_trade
from axile.executor.market_data_validation import MarketDataPurpose, MarketDataUnavailableError
from axile.executor.models.execution_result import AlgorithmResult, ExecutionStatus, TargetSizingDecision
from axile.executor.models.unified_account_assets import UnifiedAccountAssets
from axile.executor.models.unified_order import OrderDirection, OrderType
from axile.executor.models.unified_price import UnifiedPriceData
from axile.executor.order_submission_context import order_submission_context
from axile.executor.termination import ExecutionSignal, ExecutionTerminated

if TYPE_CHECKING:
    from axile.executor.abstract_executor.base import AbstractExecutor


def answer(
    *,
    order_id: str | None = None,
    plans: list[tuple] | None = None,
    errors: list[tuple] | None = None,
    status: str | None = None,
) -> tuple:
    """返回外部操作成功时的原生回执字段。"""
    return (None, order_id, plans, errors or [], status)


class ExecutionVenue:
    """实盘与仿真共用意图出口，外部输入在各自的渠道边界采集。"""

    virtual = False
    parallel = 1
    wake_event: ExecutionSignal | None = None

    def __init__(self, owner: AbstractExecutor, clock: Clock | None = None):
        self._owner = owner
        self.clock = clock or get_default_clock()
        self._sizing: dict[str, TargetSizingDecision] = {}
        self.strategies: dict[str, Strategy] = {}
        self.feeds: dict[int, Feed] = {}
        self.memory: dict[str, dict[str, Any]] = {}
        self.audit: dict[str, dict[str, Any]] = {}
        self.run_id = ""

    @property
    def owner(self) -> Any:
        """提供实际渠道 I/O 的执行器。"""
        return self._owner

    def execute_engine(
        self, *, targets: tuple, deadline: float | None, previous: bool, clearing: bool, prechecked: bool, persist: bool
    ) -> tuple:
        """绑定本轮身份和目标并交由账户循环推进。"""
        run = self.owner.account_orders.execution
        if not run:
            raise RuntimeError("当前执行未绑定账户")
        self.run_id = run
        control = resolve_control_session(self.owner) or ControlIO.standalone(self.owner, run, self.clock)
        with account_control_scope(self.owner, control):
            self.owner.ledger.start_engine(
                run,
                deadline,
                (previous, clearing, prechecked, persist),
                self.parallel,
                targets,
                control.instance_id,
            )
            try:
                return asyncio.run(ExecutionPump(self, run).drive())
            except ExecutionTerminated as exc:
                # 终止信号要带回撤单证据，已退出的 Runner 栈帧不再持有策略任务和行情。
                traceback.clear_frames(exc.__traceback__)
                raise

    def plan(self, candidates: list[tuple]) -> tuple:
        """为账本选中的候选品种提供目标换算和交易规则。"""
        raise NotImplementedError

    def volume_sample(self, feed: Feed) -> tuple[float | None, int | None]:
        """累计流直接采样当前盘口；增量流按需订阅，由账本随事件累加。"""
        quote = feed.data
        if quote is None:
            raise MarketDataUnavailableError(feed.symbol, "无市场量观测起点")
        if quote.volume_is_cumulative:
            return quote.known_volume, quote.timestamp
        require = getattr(self.owner, "require_market_trades", None)
        if require is not None:
            require(feed.symbol)
        feed.observe_volume()
        return 0.0, None

    def record_sizing(self, plans: list[tuple], projections: list[tuple]) -> None:
        """有审计输出的渠道在这里接收换算结果。"""

    def wake_calls(self) -> None:
        """虚拟渠道没有阻塞中的外部调用。"""

    def stop_mode(self) -> str | None:
        """读取外部终止请求的清理方式。"""
        return self.owner.get_termination_mode()

    def perform(self, cmd: Any) -> tuple:
        """命令和回执仅在执行引擎内配对。"""
        match cmd.kind:
            case "plan":
                return self.plan(cmd.candidates)
            case "query_orders":
                self.owner.refresh_pending_orders(None, _reservation=cmd.ticket)
            case "subscribe":
                self.subscribe(cmd.symbols)
            case "submit":
                return answer(order_id=self._submit(cmd))
            case "cancel":

                def needs_cancel() -> bool:
                    return self.owner.ledger.check_command(
                        self.run_id, cmd.leg, cmd.ticket, self.clock.monotonic(), int(self.clock.time() * 1000), cmd.key
                    )

                def validate_cancel() -> None:
                    if not needs_cancel():
                        raise ExecutionError("COMMON.EXECUTION.CANCELLED", "原单已终态，无需撤销")

                if not needs_cancel():
                    return answer()
                with order_submission_context({}, validate=validate_cancel):
                    if not self.owner.cancel_order(*cmd.key, _reservation=cmd.ticket):
                        raise ExecutionError("COMMON.CANCEL.FAILED", "撤单失败，订单终态尚未确认")
            case "reconcile":
                self.owner.reconcile_terminal_order(*cmd.key, _reservation=cmd.ticket)
            case "trades":
                for trade in self.owner.query_trades(*cmd.key, _reservation=cmd.ticket):
                    self.owner.record_trade(trade)
            case "exercise" | "query_exercise":
                return self._exercise(cmd)
            case "save_orders":
                self._save(cmd)
            case _:
                return self.account_command(cmd)
        return answer()

    def account_command(self, cmd: Any) -> tuple:
        """执行账户级渠道请求并返回本次回执。"""
        raise ValueError(f"未知账户命令 {cmd.kind}")

    def subscribe(self, symbols: list[str]) -> None:
        """为当前阶段的品种准备行情。"""
        self.owner.initialize_websocket(symbols)

    def validate_quote(self, symbol: str, quote: UnifiedPriceData | None, purpose: MarketDataPurpose) -> None:
        """在行情消费和实际发送边界校验品种与有效期。"""
        error = (
            "行情品种不匹配"
            if quote is not None and quote.symbol != symbol
            else self.owner.market_data_error(quote, purpose=purpose)
        )
        if error is not None:
            raise MarketDataUnavailableError(symbol, error)

    def _submit(self, cmd: Any) -> str:
        buy, market, quantity, price, offset, side, reduce_only, parent = cmd.submission
        symbol = cmd.symbol
        direction = OrderDirection.BUY if buy else OrderDirection.SELL
        kind = OrderType.MARKET if market else OrderType.LIMIT
        feed = self.feeds.get(cmd.leg)
        quote = feed.decisions.get(cmd.intent) if feed else None
        if feed is None or quote is None:
            raise ExecutionError("COMMON.EXECUTION.CANCELLED", "发送请求已撤回", True)
        kwargs: dict[str, Any] = {}
        if self.owner.order_param_model == OrderParamModel.OFFSET:
            kwargs.update(offset_flag=offset, trade_rule=feed.rules)
            if decision := cmd.close_decision:
                self._close_audit(symbol, decision)
        if side:
            kwargs.update(position_side=side, reduce_only=reduce_only)

        def validate() -> None:
            self.owner.handle_termination_checkpoint(symbol)
            self.owner.ledger.check_command(
                self.run_id, cmd.leg, cmd.ticket, self.clock.monotonic(), int(self.clock.time() * 1000)
            )
            self.validate_quote(symbol, quote, "sizing" if market and not parent else "order")

        if (sizing := self._sizing.get(symbol)) is not None:
            # 同一合约的减仓和反向开仓可以使用不同的规划汇率。
            kwargs["_conversion"] = sizing.value_conversion
        context = self.audit.get(symbol, {})
        with order_submission_context(context, validate=validate):
            order = self.owner.place_order(symbol, direction, kind, quantity, price, _reservation=cmd.ticket, **kwargs)
        self._submitted(cmd, order, context, side, parent)
        return order.order_id

    def _submitted(self, cmd: Any, order: Any, context: dict, side: str | None, parent: tuple | None) -> None:
        symbol = cmd.symbol
        intent = f"{self.run_id}:{cmd.intent}"
        self.owner.register_order_audit_metadata(
            order.order_id,
            dict(
                audit_context=context,
                symbol=symbol,
                intent_id=intent,
                position_side=side,
                parent_order_id=parent[0] if parent else None,
            ),
        )
        self.owner.emit_audit_event(
            event_type=ExecutionEventType.ORDER_SUBMITTED,
            status=ExecutionEventStatus.INFO,
            reason_family=ExecutionReasonFamily.EXECUTION_STRATEGY,
            reason_code="COMMON.ORDER_SUBMITTED",
            symbol=symbol,
            order_id=order.order_id,
            client_order_id=order.extra.get("cl_ord_id" if self.owner.channel_type == "gm" else "client_order_id"),
            intent_id=intent,
            audit_context=context,
            details={
                "order": {
                    "direction": order.direction.value,
                    "order_type": order.order_type.value,
                    "volume": float(order.volume),
                    "price": float(order.price),
                },
                "parent_order_id": parent[0] if parent else None,
            },
        )

    def _close_audit(self, symbol: str, close_decision: tuple) -> None:
        from axile.server._native import _simulation

        product, priority, source, legs = close_decision
        decision = dict(
            product=product,
            priority=priority,
            source=source,
            mode=self.owner._futures_close_policy.mode,
            preset_version=_simulation.PRESET_VERSION,
            symbol=symbol,
            exchange=self.owner.futures_exchange(symbol),
            observed_at=clock_now_iso(self.clock),
            legs=[{"volume": qty, "offset_flag": offset} for qty, offset in legs],
        )
        if source == "exchange":
            decision["reason"] = "交易所决定平仓顺序" if product else "非普通期货合约"
        self.owner.emit_audit_event(
            event_type=ExecutionEventType.FUTURES_CLOSE_PLANNED,
            status=ExecutionEventStatus.INFO,
            reason_family=ExecutionReasonFamily.EXECUTION_STRATEGY,
            reason_code="FUTURES.CLOSE_POLICY",
            symbol=symbol,
            audit_context=self.audit.get(symbol),
            details={"futures_close_decision": decision},
        )

    def _save(self, cmd: Any) -> None:
        start, expected, rows = cmd.changes
        keys = ("symbol", "order_id", "direction", "order_type", "volume", "price", "status", "filled_volume")
        details: dict[str, Any] = {"orders": [dict(zip(keys, row, strict=True)) for row in rows]}
        if start is not None:
            details["start_volume"] = start
        if expected is not None:
            details["expected_volume"] = expected
        if not self.owner.emit_audit_event(
            event_type=ExecutionEventType.POSITION_CHECKPOINT,
            status=ExecutionEventStatus.INFO,
            reason_family=ExecutionReasonFamily.ACCOUNT_STATE,
            reason_code="COMMON.POSITION.UNCONFIRMED",
            symbol=cmd.symbol,
            order_id=rows[0][1] if len(rows) == 1 else None,
            audit_context=self.audit.get(cmd.symbol),
            details=details,
        ):
            raise ExecutionError("COMMON.POSITION.UNCONFIRMED", "待核对委托保存失败")

    def _exercise(self, cmd: Any) -> tuple:
        action, qty, check = cmd.exercise
        if cmd.kind == "exercise":
            if check and action == "exercise" and not self.owner.is_exercise_valuable(cmd.symbol):
                raise ExecutionError("COMMON.OPTION.NO_VALUE", "期权无内在价值，已跳过行权", True)
            self.owner.ledger.check_command(
                self.run_id, cmd.leg, cmd.ticket, self.clock.monotonic(), int(self.clock.time() * 1000)
            )
            record = self.owner.submit_option_action(
                symbol=cmd.symbol, action=action, volume=qty, trade_rule=self.strategies[cmd.symbol].rules
            )
        else:
            record = self.owner.get_option_action_status(action)
        if record is None:
            return answer()
        state = record.status.value
        self.memory[cmd.symbol]["option_action"] = dict(order_ref=record.order_ref, final_status=state)
        return answer(order_id=record.order_ref, status=state)

    def project(
        self, row: tuple, algorithm: str, sizing: TargetSizingDecision | None, assets: UnifiedAccountAssets | None
    ) -> AlgorithmResult:
        """把账本结算行转换为只供输出使用的品种报告。"""
        symbol, state, (start, target, final, expected, confirmed), issue, orders, trades = row
        code, message = issue or (None, None)
        strategy = self.strategies.get(symbol)
        family = None
        if code in {"COMMON.ORDER.RESTING", "COMMON.TARGET.NOT_REACHED"}:
            family = ExecutionReasonFamily.EXECUTION_STRATEGY
        elif code == "COMMON.POSITION.UNCONFIRMED":
            family = ExecutionReasonFamily.ACCOUNT_STATE
        elif code and (strategy is None or code == "COMMON.SESSION.CLOSED"):
            family = ExecutionReasonFamily.MARKET_RULE
        return AlgorithmResult(
            symbol=symbol,
            algorithm=algorithm,
            status=ExecutionStatus(state),
            start_volume=start,
            target_volume=target,
            final_volume=final,
            expected_volume=expected,
            position_confirmed=confirmed,
            error=None if code == "COMMON.ORDER.RESTING" or state == "NOOP" else message,
            outcome_reason=message,
            reason_code=code,
            reason_family=family,
            sizing=sizing,
            first_tick=strategy.initial if strategy else None,
            orders=[decode_order(o) for o in orders],
            trades=[decode_trade(t) for t in trades],
            account_assets=assets,
            memory=self.memory.get(symbol, {}),
        )
