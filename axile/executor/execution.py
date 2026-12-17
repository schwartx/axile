"""将交易输入交给账本，运行策略并组装报告。"""

from __future__ import annotations

import asyncio
import traceback
from uuid import uuid4

from axile.executor.algorithms.utils import clock_now
from axile.executor.execution_pump import ExecutionPump
from axile.executor.feishu_notifications import notify_execution
from axile.executor.models.execution_result import AlgorithmResult, ExecutionStatus, TargetSizingDecision
from axile.executor.planning import algorithm_name
from axile.executor.quota import Quota, account_control_scope
from axile.executor.session_closed import COMMON_SESSION_CLOSED, SESSION_CLOSED_MESSAGE
from axile.executor.termination import ExecutionTerminated, ExecutionTerminationController
from axile.server._native._trading import AccountAssets, PriceData, ReportRow, StandardInput, StandardOutput


def drive(pump, *, deadline, persist, parallel=1):
    """同一账本驱动实盘和虚拟交易所，每轮只绑定一次控制会话。"""
    owner = pump.owner
    run = pump.run
    if not run:
        raise RuntimeError("当前执行未绑定账户")
    control = owner.get_control_session() or Quota.standalone(owner, run, pump.clock)
    with account_control_scope(owner, control):
        owner.ledger.start_engine(
            run,
            deadline,
            (getattr(owner, "orders_prechecked", False), persist),
            parallel,
            pump.request,
            control.instance_id,
        )
        try:
            return asyncio.run(pump.drive())
        except ExecutionTerminated as exc:
            # 终止信号要带回撤单证据，已退出的 Runner 栈帧不再持有策略任务和行情。
            traceback.clear_frames(exc.__traceback__)
            raise


def execute(
    owner,
    standard_input: StandardInput,
    *,
    cleanup=True,
    freeze=None,
    clock=None,
    virtual=False,
) -> StandardOutput:
    """执行一轮交易。账户进程已绑定控制器，独立调用自行管理账本和连接。"""
    controller = owner._termination
    standalone = controller is None
    try:
        if not isinstance(standard_input, StandardInput):
            raise TypeError("standard_input 必须是 StandardInput")
        standard_input = owner._normalize_standard_input(standard_input)
        owner._ensure_connection()
        # 登录完成后开始计时，合约准备计入交易时限。
        if controller is None:
            controller = ExecutionTerminationController()
            owner.set_termination_controller(controller)
        owner.start_time = clock_now()
        controller.start(standard_input.execution_timeout)
        if not owner.execution_context:
            owner._local_execution_id = owner.ledger.execution or uuid4().hex
        owner._prepare_instrument_catalog(standard_input)
        standard_input = owner._normalize_connected_standard_input(standard_input)
        snapshot = None
        if freeze is not None:
            snapshot = owner.initial_account_assets(standard_input)
            freeze(standard_input, snapshot)
        if not owner._check_trading_time():
            owner.logger.info("非交易时段")
            output = _closed_result(owner, standard_input)
        else:
            if not standard_input.account_config:
                raise ValueError("账户配置不能为空")
            owner.logger.info("输入参数验证通过 - 目标持仓: {}", standard_input.curr_target)
            owner.handle_termination_checkpoint()
            owner.report_progress("planning")
            if snapshot is None:
                snapshot = owner.initial_account_assets(standard_input)
            else:
                owner.ledger.initial_execution(owner.account_execution_id, standard_input.require_portfolio_positions)
            pump = ExecutionPump(owner, standard_input, clock=clock, virtual=virtual)
            pump.snapshot = snapshot
            context = owner.execution_context
            report = drive(
                pump,
                deadline=controller.deadline,
                parallel=owner._max_parallel_symbol_workers(),
                persist=bool(context.get("execution_id") and context.get("account_id") is not None),
            )
            owner.report_progress("settling")
            output = _output(pump, report, controller.elapsed_seconds())
        if standalone:
            return notify_execution(owner, output)
        return output
    except ExecutionTerminated:
        owner.logger.info("执行在检查点终止")
        raise
    except Exception as exc:
        owner.logger.error(f"执行失败: {exc}")
        raise
    finally:
        owner._release_execution()
        if standalone:
            owner.ledger.end_execution()
            owner.set_termination_controller(None)
            if cleanup:
                owner._cleanup()


def _closed_result(owner, standard_input: StandardInput) -> StandardOutput:
    """创建休市跳过输出；有待核对的委托或仓位时返回受阻。"""
    assert owner._termination is not None
    empty_assets = AccountAssets.unavailable()
    reason_code, error, retained, status = owner.ledger.closed_session(standard_input)
    symbol_results = {
        symbol: AlgorithmResult(
            symbol=symbol,
            status=ExecutionStatus.BLOCKED,
            error="非交易时段，仍有未决委托",
            reason_code=COMMON_SESSION_CLOSED,
            orders=orders,
        )
        for symbol, orders in retained.items()
    }

    return StandardOutput(
        account_assets=empty_assets,
        memory={"message": SESSION_CLOSED_MESSAGE},
        symbol_results=symbol_results,
        outcome_reason=error or SESSION_CLOSED_MESSAGE,
        status=ExecutionStatus(status),
        error=error,
        reason_code=reason_code,
        execution_time=owner._termination.elapsed_seconds(),
        channel_type=owner.channel_type,
        inputs=standard_input,
    )


def _output(pump, report, elapsed):
    rows, status, error, reason, (_, unavailable, message) = report
    standard_input = pump.request
    if unavailable:
        pump.snapshot = AccountAssets.unavailable()
    results = {}
    for row in rows:
        symbol = row.symbol
        algorithm = "POSITION-CONFIRMATION" if row.confirmation else algorithm_name(standard_input, symbol)
        result = project(
            pump,
            row,
            algorithm,
            pump.sizing.get(symbol),
            pump.snapshot,
            planning_quote=pump.planning_quotes.get(symbol),
        )
        results[symbol] = result
    memory = {"message": message} if message else {}
    return StandardOutput(
        account_assets=pump.snapshot,
        memory=memory,
        symbol_results=results,
        status=ExecutionStatus(status),
        error=error,
        reason_code=reason,
        execution_time=elapsed,
        channel_type=pump.owner.channel_type,
        inputs=standard_input,
        frozen_quotes=pump.reference_quotes,
    )


def project(
    pump,
    row: ReportRow,
    algorithm: str,
    sizing: TargetSizingDecision | None,
    assets: AccountAssets | None,
    *,
    planning_quote: PriceData | None = None,
) -> AlgorithmResult:
    """为账本报告补入策略持有的 Python 对象。"""
    strategy = pump.strategies.get(row.symbol)
    tick = strategy.initial if strategy else planning_quote
    return row.project(algorithm, sizing, assets, tick, pump.memory.get(row.symbol, {}))
