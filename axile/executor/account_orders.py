"""账户账本的渠道转换与执行唤醒。"""

from __future__ import annotations

from collections.abc import Callable, Iterator
from contextlib import contextmanager
from copy import deepcopy
from datetime import UTC, datetime
from threading import Event, RLock
from typing import Any

from axile.executor.account_activity import ActivityAdapter
from axile.executor.algorithms.utils.clock import clock_now_iso
from axile.executor.ledger_codec import decode_index, decode_order, index_row, order_row, trade_row
from axile.executor.models.unified_account_assets import (
    Position,
    PositionDirection,
    PositionFee,
    PositionQuantities,
    UnifiedAccountAssets,
    is_degraded_snapshot_source,
)
from axile.executor.models.unified_order import TradeRecord, UnifiedOrder

type FillSide = tuple[bool, str]
type ConfirmedFill = tuple[tuple, FillSide]


def confirmed_fill(trade: TradeRecord, side: FillSide | None) -> ConfirmedFill:
    """查询与回调共用合约、交易日、交易所和成交编号。"""
    if side is None:
        raise ValueError("无法核对成交的持仓方向和开平")
    return trade_row(trade), side


class AccountRevisionChanged(RuntimeError):
    """查询期间账户已经更新，本次资金不能配给新持仓。"""


def _position(row: tuple) -> Position:
    symbol, long, volume, today, cost, frozen, _, available, average = row
    return Position(
        symbol=symbol,
        direction=PositionDirection.LONG if long else PositionDirection.SHORT,
        volume=volume,
        available_volume=available,
        market_value=None,
        avg_price=average,
        today_volume=today,
        frozen=frozen,
        position_cost=cost,
    )


def asset_basis(assets: UnifiedAccountAssets, day: str | None) -> tuple:
    """持仓数量与成本整行传递，避免原生端再按下标配对。"""
    funds = (
        assets.extra.get("raw", ""),
        assets.channel_type,
        assets.trading_day,
        assets.commission,
        assets.commission_currency,
        [fee.ledger_row() for fee in assets.closed_position_fees],
        assets.cash_balance,
        {key: index_row(value) for key, value in assets.asset_indices.items()},
        assets.index_generation,
        assets.positions_known,
    )
    header = (
        assets.total_asset,
        assets.available_cash,
        assets.market_value,
        assets.currency,
        (assets.update_time, datetime.fromisoformat(assets.update_time).timestamp() * 1000),
        assets.source,
        funds,
    )
    positions = [
        (
            pos.symbol,
            pos.direction == PositionDirection.LONG,
            pos.volume,
            pos.available_volume,
            pos.market_value,
            pos.avg_price,
            pos.extra.get("raw", ""),
            pos.last_price,
            pos.quote_asset,
            (
                pos.ledger_row(day=day),
                pos.trading_day,
                pos.exchange_id,
                pos.native_symbol,
                pos.frozen,
                [fee.ledger_row() for fee in pos.fee_rows],
                (
                    pos.combination_origin,
                    pos.valuation_reason,
                    pos.valuation_source,
                    pos.valuation_reference,
                    pos.quote_trading_day,
                    pos.quote_timestamp,
                    pos.quote_update_time,
                ),
            ),
        )
        for pos in assets.positions
    ]
    return header, positions


def _detail(row: tuple) -> Position:
    symbol, long, volume, free, market, average, raw, price, quote, facts = row
    (today, cost, settlement, profit, unit, _), day, exchange, native, frozen, fees, observation = facts
    origin, reason, source, reference, quote_day, stamp, updated = observation
    return Position(
        symbol=symbol,
        direction=PositionDirection.LONG if long else PositionDirection.SHORT,
        volume=volume,
        available_volume=free,
        market_value=market,
        avg_price=average,
        today_volume=today,
        position_cost=cost,
        previous_settlement_price=settlement,
        position_profit=profit,
        volume_multiple=unit,
        trading_day=day,
        exchange_id=exchange,
        native_symbol=native,
        frozen=frozen,
        combination_origin=origin,
        valuation_reason=reason,
        valuation_source=source,
        valuation_reference=reference,
        quote_trading_day=quote_day,
        quote_timestamp=stamp,
        quote_update_time=updated,
        fee_rows=[PositionFee.from_row(row) for row in fees],
        last_price=price,
        quote_asset=quote,
        extra={"raw": raw} if raw else {},
    )


def decode_assets(header: tuple, details: list, live: tuple | list = ()) -> UnifiedAccountAssets:
    """从账本已核清的快照或实时持仓还原账户资产。"""
    total, available, value, currency, (updated, _), source, funds = header
    raw, channel, day, fee, fee_currency, closed, cash, indices, generation, known = funds
    positions = [_detail(row) for row in details]
    positions.extend(_position(row) for row in live)
    return UnifiedAccountAssets(
        total_asset=total,
        available_cash=available,
        market_value=value,
        currency=currency,
        update_time=updated,
        source=source,
        positions=positions,
        channel_type=channel,
        trading_day=day,
        commission=fee,
        commission_currency=fee_currency,
        closed_position_fees=[PositionFee.from_row(row) for row in closed],
        cash_balance=cash,
        asset_indices={key: decode_index(index) for key, index in indices.items()},
        index_generation=generation,
        positions_known=known,
        extra={"raw": raw} if raw else {},
    )


