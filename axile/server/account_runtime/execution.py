"""每账户只允许一笔在途执行。RPC 生命周期不控制交易。"""

from __future__ import annotations

import asyncio
from functools import partial
from typing import Any

from loguru import logger

from axile.channels.schedule_clock import SCHEDULER_TIMEZONE
from axile.common.china_stock import stock_phase
from axile.common.market_calendar import CalendarDecisionStatus
from axile.common.serialization import to_payload
from axile.domain.execution import ExecutionKind, ExecutionTerminateMode
from axile.domain.execution import ExecutionTaskStatus as Status
from axile.executor import asset_observations, catalog_execution, planning
from axile.executor.algorithms.exceptions import execution_error_message
from axile.executor.algorithms.utils.clock import clock_now
from axile.executor.commands import perform
from axile.executor.execution_pump import Executor, Feed, execution_result
from axile.executor.feishu_notifications import notification_fields
from axile.executor.instrument_catalog import CatalogError
from axile.executor.request import execution_timeout
from axile.executor.session_closed import COMMON_SESSION_CLOSED, SESSION_CLOSED_MESSAGE
from axile.executor.termination import ExecutionTerminated
from axile.server._native import _core, _trading
from axile.server.account_runtime import account_pb2 as pb
from axile.server.account_runtime import connection
from axile.server.account_runtime.runtime import AccountRuntime
from axile.server.account_runtime.schedule import market_session
from axile.server.account_runtime.transport import Busy
from axile.server.channel_capabilities import missing_packages
from axile.server.connection_state import AccountConnectionUnavailable
from axile.server.core import db
from axile.server.core.log_config import execution_log_context
from axile.server.db.models import now_str
from axile.server.db.models.base import new_execution_id
from axile.server.error_details import exception_details
from axile.server.execution import receipts, records, supplements
from axile.server.execution.inputs import clear_algorithm
from axile.server.execution.notification_data import load_notification_snapshot
from axile.server.native_store import native_call, native_operation
from axile.server.target_weight_snapshots import append_target_weight_snapshot


class CancelledBeforeStart(Exception):
    """准备期间被取消或失去补发需求。"""


async def _save_acceptance(runtime, request, execution_id, kind, market):
    clear = kind == ExecutionKind.CLEAR_POSITIONS
    step = None if clear else request.supplement_step_id or None
    account = runtime.config
    now = now_str()
    data = {
        "account_id": runtime.account_id,
        "instance_id": runtime.state.binding.instance_id,
        "execution_id": execution_id,
        "command_id": request.command_id,
        "kind": kind,
        "created_at": now,
        "channel": account.trade_channel,
        "trigger_source": "empty_positions" if clear else request.trigger_source,
        "supplement_step_id": step,
    }
    if step:
        data.update(supplements.calendar_context(account, market))
    if clear:
        data["algorithm"] = str(clear_algorithm(account).get("method", "SINGLE-MAKER"))
    else:
        from axile.server.execution.rebalance import admission_algorithm

        data["algorithm"] = admission_algorithm(account)
    accepted = await native_operation("execution_accepted", data)
    if accepted and clear:
        # 停调度和受理已在同一事务提交，不再发第二次配置写入。
        account.updated_at = now
        runtime.schedule.stop()
    return accepted


async def accept(runtime: AccountRuntime, request: pb.ExecuteRequest, *, market=None):
    """只受理空闲账户；重复请求查原凭据，不产生下一笔交易。"""
    if request.kind not in (pb.ExecuteRequest.REBALANCE, pb.ExecuteRequest.CLEAR_POSITIONS) or not request.command_id:
        raise ValueError("缺少执行类型或请求标识")
    kind = ExecutionKind(pb.ExecuteRequest.Kind.Name(request.kind).lower())
    if kind == ExecutionKind.CLEAR_POSITIONS and (request.supplement_step_id or request.trigger_source != "manual"):
        raise ValueError("清仓只允许手动发起")
    occupied = runtime.task is not None
    if not occupied and (
        runtime.closing or runtime.retired or runtime.terminating or runtime.config_task or runtime.slot.locked()
    ):
        raise Busy("账户正在执行操作")
    # 首次 await 前占位；忙时只查原请求回执，绝不等空闲后补跑。
    owner = asyncio.current_task()
    if not occupied:
        runtime.task = owner
    try:
        previous = await receipts.receipt(request.command_id, runtime.account_id)
        if previous:
            if previous.account_id != runtime.account_id or previous.kind != kind:
                raise ValueError("执行身份冲突")
            return pb.ExecutionAccepted(execution_id=previous.execution_id)
        if occupied:
            raise Busy("账户已有执行")
        await runtime.current()
        if market is None:
            market = market_session(runtime.config, clear=kind == ExecutionKind.CLEAR_POSITIONS)
        key = new_execution_id()
        try:
            if not await _save_acceptance(runtime, request, key, kind, market):
                raise Busy("账户已有未收尾执行")
        except _core.NativeError as exc:
            if exc.args[0] == "SCHEDULE_STOPPED":
                runtime.schedule.stop()
            if exc.args[0] in ("SUPPLEMENT_NOT_RUNNABLE", "SCHEDULE_STOPPED"):
                raise Busy("调度请求已失效") from exc
            raise
        runtime.executor = Executor(
            runtime.config,
            runtime.ledger,
            key,
            kind=kind,
            loop=runtime.state.loop,
            notify=partial(runtime.state.notify, pb.WatchRequest.EXECUTION),
        )
        runtime.catalog.last_execution = runtime.executor.changed_at
        runtime.state.execution_changed()
        runtime.task = asyncio.create_task(_run(runtime, request, key, market))
        return pb.ExecutionAccepted(execution_id=key)
    finally:
        if not occupied and runtime.task is owner:
            runtime.task = None


