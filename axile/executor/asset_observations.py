"""渠道资产快照的来源与可平量。"""

from __future__ import annotations

from axile.executor.algorithms.utils.clock import clock_now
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


def get_account_assets(runtime, *, positions="broker", execution=None, deadline=None):
    """普通查询不借用执行身份，执行入口显式传入本轮参数。"""
    if positions == "broker" and runtime.channel_type in ("gm", "tq") and runtime.ledger.execution is not None:
        return runtime.ledger.read_assets(None, execution=execution)
    return runtime.plugin.read_assets(runtime, positions=positions, execution=execution, deadline=deadline)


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


def initial_assets(runtime, expected, *, deadline=None, require_positions=False, quantity=False):
    """本轮已校准的持仓直接复用。只有第一次读取可以建立基准。"""
    ledger = runtime.ledger
    if runtime.channel_type == "ctp":
        from axile.executor.ctp import settlement
        from axile.executor.ctp.errors import CtpRequestError
        from axile.executor.order_cancellation import cancel_all_orders

        runtime.broker._require_session_ready()
        try:
            execution = ledger.initial_execution(expected, require_positions)
        except RuntimeError as exc:
            if require_positions:
                raise CtpRequestError(str(exc)) from exc
            raise
        if execution is not None:
            return settlement.read_execution_assets(runtime, execution)
        if settlement.idle_position_version(runtime, reconciling=True) is None:
            cancel_all_orders(runtime)
            if settlement.idle_position_version(runtime, reconciling=True) is None:
                raise CtpRequestError("上轮委托或成交尚未核清，已阻断本次下单")
        return sync_ctp_positions(runtime, expected)

    execution = ledger.initial_execution(expected, require_positions)
    if execution is not None:
        return ledger.read_assets(None, execution=execution)
    if runtime.channel_type == "tq" and quantity:
        from axile.executor.tq import fills

        return fills.get_account_assets(runtime, execution=expected, valuation_cache_only=True)
    return get_account_assets(runtime, execution=expected, deadline=deadline)


def sync_ctp_positions(runtime, execution=None):
    """柜台分别查询持仓和资金时，按账本版本核对查询期间收到的回报。"""
    from axile.executor import order_queries
    from axile.executor.ctp import settlement
    from axile.server._native._trading import Turnover

    ledger = runtime.ledger
    if not ledger.complete:
        order_queries.refresh_pending_orders(runtime)
    revision = ledger.revision
    assets = settlement.query_positions_and_cash(runtime)
    totals = Turnover.aggregate(assets)
    fills = settlement.query_recent_trades(runtime) if totals is None or ledger.needs_fills(totals) else None
    with runtime.broker._lock:
        runtime.broker._require_session_ready()
        return ledger.remember_assets(
            assets,
            trading_day=runtime.broker._trading_day,
            ctp=(totals, clock_now().timestamp() * 1000),
            confirmed=fills,
            execution=execution,
            revision=revision,
        )