def _metadata(row: tuple | None) -> dict[str, Any]:
    if row is None:
        return {}
    execution, intent, parent, side, (symbol, context) = row
    audit = deepcopy(context)
    if execution is not None:
        audit["execution_id"] = execution
    return {
        "symbol": symbol,
        "intent_id": intent,
        "parent_order_id": parent,
        "position_side": side,
        "audit_context": audit,
    }


class LedgerAdapter:
    """只转换渠道载荷和原生结果，连接内状态由 AccountLedger 持有。"""

    def __init__(self, wake_execution: Callable[[], None] | None = None) -> None:
        from axile.server._native._trading import AccountLedger

        self.ledger = AccountLedger(clock_now_iso(tz=UTC))
        self.control_lock = RLock()
        self.control_signals: dict[int, Event] = {}
        self.activity = ActivityAdapter(self.ledger)
        self._wake_execution = wake_execution
        self.on_change: Callable[[], None] | None = None
        self.on_order_snapshot: Callable[[list[UnifiedOrder]], None] | None = None

    @property
    def execution(self) -> str | None:
        """返回当前占用账本的执行编号。"""
        return self.ledger.execution

    @property
    def interruption(self) -> str | None:
        """返回账本要求中止执行的原因。"""
        return self.ledger.interruption

    @property
    def complete(self) -> bool:
        """委托同步是否已完整覆盖当前连接。"""
        return self.ledger.complete

    @property
    def error(self) -> str | None:
        """返回最近的委托同步错误。"""
        return self.ledger.error

    def end_execution(self) -> None:
        """结束本轮归属，保留待恢复证据。"""
        self.ledger.end_execution()

    def require_execution(self, execution: str | None) -> None:
        """检查调用者是否仍持有本次执行。"""
        self.ledger.require_execution(execution)

    @contextmanager
    def sending(self, symbol: str, reservation: int | None) -> Iterator[None]:
        """标记渠道发送窗口，退出时处理尚未归属的回报。"""
        execution = self.ledger.begin_send(symbol, reservation)
        try:
            yield
        finally:
            self.notify(self.ledger.end_send(symbol, execution))

    def notify(self, interrupted: bool) -> None:
        """账本判定中断时唤醒等待中的执行。"""
        if interrupted and self._wake_execution:
            self._wake_execution()
        if (notify := self.on_change) is not None:
            notify()

    def invalidate(self, message: str) -> None:
        """标记委托快照需要重新同步。"""
        self.ledger.invalidate_orders(message)
        self.notify(False)

    def disconnect(self, message: str) -> None:
        """清除连接级数据，保留跨连接恢复约束。"""
        self.ledger.disconnect(message, clock_now_iso(tz=UTC))
        with self.control_lock:
            for event in self.control_signals.values():
                event.set()
        self.notify(False)

    def trade(
        self,
        trade: TradeRecord,
        side: FillSide | None,
        unit: float | None,
        *,
        freeze_open: bool,
        require_close_split: bool,
    ) -> bool:
        """提交单笔成交，仅首次交付时返回真。"""
        delivered, interrupted = self.ledger.record_trade(
            trade_row(trade),
            side,
            unit,
            freeze_open,
            require_close_split,
        )
        self.notify(interrupted)
        return delivered

    def remember_assets(
        self,
        assets: UnifiedAccountAssets,
        execution: str | None,
        *,
        revision: int | None = None,
        confirmed: list[ConfirmedFill] | None = None,
        ctp: tuple | None = None,
        trading_day: str | None = None,
    ) -> UnifiedAccountAssets:
        """将同一观测时点的资产、持仓和成交交给账本采纳。"""
        if not self.ledger.install_assets(
            asset_basis(assets, trading_day),
            is_degraded_snapshot_source(assets.source),
            (execution, revision),
            confirmed,
            ctp,
        ):
            raise AccountRevisionChanged("账户执行已开始或委托成交未对齐，无法采纳本次快照")
        return assets

    def check_submission(self, symbol: str) -> None:
        """在交给渠道前核对当前品种的下单条件。"""
        self.ledger.check_submission(symbol)

    @property
    def basis_current(self) -> bool:
        """最近观测是否仍对应当前账本版本。"""
        return self.ledger.basis_current

    def read_position(self, symbol: str, execution: str | None) -> PositionQuantities | None:
        """读取本次执行中指定品种的持仓和可用量。"""
        row = self.ledger.execution_position(symbol, execution)
        return PositionQuantities(*row) if row is not None else None

    def read_assets(self, symbol: str | None = None, *, execution: str | None = None) -> UnifiedAccountAssets:
        """为资产查询接口投影账本当前状态。"""
        return decode_assets(*self.ledger.read_assets(symbol, execution))

    def refresh_cash(
        self,
        revision: int,
        total: float,
        available: float,
        *,
        trading_day: str = "",
        commission: float | None = None,
        commission_currency: str | None = None,
        cash_balance: tuple[float | None, float | None] | None = None,
        raw: str = "",
    ) -> UnifiedAccountAssets:
        """资金与对应的核对字段按同一账户版本更新。"""
        stamp = clock_now_iso(tz=UTC)
        update = (
            (stamp, datetime.fromisoformat(stamp).timestamp() * 1000),
            raw,
            trading_day,
            commission,
            commission_currency,
            cash_balance,
        )
        row = self.ledger.refresh_cash(revision, (total, available), update)
        if row is None:
            raise AccountRevisionChanged("资金查询期间委托或成交发生变化，请重新读取账户")
        return decode_assets(*row)

    def idle_version(self) -> int | None:
        """无未决委托时返回可用于同步的版本。"""
        return self.ledger.idle_version()

    def begin_sync(self) -> int:
        """记录查询开始时的委托版本以辨识迟到结果。"""
        return self.ledger.order_version

    def submitted(self, symbol: str, token: int | None, order: UnifiedOrder) -> None:
        """将发送回执绑定到本轮预留。"""
        self.ledger.submitted(symbol, token, order_row(order), clock_now_iso(tz=UTC))

    def apply(
        self,
        order: UnifiedOrder,
        *,
        queried: bool = False,
        closing: bool | None = None,
        watermark: int | None = None,
    ) -> bool:
        """提交一条回报，返回账本是否采纳。"""
        accepted, interrupted = self.ledger.report(order_row(order), closing, queried, clock_now_iso(tz=UTC), watermark)
        self.notify(interrupted)
        return accepted

    def replace(
        self,
        orders: list[UnifiedOrder],
        watermark: int,
        *,
        drop_missing: bool = False,
        symbol: str | None = None,
    ) -> list[int]:
        """按查询起始版本合并委托，交付已采纳行的下标。"""
        rows = [order_row(order) for order in orders]
        interrupted, accepted = self.ledger.reconcile_orders(
            rows, watermark, drop_missing, symbol, clock_now_iso(tz=UTC)
        )
        self.notify(interrupted)
        if self.on_order_snapshot is not None:
            self.on_order_snapshot([orders[i] for i in accepted])
        return accepted

    def pending(self, symbol: str | None) -> list[UnifiedOrder]:
        """投影指定范围内尚在挂单的委托。"""
        return [decode_order(row) for row in self.ledger.pending(symbol)]

    @property
    def snapshot_version(self) -> int:
        """委托和成交都会更新监控视图，柜台查询水位只跟踪委托。"""
        return self.ledger.order_snapshot_version

    def snapshot(self) -> dict[str, Any]:
        """返回挂单、最近终态和同步进度。"""
        active, resolved, complete, error, version, sampled = self.ledger.order_snapshot()
        return {
            "data": [decode_order(row, execution_id) for row, execution_id in active],
            "resolved": [decode_order(row) for row in resolved],
            "complete": complete,
            "error": error,
            "version": version,
            "sampled_at": sampled,
        }

    def known_symbols(self) -> list[str]:
        """列出账本已知的委托品种。"""
        return self.ledger.known_symbols()

    def terminal_order(self, symbol: str, order_id: str) -> UnifiedOrder | None:
        """读取已确认终态的委托。"""
        row = self.ledger.terminal_order((symbol, order_id))
        return decode_order(row) if row is not None else None

    def claim_terminal(self, key: tuple[str, str], filled: float) -> tuple[str | None, dict] | None:
        """一次读取终态审计的执行归属和委托元数据。"""
        claim = self.ledger.claim_terminal(key, filled)
        if claim is None:
            return None
        execution, metadata = claim
        return execution, _metadata(metadata)

    def remember_metadata(self, order_id: str, metadata: dict[str, Any]) -> None:
        """按品种和委托号冻结审计归属，动态上下文不经过 JSON。"""
        context = deepcopy(metadata.get("audit_context") or {})
        symbol = str(metadata.get("symbol") or "")
        self.ledger.remember_metadata(
            (symbol, order_id),
            (
                context.pop("execution_id", None),
                metadata.get("intent_id"),
                metadata.get("parent_order_id"),
                metadata.get("position_side"),
                (symbol, context),
            ),
        )

    def metadata(self, order_id: str, symbol: str | None = None) -> dict[str, Any]:
        """按品种与订单编号查询渠道标识。"""
        return _metadata(self.ledger.metadata(order_id, symbol))