async def begin(runtime, execution_id, market, *, algorithm=None):
    """组合准备期间仍可取消。实际交易前核验当前实例和补发步骤。"""
    if runtime.executor is None or runtime.executor.execution_id != execution_id or not runtime.ready:
        raise AccountConnectionUnavailable("账户未就绪")
    context = supplements.calendar_context(runtime.config, market)
    if not await native_operation(
        "execution_started",
        {
            "execution_id": execution_id,
            "account_id": runtime.account_id,
            "instance_id": runtime.state.binding.instance_id,
            "algorithm": algorithm,
            "started_at": now_str(),
            **context,
        },
    ):
        raise CancelledBeforeStart


async def _record_failure(runtime, key, facts, action, exc):
    from axile.server.execution.rebalance import PortfolioCalculationError

    try:
        row = await receipts.receipt(key)
        if row and row.status not in (Status.RUNNING, Status.TERMINATING):
            return
        original = (
            exc.__cause__
            if isinstance(exc, PortfolioCalculationError) and isinstance(exc.__cause__, Exception)
            else exc
        )
        msg = execution_error_message(exc, action + "执行") if facts is not None else str(exc)
        logger.opt(exception=exc).error("账户 {} 执行 {} 失败 {}", runtime.account_id, key, msg)
        await records.finish(
            runtime.account_id,
            key,
            exception_details(original),
            error=msg,
            raw_input=facts,
        )
    except Exception:
        runtime.retire()
        logger.exception("执行事务未能收尾 execution_id={}", key)


async def _finish_closed(runtime, key, clear):
    """休市不连接柜台，已有未决委托或持仓仍按阻断收尾。"""
    account = runtime.config
    ledger = runtime.ledger
    code, issue = COMMON_SESSION_CLOSED, None
    if ledger.has_outstanding_orders:
        code, issue = "COMMON.ORDER.TERMINAL_UNCONFIRMED", "非交易时段，仍有未决委托"
    elif ledger.unsettled():
        code, issue = "COMMON.POSITION.UNCONFIRMED", "非交易时段，仍有成交后的持仓待核对"
    result = {
        "execution_kind": (ExecutionKind.CLEAR_POSITIONS if clear else ExecutionKind.REBALANCE).value,
        "channel_type": account.trade_channel,
        "status": "BLOCKED" if issue else "NOOP",
        "success": issue is None,
        "reason_code": code,
        "outcome_reason": issue or SESSION_CLOSED_MESSAGE,
        "symbol_results": {},
    }
    await records.finish(runtime.account_id, key, result, error=issue)


def bind_execution(runtime, account, execution_id, *, trigger_source, algorithm=None):
    """首次访问柜台时绑定本轮交易。组合计算后复核连接，只补齐实际下单信息。"""
    with runtime.resource_lock:
        connection.require_ready(runtime, account)
        current = runtime.executor
        if current is None or current.execution_id != execution_id:
            raise RuntimeError("本轮执行已失效")
        guard = runtime.risk.primary
        if guard is None:
            runtime.ledger.prepare_execution(execution_id)
        elif guard.execution_id != execution_id or not current.execution_context:
            raise RuntimeError("上一额度会话尚未提交")
        current.set_context(trigger_source, algorithm)
        if guard is None:
            runtime.risk.open(
                account, execution_id, checkpoint=lambda _symbol: current.controller.checkpoint(runtime.ledger)
            )
        return current


def _end_execution(runtime):
    """释放当轮执行，迟到回报仍由连接绑定的账本处理。"""
    with runtime.resource_lock:
        if runtime.executor.execution_context:
            try:
                runtime.risk.finish()
            finally:
                runtime.ledger.end_execution()


