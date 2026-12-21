"""账户级 asyncio 宿主。Rust 出命令并决定唤醒，宿主只管理 I/O 和协程。"""

from __future__ import annotations

import asyncio
import os
import threading
import traceback
from collections.abc import Iterator
from contextlib import contextmanager
from dataclasses import dataclass, field
from typing import Any

from axile.brokers import get_broker_plugin
from axile.common.order_param_model import OrderParamModel
from axile.domain.execution import ExecutionKind, ExecutionReasonFamily
from axile.executor.algorithms.core.base import AlgorithmFunc
from axile.executor.algorithms.core.context import AlgorithmContext, ExecutionError, MarketTrade
from axile.executor.algorithms.exceptions import execution_error_message
from axile.executor.algorithms.utils.clock import get_default_clock
from axile.executor.commands import order_rejected, validate_quote
from axile.executor.market_data_validation import MarketDataUnavailableError
from axile.executor.models.execution_result import (
    AlgorithmResult,
    ExecutionOutcome,
    ExecutionStatus,
    TargetSizingDecision,
)
from axile.executor.models.portfolio_target import PortfolioTarget
from axile.executor.order_cancellation import CancelNotAllowedError
from axile.executor.pricing import ConvertedPricing
from axile.executor.quota import AccountControlBlockedError, account_control_scope
from axile.executor.replay_actions import record_market_trade
from axile.executor.request import product_key
from axile.executor.termination import ExecutionTerminated, ExecutionTerminationController
from axile.server._native import _trading
from axile.server._native._trading import PriceData
from axile.server.db.models import now_str

type Failure = tuple[str, str, bool, float | None]


def failure(exc: Exception) -> Failure:
    """区分本地阻断、柜台明确拒绝及未知结果。"""
    if isinstance(exc, ExecutionError):
        return exc.code, str(exc), exc.blocked, exc.retry_after
    if isinstance(exc, _trading.CommandError):
        return exc.args[1], exc.args[0], True, exc.args[2]
    if isinstance(exc, CancelNotAllowedError):
        return "COMMON.CANCEL.RESTRICTED", exc.execution_error, True, None
    if isinstance(exc, MarketDataUnavailableError):
        return exc.reason_code, str(exc), True, None
    if isinstance(exc, AccountControlBlockedError):
        return exc.reason_code or "COMMON.ACCOUNT_CONTROL.BLOCKED", exc.execution_error, True, None
    if order_rejected(exc):
        return "COMMON.ORDER.REJECTED", execution_error_message(exc, "报单"), False, None
    return "COMMON.EXECUTION.ERROR", execution_error_message(exc), False, None


@dataclass(slots=True)
class Strategy:
    """策略配置与外部行情。目标量和执行状态保存在账本。"""

    name: str
    function: AlgorithmFunc | None = None
    params: Any = None
    rules: dict[str, Any] = field(default_factory=dict)
    tick: float | None = None
    initial: PriceData | None = None
    memory: dict[str, Any] = field(default_factory=dict)
    rejection: TargetSizingDecision | None = None
    pricing: ConvertedPricing | None = None
    reference: PriceData | None = None


def execution_result(engine, run, strategies, assets, method=None):
    """在原生结论上补齐策略信息，保留交易接口对定量结果的标注。"""
    result = engine.execution_result(run, assets)
    for symbol, row in result["symbol_results"].items():
        strategy = strategies.get(symbol)
        if row.pop("confirmation") and method is not None:
            row["algorithm"] = "POSITION-CONFIRMATION"
        elif strategy is not None:
            row["algorithm"] = strategy.name
        else:
            row["algorithm"] = method(symbol) if method else ""
        row["first_tick"] = strategy.initial if strategy else None
        row["memory"] = strategy.memory if strategy else {}
        if strategy is None:
            continue
        if (quote := strategy.reference) and quote.reference_price:
            if strategy.initial is None or not strategy.initial.book_valid:
                result.setdefault("replay_reference_quotes", {})[symbol] = {
                    "price": quote.reference_price,
                    "timestamp": quote.timestamp,
                }
        if strategy.rejection is not None:
            row["sizing"] = strategy.rejection
        elif strategy.pricing is not None and row["sizing"] is not None:
            strategy.pricing.annotate(row["sizing"])
    return result


