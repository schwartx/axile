"""渠道资产快照的来源与可平量。"""

from __future__ import annotations

from axile.executor.models.cash_flow import ChannelCashFlow, IncomeEntry
from axile.executor.quota import dispatch
from axile.server._native._trading import DEGRADED_SOURCES

DEGRADED_SNAPSHOT_SOURCES = frozenset(DEGRADED_SOURCES)


def is_degraded_snapshot_source(source: object) -> bool:
    """识别明确降级来源；渠道自定义来源仍可提供资产与持仓事实。"""
    return isinstance(source, str) and source in DEGRADED_SNAPSHOT_SOURCES


def closeable_volume(volume: float, frozen: float) -> float:
    """扣除已冻结的平仓量。"""
    return max(0.0, volume - frozen)


def get_account_assets(runtime, *, positions="broker"):
    """通过已注册的渠道读取资产。"""
    # 受理早于登录。连接核对不能提前认领执行的持仓基准。
    current = runtime.executor
    context = current.execution_context if current else {}
    if (
        runtime.channel_type == "ctp"
        and positions == "broker"
        and context.get("trigger_source") in {"portfolio_calculation", "empty_positions"}
    ):
        return initial_assets(runtime)
    return runtime.plugin.read_assets(
        runtime,
        positions=positions,
        execution=context.get("execution_id"),
        deadline=current.controller.deadline if context else None,
    )


def get_account_cash_flows(runtime) -> list[ChannelCashFlow]:
    """查询渠道可提供的已发生出入金；未支持的渠道明确拒绝。"""
    if runtime.channel_type == "ctp":
        return dispatch(runtime, "ReqQryTransferSerial", runtime.broker.get_account_cash_flows)
    if runtime.plugin.read_income is not None:
        return runtime.plugin.read_income(runtime)
    raise NotImplementedError("该渠道暂不支持出入金流水查询")


def get_income_statement(runtime, day: str) -> list[IncomeEntry]:
    """查询上海自然日内的全部记账流水，不提交交易。"""
    if runtime.plugin.read_income is not None:
        return runtime.plugin.read_income(runtime, day)
    raise NotImplementedError("该渠道暂不支持损益流水查询")


def initial_assets(runtime, *, require_positions=False, quantity=False):
    """按渠道读取本轮起始资产，复用已有校准结果。"""
    if runtime.channel_type == "ctp":
        from axile.executor.ctp import settlement

        return settlement.initial_account_assets(runtime, require_positions=require_positions, quantity=quantity)
    return load_assets(runtime, require_positions=require_positions, quantity=quantity)


def load_assets(runtime, *, require_positions=False, quantity=False):
    """优先读取本轮账本，缺少初始持仓时才向柜台查询。"""
    expected = runtime.executor.execution_id
    execution = runtime.ledger.initial_execution(expected, require_positions)
    if execution is not None:
        if runtime.channel_type == "ctp":
            from axile.executor.ctp import settlement

            return settlement.read_execution_assets(runtime, execution)
        return runtime.ledger.read_assets(None, execution=execution)
    if runtime.channel_type == "ctp":
        from axile.executor.ctp import settlement

        return settlement.load_initial_assets(runtime, expected)
    if runtime.channel_type == "tq" and quantity:
        from axile.executor.tq import fills

        return fills._get_account_assets(runtime, execution=expected, valuation_cache_only=True)
    return get_account_assets(runtime)