async def _run(runtime, request, key, market):
    from axile.server.execution import rebalance

    facts = None
    evidence: dict[str, Any] = {}
    snapshot = None
    clear = request.kind == pb.ExecuteRequest.CLEAR_POSITIONS
    action = "清仓" if clear else "调仓"
    try:
        account = runtime.config
        now = clock_now(tz=SCHEDULER_TIMEZONE)
        if market.status == CalendarDecisionStatus.UNAVAILABLE:
            raise ValueError("交易日历不可用，无法确认交易时段")
        if not market.allows(now):
            await _finish_closed(runtime, key, clear)
            return
        gm_session = None
        if market.channel == "gm" and not clear:
            gm_session = {"phase": stock_phase(now), "trading_day": market.day.isoformat()}
        await asyncio.wait_for(runtime.risk.stream.wait_ready(), 10)
        await runtime.connect()
        async with runtime.slot:
            account = await runtime.current()
            if not runtime.ready:
                raise AccountConnectionUnavailable("执行前必须完成账户核对")
            row = await receipts.receipt(key)
            if row is None:
                raise RuntimeError("找不到已受理的执行")
            if row.status != Status.RUNNING or row.started_at is not None:
                return
            log_context = execution_log_context(
                account_id=runtime.account_id,
                account_name=account.name,
                channel=account.trade_channel,
                execution_id=key,
            )
            termination = None
            with logger.contextualize(**log_context):
                try:
                    controller = runtime.executor.controller
                    controller.start(execution_timeout(account, clear))
                    controller.checkpoint(runtime.ledger)
                    logger.info("{}开始", action)
                    if missing_packages(account.trade_channel):
                        raise ValueError(f"请先安装 {str(account.trade_channel).upper()} 对应的依赖")
                    if clear:
                        evidence["algorithm"] = clear_algorithm(account)
                        target = None
                        if account.execution_notification_code:
                            evidence["server_notification"] = True
                    else:
                        target, snapshot, raw = await rebalance.calculate_target(runtime, account, key)
                        evidence = await rebalance.prepare_rebalance(account, raw, key, target.mode)
                        if gm_session is not None:
                            evidence["gm_session"] = gm_session
                        if snapshot:
                            evidence["require_portfolio_positions"] = True
                    facts = evidence
                    notification = await load_notification_snapshot(account, evidence.get("last_target"))
                    label = "按品种" if evidence.get("product_algorithms") else evidence["algorithm"]["method"]
                    controller.checkpoint(runtime.ledger)
                    await begin(runtime, key, market, algorithm=label)
                    if snapshot:
                        await append_target_weight_snapshot(**snapshot)
                    staged = await native_call(execute, runtime, row, evidence, notification, label, market, target)
                except ExecutionTerminated as exc:
                    termination = exc
                finally:
                    await native_call(_end_execution, runtime)

                if termination is not None:
                    current = await receipts.receipt(key) or row
                    if current.status != Status.TERMINATED:
                        await records.finish_termination(current, termination, account=account)
                    return
                record = await records.finish_staged(row, staged)
                logger.info("{}完成 record_id={} success={}", action, record["record_id"], record["is_success"])
    except CancelledBeforeStart:
        return
    except Exception as exc:
        if facts is not None:
            facts = records.input_facts(account, facts, target, {}, clear=clear)
        await _record_failure(runtime, key, facts, action, exc)
    finally:
        runtime.executor = None
        runtime.task = None
        runtime.state.execution_changed()


async def terminate(runtime: AccountRuntime, request):
    """先提交终止请求再触发同步交易线程。"""
    mode = ExecutionTerminateMode(pb.TerminateRequest.Mode.Name(request.mode).lower())
    reason = request.reason if request.HasField("reason") else None
    cancelled = False
    primary = None
    if runtime.terminating:
        raise Busy("正在终止账户执行")
    runtime.terminating = asyncio.current_task()
    try:
        # 只等待已占位的受理写入，不等待交易任务结束。
        if runtime.task and runtime.executor is None:
            await asyncio.gather(asyncio.shield(runtime.task), return_exceptions=True)
        if request.HasField("execution_id"):
            row = await receipts.receipt(request.execution_id, runtime.account_id)
            if not row or row.account_id != runtime.account_id:
                raise LookupError("账户没有此执行")
            selected = [row]
        else:
            cancelled = await supplements.cancel_groups(runtime.account_id, reason or "terminated")
            selected = await receipts.open_receipts(runtime.account_id)
        for row in selected:
            state = await records.cancel_receipt(row, reason, mode)
            if state.status == Status.TERMINATING or (state.status == Status.TERMINATED and state.terminate_mode):
                _interrupt(runtime, state)
            primary = primary or state
    finally:
        runtime.terminating = None
        runtime.state.maintenance.set()
        if runtime.schedule.pending:
            runtime.schedule.refresh = True
            runtime.schedule.changed.set()
    runtime.state.notify(pb.WatchRequest.EXECUTION)
    return pb.Termination(
        execution_id=primary.execution_id if primary else None,
        status=primary.status.value if primary else None,
        supplements_cancelled=cancelled,
    )


