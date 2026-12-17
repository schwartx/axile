"""将交易输入交给账本，运行策略并组装报告。"""

from __future__ import annotations

import asyncio
import traceback

from axile.executor.execution_pump import ExecutionPump
from axile.executor.models.execution_result import AlgorithmResult, ExecutionStatus, TargetSizingDecision
from axile.executor.planning import algorithm_name
from axile.executor.quota import Quota, account_control_scope
from axile.executor.termination import ExecutionTerminated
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


def execute_plan(owner, standard_input: StandardInput, *, snapshot=None, clock=None, virtual=False) -> StandardOutput:
    """采集输入与投影结果，交易推进和结算由常驻账本负责。"""
    controller = owner._termination or owner._start_execution(standard_input)
    owner.handle_termination_checkpoint()
    owner.report_progress("planning")
    if snapshot is None:
        snapshot = owner.initial_account_assets(standard_input)
    else:
        owner.ledger.initial_execution(owner.account_execution_id, standard_input.require_portfolio_positions)
    pump = ExecutionPump(owner, standard_input, clock=clock, virtual=virtual)
    pump.snapshot = snapshot
    context = owner.execution_context
    rows, status, error, reason, (_, unavailable, message) = drive(
        pump,
        deadline=controller.deadline,
        parallel=owner._max_parallel_symbol_workers(),
        persist=bool(context.get("execution_id") and context.get("account_id") is not None),
    )
    owner.report_progress("settling")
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
        execution_time=controller.elapsed_seconds(),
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