def execution_symbols(engine, run, strategies, assets, method=None):
    """为仿真和独立执行构造与服务端同源的品种结果。"""
    result = execution_result(engine, run, strategies, assets, method)
    symbols = {}
    for symbol, row in result["symbol_results"].items():
        row["status"] = ExecutionStatus(row["status"])
        if row["reason_family"] is not None:
            row["reason_family"] = ExecutionReasonFamily(row["reason_family"])
        row["outcome"] = ExecutionOutcome(row["outcome"])
        symbols[symbol] = AlgorithmResult(**row, account_assets=result["account_assets"])
    return symbols


class Feed:
    """一次算法调用订阅的原始行情。仅逐帧接口排队，最新盘口只保留引用。"""

    def __init__(self, pump: ExecutionLoop, owner, symbol: str, leg: int, strategy: Strategy):
        self.pump = pump
        self.owner = owner
        self.symbol = symbol
        self.leg = leg
        self.rules = strategy.rules
        self.tick = strategy.tick
        self.state = _trading.MarketFeed(pump.execution_id, leg, symbol, strategy.initial)
        self._observing = False

    def _quote(self, raw: PriceData) -> None:
        if self._active() and self.state.quote(self.pump.engine, raw):
            self.pump.signal()

    def _trade(self, trade: MarketTrade) -> None:
        if not self._active():
            return
        record_market_trade(self.owner, self.symbol, trade)
        if self.state.trade(self.pump.engine, trade):
            self.pump.signal()

    def observe_quotes(self) -> None:
        """按品种订阅盘口，接入期间只注册一次。"""
        if not self._observing:
            self._require_active()
            self.owner._callback_dispatcher.register_price_callback(self._quote, symbols=[self.symbol])
            self._observing = True

    def _active(self) -> bool:
        return self.pump.feeds.get(self.leg) is self

    def _require_active(self) -> None:
        if not self._active():
            raise RuntimeError("策略已退出")

    def volume(self) -> float:
        """只在本次执行腿存活期间消费行情增量。"""
        self._require_active()
        total = self._volume()
        if total is None:
            raise MarketDataUnavailableError(self.symbol, "市场成交量缺失或累计量已重置")
        return total

    def _volume(self):
        try:
            total, incremental = self.state.volume(self.pump.engine)
        except ValueError as exc:
            raise MarketDataUnavailableError(self.symbol, str(exc)) from exc
        if incremental:
            require = getattr(self.owner.broker, "require_market_trades", None)
            if require is not None:
                require(self.symbol)
            self.observe_quotes()
        return total

    async def watch(self, kind: str, index: int, deadline: float | None, stream: int | None = None) -> tuple:
        """由行情接收端检查未读状态并登记等待。"""
        ticket = self.state.watch(self.pump.engine, kind, index, deadline, stream)
        return await self.pump.suspend(ticket, self.leg)

    def latest(self) -> PriceData:
        """读取最新帧，下一次有新数据才重新通知账本。"""
        self._require_active()
        if self.pump.virtual and not self._observing:
            self.state.refresh(self.owner.get_market_data([self.symbol]).get(self.symbol))
        data = self.state.latest()
        validate_quote(self.owner, self.symbol, data, "sizing")
        assert data is not None
        return data

    @contextmanager
    def stream(self) -> Iterator[int]:
        """只在迭代期间保留逐帧队列。"""
        stream = self.state.open_stream()
        try:
            self.observe_quotes()
            yield stream
        finally:
            self.state.close_stream(stream)

    def market_trades(self) -> None:
        """按需订阅市场逐笔。"""
        self._require_active()
        subscribe = getattr(self.owner._callback_dispatcher, "market_subscription", None)
        if subscribe is None:
            raise NotImplementedError("该交易接口不提供逐笔市场成交")
        if self.state.open_market():
            try:
                self.owner.broker.require_market_trades(self.symbol)
                subscribe(self.symbol, self._trade)
            except Exception:
                self.state.close_market()
                raise

    def close(self) -> None:
        """解除该执行腿的全部行情订阅。"""
        if self._observing:
            self.owner._callback_dispatcher.unregister_price_callback(self._quote, symbols=[self.symbol])
            self._observing = False
        if self.state.close():
            self.owner._callback_dispatcher.market_subscription(self.symbol, None)