def _interrupt(runtime: AccountRuntime, row):
    current = runtime.executor
    if current is None or current.execution_id != row.execution_id:
        return
    controller = current.controller
    controller.reason = row.cancel_reason
    controller.mode = row.terminate_mode.value
    controller.cancel_event.set()


def execute(runtime, row, evidence, notification, label, market, target):
    """只执行已受理的账户决策，不调用组合脚本或重新选择算法。"""
    account = runtime.config
    execution_id = row.execution_id
    pump = runtime.executor
    if pump is None or pump.execution_id != execution_id or row.kind != pump.kind:
        raise RuntimeError("执行与已受理命令不匹配")
    bind_execution(runtime, account, execution_id, trigger_source=row.trigger_source, algorithm=label)
    pump.report_progress("snapshot")
    reason = "failed"
    token = catalog_execution.catalog_frozen.set(False)
    try:
        closed = pump.prepare(
            evidence,
            market,
            target=target,
            limits=runtime.risk.symbols(account, pump.close_all_positions),
            model=planning.order_param_model(runtime),
            read_assets=partial(asset_observations.initial_assets, runtime, execution_id),
            resolve=partial(catalog_execution.resolve_plan_symbols, runtime, execution=execution_id),
        )
        pump.controller.checkpoint(pump.book)
        symbols = (
            tuple(p.symbol for p in pump.snapshot.positions) if pump.close_all_positions else tuple(pump.target.targets)
        )
        runtime.replay_recorder.begin_execution(execution_id, symbols)
        facts = records.input_facts(account, evidence, pump.target, pump.last_target, clear=pump.close_all_positions)
        if skipped := pump.prepared.closed_symbols:
            facts["portfolio_closed_symbols"] = skipped
        facts.update(
            trade_rules=pump.trade_rules, forbidden_symbols=pump.forbidden_symbols, risk_symbols=pump.risk_symbols
        )
        records.freeze_input(row, facts, to_payload(pump.snapshot, mode="json"))
        staged = _run_engine(runtime, pump, facts, row, notification, closed)
        reason = staged["status"]
        return staged
    except ExecutionTerminated as exc:
        reason = "terminated"
        if exc.raw_result is not None:
            records.stage_termination(row, exc.raw_result)
        raise
    except (TimeoutError, CatalogError):
        pump.controller.checkpoint(pump.book)
        raise
    finally:
        catalog_execution.catalog_frozen.reset(token)
        runtime.replay_recorder.end_execution(execution_id, {"ending_reason": reason})


def _run_engine(runtime, pump, facts, row, notification, closed):
    """只在账户受理并冻结输入后进入，交易线程返回暂存回执。"""
    pump.controller.checkpoint(pump.book)
    pump.run_prepared(
        closed,
        bool(facts.get("require_portfolio_positions")),
        control=runtime.risk.primary,
        perform=partial(perform, pump, runtime),
        make_feed=partial(Feed, pump, runtime),
        logger=runtime.logger,
    )
    created_at = now_str()
    elapsed = pump.controller.elapsed_seconds()
    if closed:
        result = _trading.closed_result(pump.book)
    else:
        result = execution_result(pump.engine, row.execution_id, pump.strategies, pump.snapshot, pump.method)
        for symbol, quote in pump.reference_quotes.items():
            tick = result["symbol_results"].get(symbol, {}).get("first_tick")
            if quote.reference_price and not (tick is not None and tick.book_valid):
                result.setdefault("replay_reference_quotes", {})[symbol] = {
                    "price": quote.reference_price,
                    "timestamp": quote.timestamp,
                }
    result.update(execution_kind=row.kind.value, channel_type=runtime.channel_type, execution_time=elapsed)
    fields = None
    if facts.get("server_notification"):
        fields = notification_fields(
            facts,
            notification,
            result["account_assets"],
            logger=runtime.logger,
            account_mark=runtime.broker.account_mark,
        )
    staged = _trading.stage_execution(
        {
            "database": str(db.database_path()),
            "account_id": row.account_id,
            "execution_id": row.execution_id,
            "created_at": created_at,
            "raw_result": result,
        }
    )
    staged["notification"] = fields
    return staged
