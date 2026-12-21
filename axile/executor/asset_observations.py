"""交易接口资产快照的来源与可平量。"""

from __future__ import annotations

from axile.executor.ctp import dispatch as ctp_dispatch
from axile.executor.models.cash_flow import BrokerCashFlow, IncomeEntry
from axile.server._native._trading import DEGRADED_SOURCES

DEGRADED_SNAPSHOT_SOURCES = frozenset(DEGRADED_SOURCES)


def is_degraded_snapshot_source(source: object) -> bool:
    """识别明确降级来源；交易接口自定义来源仍可提供资产与持仓事实。"""
    return isinstance(source, str) and source in DEGRADED_SNAPSHOT_SOURCES


def closeable_volume(volume: float, frozen: float) -> float:
    """扣除已冻结的平仓量。"""
    return max(0.0, volume - frozen)


def get_account_assets(runtime, *, positions="broker", execution=None):
    """普通查询不借用执行身份，执行入口显式传入本轮参数。"""
    if positions == "broker" and runtime.broker_type in ("gm", "tq") and runtime.ledger.execution is not None:
        return runtime.ledger.read_assets(None, execution=execution)
    return runtime.plugin.read_assets(runtime, positions=positions, execution=execution)


def get_account_cash_flows(runtime) -> list[BrokerCashFlow]:
    """查询交易接口可提供的已发生出入金；未支持的交易接口明确拒绝。"""
    if runtime.broker_type == "ctp":
        return ctp_dispatch(runtime, "ReqQryTransferSerial", runtime.broker.get_account_cash_flows)
    if runtime.plugin.read_income is not None:
        return runtime.plugin.read_income(runtime)
    raise NotImplementedError("该交易接口暂不支持出入金流水查询")


def get_income_statement(runtime, day: str) -> list[IncomeEntry]:
    """查询上海自然日内的全部记账流水，不提交交易。"""
    if runtime.plugin.read_income is not None:
        return runtime.plugin.read_income(runtime, day)
    raise NotImplementedError("该交易接口暂不支持损益流水查询")


def initial_assets(runtime, expected, *, require_positions=False, quantity=False):
    """本轮已校准的持仓直接复用。只有第一次读取可以建立基准。"""
    if runtime.broker_type == "ctp":
        from axile.executor.ctp import settlement

        return settlement.initial_assets(runtime, expected, require_positions)

    ledger = runtime.ledger
    execution = ledger.initial_execution(expected, require_positions)
    if execution is not None:
        return ledger.read_assets(None, execution=execution)
    if runtime.broker_type == "tq" and quantity:
        from axile.executor.tq import fills

        return fills.get_account_assets(runtime, execution=expected, valuation_cache_only=True)
    return get_account_assets(runtime, execution=expected)