class ExecutionLoop:
    """单账户单循环。注册 Future 和领取完成批次均发生在宿主循环内。"""

    def checkpoint(self, symbol=None):
        """在命令边界检查与本轮绑定的终止条件。"""
        if self.control.termination_checkpoint:
            self.control.termination_checkpoint(symbol)
        elif self.controller:
            self.controller.checkpoint(self.book)

    controller: ExecutionTerminationController | None
    prepared: Any = None
    target: PortfolioTarget

    def get_termination_mode(self):
        """读取本轮有效的终止模式。"""
        if self.controller and (active := self.controller.active(self.book)):
            return active[1]
        return None

    def report_progress(self, phase):
        """仿真不发布实盘进度。"""

    virtual = False

    def __init__(self, book, execution_id=None):
        self.clock = get_default_clock()
        self.book = book
        self.execution_id = execution_id or self.book.execution
        if not self.execution_id:
            raise RuntimeError("当前执行未绑定账户")
        self.strategies: dict[str, Strategy] = {}
        self.feeds: dict[int, Feed] = {}
        self._waiting: dict[int, tuple[int, asyncio.Future[tuple]]] = {}
        self._tasks: dict[asyncio.Task, Any] = {}
        self._event = asyncio.Event()
        self._error: BaseException | None = None
        self._active = True
        self._posting = threading.Lock()
        self._posted = False

    def _wake(self) -> None:
        self._event.set()
        with self._posting:
            self._posted = False

    def signal(self) -> None:
        """SDK 在更新账本后通知宿主，业务等待仅由 Rust 完成。"""
        if not self._active or self._event.is_set():
            return
        if threading.get_ident() == self._thread:
            self._event.set()
        else:
            with self._posting:
                if self._active and not self._posted:
                    self._posted = True
                    self._loop.call_soon_threadsafe(self._wake)

    async def suspend(self, ticket: int, leg: int) -> tuple:
        """把等待编号绑定到本循环的 Future，取消时注销条件。"""
        f = self._loop.create_future()
        self._waiting[ticket] = leg, f
        self.signal()
        try:
            return await f
        finally:
            self._waiting.pop(ticket, None)
            if f.cancelled():
                self.engine.withdraw(self.execution_id, leg, ticket)
                self.signal()

    async def _launch(self, make_feed, logger, cmd: Any) -> None:
        strategy = self.strategies[cmd.symbol]
        feed = make_feed(cmd.symbol, cmd.leg, strategy)
        self.feeds[cmd.leg] = feed
        issue = None
        try:
            if not self.virtual:
                feed.observe_quotes()
            ctx = AlgorithmContext(self, feed, strategy.params, strategy.memory)
            assert strategy.function is not None
            await strategy.function(ctx)
        except asyncio.CancelledError:
            if not self._active:
                raise
            issue = ("COMMON.EXECUTION.CANCELLED", "策略协程已取消", False, None)
        except Exception as exc:
            if isinstance(exc, (MemoryError, ExecutionTerminated)) or getattr(exc, "requires_session_recovery", False):
                raise
            issue = failure(exc)
            logger.exception("策略 {} 执行失败", cmd.symbol)
        finally:
            for leg, future in self._waiting.values():
                if leg == cmd.leg:
                    future.cancel()
            self.feeds.pop(cmd.leg)
            feed.close()
        self.engine.strategy_finished(self.execution_id, cmd.leg, issue)

    def _perform(self, perform, cmd: Any) -> tuple:
        try:
            with account_control_scope(self.control, command=(self.engine, cmd)):
                return perform(cmd)
        finally:
            self.control.risk.signal(self.engine.discard_operation(cmd.ticket, self.control._now_ms()))

    async def _command(self, perform, make_feed, logger, cmd: Any) -> None:
        try:
            if cmd.kind == "launch":
                await self._launch(make_feed, logger, cmd)
                return
            if self.virtual:
                reply = self._perform(perform, cmd)
            else:
                task = asyncio.create_task(asyncio.to_thread(self._perform, perform, cmd))
                try:
                    reply = await asyncio.shield(task)
                except asyncio.CancelledError:
                    await asyncio.gather(task, return_exceptions=True)
                    raise
        except ExecutionTerminated as exc:
            if cmd.kind == "stop" or cmd.kind.startswith("cleanup_") or self.book.execution != self.execution_id:
                raise
            self.engine.stop_engine(self.execution_id, exc.mode == "cancel_pending")
            if cmd.kind == "launch":
                return
            reply = (failure(exc), None, None, [], None)
        except Exception as exc:
            if (
                isinstance(exc, MemoryError)
                or getattr(exc, "requires_session_recovery", False)
                or cmd.kind in {"launch", "plan", "check_orders", "query_orders", "subscribe", "stop"}
            ):
                raise
            reply = (failure(exc), None, None, [], None)
            if reply[0][0] in {"COMMON.ACCOUNT_CONTROL.REPLACE_DEFERRED", "COMMON.EXECUTION.CANCELLED"}:
                logger.info("执行操作 {} {} 未发送，{}", cmd.symbol, cmd.kind, reply[0][1])
            else:
                logger.exception("执行操作 {} {} 失败", cmd.symbol, cmd.kind)
        if self.book.execution != self.execution_id:
            self.checkpoint(cmd.symbol)
        self.engine.respond(self.execution_id, cmd, reply, self.clock.monotonic())

    def _finished(self, task: asyncio.Task) -> None:
        del self._tasks[task]
        if not task.cancelled() and (exc := task.exception()) is not None and self._active:
            self._error = self._error or exc
        self.signal()

    def _deliver(self, notices: list[tuple]) -> None:
        for ticket, status, handle, error, trade in notices:
            holder = self._waiting.get(ticket)
            if holder is None or holder[1].done():
                continue
            _, future = holder
            if error is None:
                future.set_result((status, handle, trade))
            else:
                future.set_exception(ExecutionError(*error))

    async def _wait(self, wake: float | None) -> None:
        if self._event.is_set():
            return
        if wait := getattr(self.clock, "wait_execution", None):
            # 策略在账本挂起时不占用当前时刻。交易接口命令直至 respond 后才算交还。
            suspended = {leg for leg, future in self._waiting.values() if not future.done()}
            pending = tuple(
                cmd.ticket for cmd in self._tasks.values() if cmd.kind != "launch" or cmd.leg not in suspended
            )
            await wait(self._event, wake, pending)
            return
        if self.virtual or wake is None:
            await self._event.wait()
            return
        try:
            async with asyncio.timeout(max(0.0, wake - self.clock.monotonic())):
                await self._event.wait()
        except TimeoutError:
            pass

    def _wake_calls(self):
        self.control.risk.wake()

    def run(self, control, *, perform, make_feed, logger, deadline, allow_resting, parallel=1) -> None:
        """驱动本轮执行引擎，仿真与托管执行分别消费结算事实。"""
        self.control = control
        if self.control is None:
            raise RuntimeError("交易执行必须绑定账户额度会话")
        with account_control_scope(self.control):
            self.engine = _trading.Executor(
                self.book,
                self.control.risk,
                self.execution_id,
                deadline,
                (control.broker_type == "ctp", allow_resting),
                parallel,
                self.target if self.virtual else self.prepared,
                self.control.instance_id,
            )
            try:
                asyncio.run(self._dispatch(perform, make_feed, logger))
            except ExecutionTerminated as exc:
                # 保留撤单证据，释放已退出的策略任务和行情引用。
                traceback.clear_frames(exc.__traceback__)
                if result := self.partial_result():
                    exc.raw_result = result
                raise
            finally:
                self.engine.release_queued()

    def partial_result(self) -> dict[str, object]:
        """只取本轮已报委托，不推算中断时的最终持仓。"""
        symbols = {}
        for order in self.book.execution_orders(self.execution_id):
            row = symbols.setdefault(order.symbol, {"symbol": order.symbol, "orders": []})
            row["orders"].append(order)
        return {"symbol_results": symbols} if symbols else {}

    async def _dispatch(self, perform, make_feed, logger) -> None:
        """消费执行命令和完成通知，直至本轮结束。"""
        self._thread = threading.get_ident()
        self._loop = asyncio.get_running_loop()
        controller = self.controller

        def on_change(interrupted):
            if interrupted and controller:
                controller.cancel_event.set()
            self.signal()

        self.book.on_change = on_change
        self.control.risk.on_change = self.signal
        wake_event = controller.cancel_event if controller else None
        if wake_event is not None:
            wake_event.notify = self.signal
        try:
            while True:
                self._event.clear()
                if self._error is not None:
                    raise self._error
                if self.book.execution != self.execution_id:
                    self.checkpoint()
                    raise RuntimeError("执行账本已切换")
                if (mode := self.get_termination_mode()) is not None:
                    self.engine.stop_engine(self.execution_id, mode == "cancel_pending")
                    self._wake_calls()
                commands, notices, wake, done, ticket = self.engine.advance(
                    self.execution_id, self.clock.monotonic(), int(self.clock.time() * 1000)
                )
                if ticket is not None:
                    self.control.risk.notify_external(ticket)
                self._deliver(notices)
                for cmd in commands:
                    task = self._loop.create_task(self._command(perform, make_feed, logger, cmd))
                    self._tasks[task] = cmd
                    task.add_done_callback(self._finished)
                if done:
                    return
                await self._wait(wake)
        finally:
            with self._posting:
                self._active = False
            self._error = None
            self.book.on_change = None
            self.control.risk.on_change = None
            if wake_event is not None:
                wake_event.notify = None
            if self._tasks:
                if self.book.execution == self.execution_id:
                    self.engine.stop_engine(self.execution_id, False)
                self._wake_calls()
                tasks = list(self._tasks)
                for task in tasks:
                    task.cancel()
                await asyncio.gather(*tasks, return_exceptions=True)


