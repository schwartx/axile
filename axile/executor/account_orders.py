"""账户账本的渠道转换与执行唤醒。"""

from __future__ import annotations

from collections.abc import Callable, Iterator
from contextlib import contextmanager
from typing import Any

import msgspec

from axile.executor.account_activity import ActivityAdapter
from axile.executor.algorithms.utils.clock import clock_now_iso
from axile.executor.ledger_codec import decode_order, encode_fields, order_row, trade_row
from axile.executor.models.unified_account_assets import (
    Position,
    PositionDirection,
    PositionQuantities,
    UnifiedAccountAssets,
    closeable_volume,
    is_degraded_snapshot_source,
    position_day_fields,
)
from axile.executor.models.unified_order import OrderDirection, TradeRecord, UnifiedOrder

type FillSide = tuple[bool, bool, float | None]
type ConfirmedFill = tuple[str, str, str, str, float, tuple[bool, bool]]


def confirmed_fill(trade: TradeRecord, side: FillSide | None) -> ConfirmedFill:
    """查询与回调使用同一个交易所、合约和成交编号。"""
    if side is None:
        raise ValueError("无法核对成交的持仓方向和开平")
    return (
        trade.symbol,
        trade.order_id,
        str(trade.extra.get("exchange_id") or ""),
        trade.trade_id.strip(),
        trade.trade_volume,
        (side[0], side[1]),
    )


class AccountRevisionChanged(RuntimeError):
    """查询期间账户已经更新，本次资金不能配给新持仓。"""


def _position(row: tuple) -> Position:
    symbol, long, volume, today, cost, frozen = row
    return Position(
        symbol=symbol,
        direction=PositionDirection.LONG if long else PositionDirection.SHORT,
        volume=volume,
        available_volume=closeable_volume(volume, frozen),
        market_value=None,
        extra={
            **position_day_fields("long" if long else "short", volume, today),
            "position_attributes": {"today_volume": today, "position_cost": cost, "frozen": frozen},
        },
    )


def _basis(assets: UnifiedAccountAssets) -> tuple:
    header = (
        assets.total_asset,
        assets.available_cash,
        assets.market_value,
        assets.currency,
        assets.update_time,
        assets.source,
        encode_fields(assets.extra),
    )
    positions = [
        (
            pos.symbol,
            pos.direction == PositionDirection.LONG,
            pos.volume,
            pos.available_volume,
            pos.market_value,
            pos.avg_price,
            encode_fields(pos.extra),
            (pos.extra.get("market_value_provenance") or {}).get("price"),
        )
        for pos in assets.positions
    ]
    return header, positions


def _assets(header: tuple, details: list, live: tuple | list = ()) -> UnifiedAccountAssets:
    total, available, value, currency, updated, source, extra = header
    positions = [
        Position(
            symbol=symbol,
            direction=PositionDirection.LONG if long else PositionDirection.SHORT,
            volume=volume,
            available_volume=free,
            market_value=market,
            avg_price=average,
            extra=msgspec.json.decode(fields),
        )
        for symbol, long, volume, free, market, average, fields, _ in details
    ]
    positions.extend(_position(row) for row in live)
    return UnifiedAccountAssets(
        total_asset=total,
        available_cash=available,
        market_value=value,
        currency=currency,
        update_time=updated,
        source=source,
        extra=msgspec.json.decode(extra),
        positions=positions,
    )


def _closing(order: UnifiedOrder, closing: bool | None = None) -> bool | None:
    if order.extra.get("channel_type") == "gm" and order.direction == OrderDirection.SELL:
        return True
    if closing is None and order.extra.get("offset") in {"CLOSE", "CLOSETODAY", "CLOSEYESTERDAY"}:
        return order.direction == OrderDirection.SELL
    return closing


