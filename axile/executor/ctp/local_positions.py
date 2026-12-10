"""本轮柜台持仓基线和本程序逐笔成交，仅用于执行中的读取。"""

from types import SimpleNamespace

from openctp_ctp import thosttraderapi as td

from axile.executor.account_orders import AccountOrderBook
from axile.executor.models.unified_account_assets import PositionDirection, UnifiedAccountAssets
from axile.executor.models.unified_order import OrderDirection, TradeRecord


class LocalPositions:
    """只接受本轮已登记、已去重的普通期货成交。"""

    def __init__(self, assets: UnifiedAccountAssets, day: str) -> None:
        self.day = day
        self.fills: dict[str, float] = {}
        self.orders: dict[str, str] = {}
        self.rows = {}
        for pos in assets.positions:
            long = pos.direction == PositionDirection.LONG
            self.rows[pos.symbol, long] = dict(
                InstrumentID=pos.symbol,
                PosiDirection=td.THOST_FTDC_PD_Long if long else td.THOST_FTDC_PD_Short,
                Position=pos.volume,
                TodayPosition=pos.extra["long_td" if long else "short_td"],
                ShortFrozen=pos.volume - pos.available_volume if long else 0,
                LongFrozen=0 if long else pos.volume - pos.available_volume,
                PositionCost=pos.extra["position_cost"],
            )

    def snapshot(self, orders: AccountOrderBook) -> list[object] | None:
        """核对累计成交，对尚在场内的平仓委托扣除可平额度。"""
        snapshot = orders.snapshot()
        active = {o.order_id: o for o in snapshot["data"]}
        if not snapshot["complete"] or not active.keys() <= self.orders.keys():
            return None
        rows = {key: dict(row) for key, row in self.rows.items()}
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
        if (
            self.orders.get(trade.order_id) != trade.symbol
            or direction not in (td.THOST_FTDC_D_Buy, td.THOST_FTDC_D_Sell)
            or offset
            not in (
                td.THOST_FTDC_OF_Open,
                td.THOST_FTDC_OF_CloseToday,
                td.THOST_FTDC_OF_CloseYesterday,
                td.THOST_FTDC_OF_Close,
            )
            or not volume > 0
            or not multiplier > 0
        ):
            return False
        opening = offset == td.THOST_FTDC_OF_Open
        long = (direction == td.THOST_FTDC_D_Buy) == opening
        row = self.rows.setdefault(
            (trade.symbol, long),
            dict(
                InstrumentID=trade.symbol,
                PosiDirection=td.THOST_FTDC_PD_Long if long else td.THOST_FTDC_PD_Short,
                Position=0,
                TodayPosition=0,
                PositionCost=0,
            ),
        )
        if opening:
            row["PositionCost"] += volume * trade.trade_price * multiplier
            row["Position"] += volume
            row["TodayPosition"] += volume
        else:
            today, total = row["TodayPosition"], row["Position"]
            if offset == td.THOST_FTDC_OF_Close and 0 < today < total:
                return False
            close_today = offset == td.THOST_FTDC_OF_CloseToday or (offset == td.THOST_FTDC_OF_Close and today == total)
            if volume > (today if close_today else total - today):
                return False
            row["PositionCost"] *= (total - volume) / total
            row["Position"] -= volume
            if close_today:
                row["TodayPosition"] -= volume
        self.fills[trade.order_id] = self.fills.get(trade.order_id, 0) + volume
        return True
