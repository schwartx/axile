"""跨 execution 保存账户委托；读取快照只访问内存。"""

from __future__ import annotations

from collections import OrderedDict
from collections.abc import Callable, Iterator
from contextlib import contextmanager
from copy import deepcopy
from dataclasses import replace
from threading import RLock
from typing import Any

from axile.common.serialization import copy_data
from axile.executor.account_activity import AccountActivityBook
from axile.executor.algorithms.utils.clock import clock_now_iso
from axile.executor.constants.order_status import OrderStatus
from axile.executor.models.unified_account_assets import (
    Position,
    PositionDirection,
    PositionQuantities,
    UnifiedAccountAssets,
    closeable_volume,
    is_degraded_snapshot_source,
    position_day_fields,
)
from axile.executor.models.unified_order import OrderDirection, OrderType, TradeRecord, UnifiedOrder
from axile.executor.order_observation import merge_order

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


class LedgerAdapter:
    """负责渠道扩展字段、Python 模型转换及唤醒，账户状态由原生账本持有。"""

    def __init__(self, wake_execution: Callable[[], None] | None = None) -> None:
        from axile.server._native._simulation import AccountLedger

        self.ledger = AccountLedger()
        self._assets: UnifiedAccountAssets | None = None
        self._assets_revision = -1
        self._positions_revision = -1
        self._positions: dict[str | None, list[Position]] = {}
        self._wake_execution = wake_execution
        self._lock = RLock()
        self.activity = AccountActivityBook(self.ledger, self._lock)
        self._extensions: dict[tuple[str, str], tuple[dict, Any]] = {}
        self._metadata: OrderedDict[tuple[str, str], dict[str, Any]] = OrderedDict()
        self.sampled_at = clock_now_iso()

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
        with self._lock:
            self.ledger.execution = None

    def require_execution(self, execution: str | None) -> None:
        """拒绝已结束、被替换或已受外部交易影响的执行。"""
        if self.execution != execution:
            raise RuntimeError("账户执行已切换，禁止继续使用旧会话")
        if self.interruption:
            raise RuntimeError(self.interruption)

    @contextmanager
    def sending(self, symbol: str) -> Iterator[None]:
        """SDK 可能在返回订单号之前回调。"""
        with self._lock:
            execution = self.execution
            if execution:
                self.require_execution(execution)
                self.ledger.begin_send(symbol)
        try:
            yield
        finally:
            with self._lock:
                if execution and self.execution == execution:
                    self._notify(self.ledger.end_send(symbol))

    def _notify(self, interrupted: bool) -> None:
        if interrupted and self._wake_execution:
            self._wake_execution()

    def invalidate(self, message: str) -> None:
        with self._lock:
            if self.complete or self.error != message:
                self.ledger.invalidate_orders(message)

    def disconnect(self, message: str) -> None:
        with self._lock:
            self.ledger.disconnect(message)
            self._assets = None
            self._positions.clear()
            self._extensions.clear()
            self._metadata.clear()
            self.activity.reset()

    def trade(
        self,
        trade: TradeRecord,
        side: tuple[bool, bool, float | None] | None,
        unit: float | None,
        *,
        freeze_open: bool,
        require_close_split: bool,
    ) -> bool:
        """只在首次收到明细时通知算法，持仓更新在通知前完成。"""
        identity = trade.trade_id.strip()
        exchange = str(trade.extra.get("exchange_id") or "")
        with self._lock:
            if not identity or not trade.order_id:
                self.ledger.invalidate()
                return False
            revision = self.ledger.revision
            delivered = self.ledger.trade(
                (trade.symbol, trade.order_id),
                (exchange, identity),
                (trade.trade_volume, trade.trade_price),
                side,
                unit,
                freeze_open=freeze_open,
                require_close_split=require_close_split,
            )
            if delivered and revision != self.ledger.revision:
                self._notify(self.ledger.external((trade.symbol, trade.order_id)))
            return delivered

    @contextmanager
    def _snapshot_update(self) -> Iterator[None]:
        with self._lock:
            if self.execution is not None:
                raise AccountRevisionChanged("执行期间禁止覆盖账户持仓基准")
            yield

    def observe_assets(
        self,
        assets: UnifiedAccountAssets,
        execution: str | None,
        *,
        revision: int,
        rows: list[tuple],
        confirmed: list[ConfirmedFill] | None,
    ) -> UnifiedAccountAssets:
        """SDK 查询跨越回报时丢弃整次观测，避免新仓配旧资金。"""
        with self._snapshot_update():
            if revision != self.ledger.revision or not self.ledger.sync(
                (assets.total_asset, assets.available_cash), rows, confirmed=confirmed
            ):
                raise RuntimeError("账户查询与委托或成交回报未对齐，请重新读取账户")
            return self._remember_assets(assets, execution, None)

    def remember_assets(
        self, assets: UnifiedAccountAssets, execution: str | None, *, revision: int | None = None
    ) -> UnifiedAccountAssets:
        """缓存原生字段供审计，柜台资金与可交易数量由账本给出。"""
        with self._snapshot_update():
            return self._remember_assets(assets, execution, revision)

    def _remember_assets(
        self, assets: UnifiedAccountAssets, execution: str | None, revision: int | None
    ) -> UnifiedAccountAssets:
        if not self.ledger.readable():
            raise RuntimeError("账户账本尚未核清，无法使用本次快照")
        snapshot = copy_data(assets, deep=True)
        if revision is not None and revision != self.ledger.revision:
            raise RuntimeError("账户快照已被新回报更新，请重新读取账户")
        self._assets = snapshot
        self._positions = {None: snapshot.positions}
        for pos in snapshot.positions:
            self._positions.setdefault(pos.symbol, []).append(pos)
        self._assets_revision = self.ledger.revision if revision is None else revision
        self.ledger.execution = execution
        return assets

    @property
    def basis(self) -> UnifiedAccountAssets | None:
        """估值只读取已安装的柜台元数据，持仓与成交仍由账本提供。"""
        return self._assets

    def check_submission(self, symbol: str) -> None:
        """发送前核对当前品种，CTP 在原生发送锁内另行占用补单额度。"""
        if self.interruption:
            raise RuntimeError(self.interruption)
        if (self.execution or self._assets is not None) and not self.ledger.readable(symbol):
            raise RuntimeError("账户持仓与成交尚未核清，已阻断本次下单")

    @property
    def basis_current(self) -> bool:
        """柜台明细是否仍对应当前账本。"""
        return self._assets is not None and self._assets_revision == self.ledger.revision

    def read_position(self, symbol: str, execution: str | None) -> PositionQuantities | None:
        """执行身份和数量在同一把账户锁下读取，降级快照不能视为空仓。"""
        with self._lock:
            if execution is None:
                raise RuntimeError("当前执行未绑定账户")
            self.require_execution(execution)
            if self._assets is None or is_degraded_snapshot_source(self._assets.source):
                return None
            return PositionQuantities(*self.ledger.position_quantities(symbol))

    def read_assets(self, symbol: str | None = None, *, execution: str | None = None) -> UnifiedAccountAssets:
        """资金按整户返回，持仓和市值按指定品种返回；省略品种时读取整户。"""
        with self._lock:
            if execution is not None:
                self.require_execution(execution)
            elif self.interruption:
                raise RuntimeError(self.interruption)
            basis = self._assets
            revision = self.ledger.revision
            current = self._assets_revision == revision
            if not current and self._positions_revision != revision:
                self._positions.clear()
                self._positions_revision = revision
            rebuild = not current and symbol not in self._positions
            rows = self.ledger.positions(symbol) if rebuild else None
            readable = rows is not None if rebuild else self.ledger.readable(symbol)
            if basis is None or not readable:
                raise RuntimeError("账户持仓与成交尚未核清，禁止按旧快照执行")
            if rows is not None:
                self._positions[symbol] = [_position(row) for row in rows]
            positions = self._positions.get(symbol, ())
            total, available = self.ledger.cash

        # 缓存中的持仓列表不原地修改，可在锁外复制。
        assets = replace(
            basis,
            total_asset=total,
            available_cash=available,
            extra=deepcopy(basis.extra),
            positions=[_copy_position(pos, current) for pos in positions],
        )
        if symbol is not None or not current:
            assets.market_value = assets.get_total_position_value()
        return assets

    def refresh_cash(self, revision: int, total: float, available: float) -> UnifiedAccountAssets:
        """阶段收尾只刷新资金。跨越委托或成交的资金查询不能配给新持仓。"""
        with self._lock:
            if revision != self.ledger.revision:
                raise AccountRevisionChanged("资金查询期间委托或成交发生变化，请重新读取账户")
            assets = self.read_assets()
            self.ledger.cash = (total, available)
            if self._assets_revision == revision:
                self._assets_revision = self.ledger.revision
            assets.total_asset, assets.available_cash = total, available
            assets.update_time = clock_now_iso()
            return assets

    def idle_version(self) -> int | None:
        return self.ledger.idle_version()

    def begin_sync(self) -> int:
        return self.ledger.order_version

    def _decode(self, key: tuple[str, str], fields: tuple) -> UnifiedOrder:
        direction, kind, volume, price, status, filled, avg, created, updated = fields
        extra, conversion = self._extensions[key]
        return UnifiedOrder(
            symbol=key[0],
            order_id=key[1],
            direction=OrderDirection(direction),
            order_type=OrderType(kind),
            volume=volume,
            price=price,
            status=status,
            filled_volume=filled,
            avg_price=avg,
            create_time=created,
            update_time=updated,
            extra=extra,
            value_conversion=conversion,
        )

    def apply(
        self,
        order: UnifiedOrder,
        *,
        queried: bool = False,
        closing: bool | None = None,
        submitted: bool = False,
        watermark: int | None = None,
    ) -> bool:
        with self._lock:
            key = order.symbol, order.order_id
            fields = self.ledger.order_fields(key)
            previous = self._decode(key, fields) if fields else None
            value = merge_order(previous, order)
            if closing is None and order.extra.get("offset") in {"CLOSE", "CLOSETODAY", "CLOSEYESTERDAY"}:
                closing = order.direction == OrderDirection.SELL
            if order.extra.get("channel_type") == "gm" and order.direction == OrderDirection.SELL:
                closing = True
            row = (
                value.direction,
                value.order_type,
                value.volume,
                value.price,
                value.status,
                value.filled_volume,
                value.avg_price,
                value.create_time,
                value.update_time,
            )
            changed = value != previous
            accepted, interrupted, removed = self.ledger.report(
                (key, row),
                value.is_completed(),
                value.status == OrderStatus.CANCELED,
                closing,
                queried,
                submitted,
                watermark,
                changed,
            )
            if accepted and changed:
                self._extensions[key] = value.extra, value.value_conversion
                if removed:
                    self._extensions.pop(removed)
                self.sampled_at = clock_now_iso()
                self.activity.observe_order(value)
            self._notify(interrupted)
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
        with self._lock:
            if not self.ledger.accepts_sync(watermark):
                return
            incoming = {(o.symbol, o.order_id): o for o in orders if symbol is None or o.symbol == symbol}
            for order in incoming.values():
                self.apply(order, queried=True, watermark=watermark)
            for key in self.ledger.reconcile_orders(list(incoming), watermark, drop_missing, symbol, started):
                self._extensions.pop(key)
            self.sampled_at = clock_now_iso()

    def pending(self, symbol: str | None, *, now: float | None = None) -> list[UnifiedOrder] | None:
        with self._lock:
            if now is not None and not self.ledger.orders_fresh(now):
                return None
            # 从挂单查询消失的委托仍在账户视图中保留，算法据此缺口另查真实终态。
            return [
                copy_data(self._decode(key, fields), deep=True)
                for key, fields in self.ledger.active_orders(symbol, False)
            ]

    def snapshot(self) -> dict[str, Any]:
        with self._lock:
            active = [self._decode(*row) for row in self.ledger.active_orders(None, True)]
            terminal = [self._decode(*row) for row in self.ledger.resolved_orders()]
            projected, trade_version = self.activity.enrich_orders(active + terminal)
            return {
                "data": projected[: len(active)],
                "resolved": projected[len(active) :],
                "complete": self.complete and all(order.is_active() for order in active),
                "error": self.error,
                "version": self.ledger.order_version + trade_version,
                "sampled_at": self.sampled_at,
            }

    def known_symbols(self) -> list[str]:
        with self._lock:
            if len(self._extensions) > 8192:
                raise ValueError("replay_interest_budget")
            symbols = sorted({key[0] for key, _ in self.ledger.active_orders(None, True)})
            if len(symbols) > 4096:
                raise ValueError("replay_interest_budget")
            return symbols

    def terminal_order(self, symbol: str, order_id: str) -> UnifiedOrder | None:
        with self._lock:
            key = symbol, order_id
            fields = self.ledger.order_fields(key)
            if fields and OrderStatus.is_completed(fields[4]):
                return copy_data(self._decode(key, fields), deep=True)
            return None

    def remember_metadata(self, order_id: str, metadata: dict[str, Any]) -> None:
        """保留订单的执行归属，执行结束后的回报仍可关联原 execution。"""
        with self._lock:
            key = str(metadata.get("symbol") or ""), order_id
            if self._metadata.get(key) != metadata:
                self.ledger.touch_orders()
            self._metadata[key] = deepcopy(metadata)
            self._metadata.move_to_end(key)
            while len(self._metadata) > 4096:
                self._metadata.popitem(last=False)

    def metadata(self, order_id: str, symbol: str | None = None) -> dict[str, Any]:
        """读取订单归属，不创建新的 execution runtime。"""
        with self._lock:
            if symbol is not None:
                value = self._metadata.get((symbol, order_id))
                if value is not None:
                    return deepcopy(value)
            values = [value for key, value in self._metadata.items() if key[1] == order_id]
            if len(values) != 1 or symbol is not None and values[0].get("symbol") not in {None, "", symbol}:
                return {}
            return deepcopy(values[0])


def _copy_position(pos: Position, native: bool) -> Position:
    if native:
        return replace(pos, extra=deepcopy(pos.extra))
    # _position 生成的明细只有 position_attributes 是嵌套字典。
    extra = pos.extra.copy()
    extra["position_attributes"] = extra["position_attributes"].copy()
    return replace(pos, extra=extra)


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
