"""将交易输入交给账本，运行策略并组装报告。"""

from __future__ import annotations

from uuid import uuid4

from axile.executor.execution_pump import ExecutionPump
from axile.executor.feishu_notifications import notify_execution
from axile.executor.termination import ExecutionTerminated, ExecutionTerminationController
from axile.server._native._trading import StandardInput, StandardOutput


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
    controller = owner.controller
    standalone = controller is None
    context = owner.execution_context
    try:
        if not isinstance(standard_input, StandardInput):
            raise TypeError("standard_input 必须是 StandardInput")
        standard_input = owner._normalize_standard_input(standard_input)
        owner._ensure_connection()
        # 登录完成后开始计时，合约准备计入交易时限。
        if controller is None:
            controller = ExecutionTerminationController()
            owner.controller = controller
        controller.start(standard_input.execution_timeout)
        if not context:
            owner.execution_context = {"execution_id": owner.ledger.execution or uuid4().hex}
        owner._prepare_instrument_catalog(standard_input)
        standard_input = owner._normalize_connected_standard_input(standard_input)
        snapshot = None
        if freeze is not None:
            snapshot = owner.initial_account_assets(standard_input)
            freeze(standard_input, snapshot)
        if not owner._check_trading_time():
            owner.logger.info("非交易时段")
            output = owner.ledger.closed_output(standard_input, owner.channel_type, controller.elapsed_seconds())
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
            pump = ExecutionPump(owner, standard_input, snapshot=snapshot, clock=clock, virtual=virtual)
            output = pump.run(
                deadline=controller.deadline,
                parallel=owner._max_parallel_symbol_workers(),
                persist=bool(context.get("execution_id") and context.get("account_id") is not None),
            )
            owner.report_progress("settling")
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
        owner.execution_context = context
        if standalone:
            owner.ledger.end_execution()
            owner.controller = None
            if cleanup:
                owner._cleanup()
