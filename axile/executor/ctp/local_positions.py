"""本轮柜台持仓基线和本程序逐笔成交，仅用于执行中的读取。"""

from types import SimpleNamespace

from openctp_ctp import thosttraderapi as td

from axile.executor.account_orders import AccountOrderBook
from axile.executor.ctp.accounting import apply_fill, snapshot_row
from axile.executor.models.unified_account_assets import UnifiedAccountAssets
from axile.executor.models.unified_order import OrderDirection, TradeRecord
from axile.server._native._simulation import AccountLedger


class LocalPositions:
    """只接受本轮已登记、已去重的普通期货成交。"""

    def __init__(self, assets: UnifiedAccountAssets, day: str) -> None:
        self.day = day
        self.fills: dict[str, float] = {}
        self.orders: dict[str, str] = {}
        self.ledger = AccountLedger(
            assets.total_asset, [snapshot_row(pos, day) for pos in assets.positions], strict=True
        )

    def _rows(self) -> dict[tuple[str, bool], dict] | None:
        rows = {}
        for symbol, long, volume, today, cost, frozen in self.ledger.positions():
            if today is None:
                return None
            rows[symbol, long] = dict(
                InstrumentID=symbol,
                PosiDirection=td.THOST_FTDC_PD_Long if long else td.THOST_FTDC_PD_Short,
                Position=volume,
                TodayPosition=today,
                PositionCost=cost,
                ShortFrozen=frozen if long else 0,
                LongFrozen=0 if long else frozen,
            )
        return rows

    def snapshot(self, orders: AccountOrderBook) -> list[object] | None:
        """核对累计成交，对尚在场内的平仓委托扣除可平额度。"""
        snapshot = orders.snapshot()
        active = {o.order_id: o for o in snapshot["data"]}
        if not snapshot["complete"] or not active.keys() <= self.orders.keys():
            return None
        rows = self._rows()
        if rows is None:
            return None
        for oid, symbol in self.orders.items():
            order = active.get(oid) or orders.terminal_order(symbol, oid)
            if order is None or order.filled_volume != self.fills.get(oid, 0):
                return None
            if oid in active and order.extra.get("offset_flag") != td.THOST_FTDC_OF_Open:
                long = order.direction == OrderDirection.SELL
                row = rows.get((symbol, long))
                if row is None:
                    return None
                frozen = "ShortFrozen" if long else "LongFrozen"
                row[frozen] = row.get(frozen, 0) + order.volume - order.filled_volume
        return [SimpleNamespace(**row) for row in rows.values()]

    def apply(self, trade: TradeRecord, multiplier: float) -> bool:
        """应用一笔成交；无法确定今昨分桶时让调用者回查柜台。"""
        direction = trade.extra.get("direction")
        offset = trade.extra.get("offset_flag")
        volume = trade.trade_volume
        if self.orders.get(trade.order_id) != trade.symbol or not multiplier > 0:
            return False
        if not apply_fill(self.ledger, trade.symbol, direction, offset, volume, trade.trade_price, multiplier):
            return False
        self.fills[trade.order_id] = self.fills.get(trade.order_id, 0) + volume
        return True