PHASE_ORDER = ("triggered", "snapshot", "planning", "executing", "settling")


class Executor(ExecutionLoop):
    """直接读取账户配置，按本轮选定的算法执行。"""

    controller: ExecutionTerminationController

    def __init__(self, config, book, execution_id, *, kind: ExecutionKind, loop, notify):
        super().__init__(book, execution_id)
        self.controller = ExecutionTerminationController()
        self.prepared = None
        self.kind = kind
        self.phase = "triggered"
        self.changed_at = now_str()
        self._progress_loop = loop
        self._notify = notify
        self.config = config
        self.execution_context = {}

    @property
    def close_all_positions(self):
        """清仓模式由受理的执行类型决定。"""
        return self.kind == ExecutionKind.CLEAR_POSITIONS

    def set_context(self, trigger_source, algorithm=None):
        """同一轮先记录组合计算，再写入最终算法和触发来源。"""
        self.execution_context.update(
            execution_id=self.execution_id,
            account_id=self.config.id,
            trigger_source=trigger_source,
            algorithm=algorithm,
        )

    def order_context(self, symbol):
        """返回委托关联的托管执行信息。"""
        return {**self.execution_context, "symbol": symbol, "algorithm": self.strategies[symbol].name}

    def report_progress(self, phase: str):
        """进度观察失败不改变交易结果。"""
        self._progress_loop.call_soon_threadsafe(self._advance, phase)

    def _advance(self, phase):
        if phase not in PHASE_ORDER or PHASE_ORDER.index(phase) <= PHASE_ORDER.index(self.phase):
            return
        self.phase = phase
        self.changed_at = now_str()
        self._notify()

    def _max_parallel_symbol_workers(self) -> int:
        """返回系统保护与交易接口能力共同允许的最大品种并发数."""
        try:
            broker_limit = get_broker_plugin(self.config.broker_type).max_parallel_symbols
        except KeyError:
            return 1
        system_limit = _system_max_parallel_symbol_workers()
        return system_limit if broker_limit is None else min(system_limit, broker_limit)

    def algorithm_for(self, symbol):
        """优先选用品种算法，未覆盖时使用账户算法。"""
        if self.product_algorithms:
            key = product_key(self.config.broker_type, symbol)
            return self.product_algorithms.get(key, self.algorithm)
        return self.algorithm

    def method(self, symbol):
        """未实际下单的品种也使用本轮选中的算法记录。"""
        return str(self.algorithm_for(symbol)["method"])

    def prepare(self, evidence, market, *, target: PortfolioTarget | None, limits, model, read_assets, resolve):
        """准备本轮资产、执行计划与交易时段。"""
        from axile.executor import planning

        self.controller.checkpoint(self.book)
        # 历史账户允许空配置，未单独覆盖的品种沿用原默认算法。
        self.algorithm = evidence["algorithm"] or {"method": "SINGLE-MAKER"}
        self.product_algorithms = evidence.get("product_algorithms", {})
        self.gm_session = evidence.get("gm_session")
        previous = {}
        if self.close_all_positions:
            self.snapshot = read_assets()
            current, previous = _trading.clear_targets(
                self.book,
                model in (OrderParamModel.OFFSET, OrderParamModel.POSITION_SIDE),
            )
            target = PortfolioTarget(targets=current)
        if target is None:
            raise ValueError("账户尚未设置目标")
        self.target, self.trade_rules, self.forbidden_symbols, self.risk_symbols, self.last_target = resolve(
            target,
            self.config,
            *limits,
            previous,
        )
        if not self.close_all_positions:
            self.snapshot = read_assets(
                require_positions=bool(evidence.get("require_portfolio_positions")),
                quantity=self.target.mode == "quantity",
            )
        return planning.prepare_sessions(self, market)

    def run_prepared(self, closed, require_positions, *, control, perform, make_feed, logger):
        """只在交易时段内启动算法。"""
        self.controller.checkpoint(self.book)
        self.report_progress("planning")
        if not closed:
            self.book.initial_execution(self.execution_id, require_positions)
            self.run(
                control,
                perform=perform,
                make_feed=make_feed,
                logger=logger,
                deadline=self.controller.deadline,
                parallel=self._max_parallel_symbol_workers(),
                allow_resting=True,
            )
            self.report_progress("settling")


def _available_cpu_count() -> int:
    """返回当前进程可用的 CPU 数，并兼容不支持 affinity 的平台."""
    try:
        affinity = os.sched_getaffinity(0)
    except (AttributeError, OSError):
        affinity = None
    if affinity:
        return len(affinity)
    return max(1, os.cpu_count() or 1)


def _system_max_parallel_symbol_workers() -> int:
    """根据执行环境推导单次调度的 symbol worker 保护上限."""
    return min(32, max(8, _available_cpu_count() * 4))