class LedgerAdapter:
    """只转换渠道载荷和原生结果，连接内状态由 AccountLedger 持有。"""

    def __init__(self, wake_execution: Callable[[], None] | None = None) -> None:
        from axile.server._native._simulation import AccountLedger

        self.ledger = AccountLedger(clock_now_iso())
        self.activity = ActivityAdapter(self.ledger)
        self._wake_execution = wake_execution

    @property
    def execution(self) -> str | None:
        return self.ledger.execution

    @property
    def interruption(self) -> str | None:
        return self.ledger.interruption

    @property
    def complete(self) -> bool:
        return self.ledger.complete

    @property
    def error(self) -> str | None:
        return self.ledger.error

    def end_execution(self) -> None:
        self.ledger.execution = None

    def require_execution(self, execution: str | None) -> None:
        self.ledger.require_execution(execution)

    @contextmanager
    def sending(self, symbol: str) -> Iterator[None]:
        execution = self.ledger.begin_send(symbol)
        try:
            yield
        finally:
            self.notify(self.ledger.end_send(symbol, execution))

    def notify(self, interrupted: bool) -> None:
        if interrupted and self._wake_execution:
            self._wake_execution()

    def invalidate(self, message: str) -> None:
        self.ledger.invalidate_orders(message)

    def disconnect(self, message: str) -> None:
        self.ledger.disconnect(message, clock_now_iso())

    def trade(
        self,
        trade: TradeRecord,
        side: FillSide | None,
        unit: float | None,
        *,
        freeze_open: bool,
        require_close_split: bool,
    ) -> bool:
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
        rows: list[tuple] | None = None,
        confirmed: list[ConfirmedFill] | None = None,
    ) -> UnifiedAccountAssets:
        if not self.ledger.install_assets(
            _basis(assets), is_degraded_snapshot_source(assets.source), execution, revision, rows, confirmed
        ):
            raise AccountRevisionChanged("执行期间禁止覆盖账户持仓基准")
        return assets

    def check_submission(self, symbol: str) -> None:
        self.ledger.check_submission(symbol)

    @property
    def basis_current(self) -> bool:
        return self.ledger.basis_current

    def read_position(self, symbol: str, execution: str | None) -> PositionQuantities | None:
        row = self.ledger.execution_position(symbol, execution)
        return PositionQuantities(*row) if row is not None else None

    def read_assets(self, symbol: str | None = None, *, execution: str | None = None) -> UnifiedAccountAssets:
        return _assets(*self.ledger.read_assets(symbol, execution))

    def refresh_cash(self, revision: int, total: float, available: float) -> UnifiedAccountAssets:
        row = self.ledger.refresh_cash(revision, (total, available))
        if row is None:
            raise AccountRevisionChanged("资金查询期间委托或成交发生变化，请重新读取账户")
        assets = _assets(*row)
        assets.update_time = clock_now_iso()
        return assets

    def idle_version(self) -> int | None:
        return self.ledger.idle_version()

    def begin_sync(self) -> int:
        return self.ledger.order_version

    def apply(
        self,
        order: UnifiedOrder,
        *,
        queried: bool = False,
        closing: bool | None = None,
        submitted: bool = False,
    ) -> bool:
        accepted, interrupted = self.ledger.report(
            order_row(order), _closing(order, closing), queried, submitted, clock_now_iso()
        )
        self.notify(interrupted)
        return accepted

    def replace(
        self,
        orders: list[UnifiedOrder],
        watermark: int,
        *,
        drop_missing: bool = False,
        symbol: str | None = None,
        started: float | None = None,
    ) -> None:
        rows = [(order_row(order), _closing(order)) for order in orders]
        self.notify(self.ledger.reconcile_orders(rows, watermark, drop_missing, symbol, started, clock_now_iso()))

    def pending(self, symbol: str | None, *, now: float | None = None) -> list[UnifiedOrder] | None:
        rows = self.ledger.pending(symbol, now)
        return [decode_order(row) for row in rows] if rows is not None else None

    def snapshot(self) -> dict[str, Any]:
        active, resolved, complete, error, version, sampled = self.ledger.order_snapshot()
        return {
            "data": [decode_order(row) for row in active],
            "resolved": [decode_order(row) for row in resolved],
            "complete": complete,
            "error": error,
            "version": version,
            "sampled_at": sampled,
        }

    def known_symbols(self) -> list[str]:
        return self.ledger.known_symbols()

    def terminal_order(self, symbol: str, order_id: str) -> UnifiedOrder | None:
        row = self.ledger.terminal_order((symbol, order_id))
        return decode_order(row) if row is not None else None

    def remember_metadata(self, order_id: str, metadata: dict[str, Any]) -> None:
        self.ledger.remember_metadata((str(metadata.get("symbol") or ""), order_id), encode_fields(metadata))

    def metadata(self, order_id: str, symbol: str | None = None) -> dict[str, Any]:
        return msgspec.json.decode(self.ledger.metadata(order_id, symbol) or "{}")
