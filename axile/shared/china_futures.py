"""国内期货的合约转换和原生品种时段查询。"""

from __future__ import annotations

from dataclasses import dataclass
from datetime import time

from axile.shared._native import _core, _trading

EXCHANGES = ("CFFEX", "SHFE", "DCE", "CZCE", "INE", "GFEX")

normalize_catalog_symbol = _core.normalize_catalog_symbol
axile_symbol = _core.axile_symbol

contract_product = _trading.contract_product
native_contract = _trading.native_contract


def fill_offset(exchange: str, offset: str) -> str:
    """上期所、能源中心的普通平仓成交只冲减昨仓。"""
    return "CLOSEYESTERDAY" if offset == "CLOSE" and exchange in {"SHFE", "INE"} else offset


@dataclass(frozen=True)
class ProductSession:
    """一条已校验的期货品种时段记录。"""

    exchange_id: str
    product_id: str
    segment_no: int
    time_begin: time
    time_end: time

    @property
    def is_night(self) -> bool:
        """晚间开场和跨午夜时段都属于夜盘。"""
        return self.time_begin >= time(17) or self.time_end < self.time_begin

    def contains(self, clock: time) -> bool:
        """按本地时钟判断，含开场、排除收盘时刻。"""
        return _trading.session_contains(self.time_begin, self.time_end, clock)


_SESSIONS = {
    (exchange, code): tuple(
        ProductSession(exchange, code, index, time(*divmod(start, 60)), time(*divmod(end, 60)))
        for index, (start, end) in enumerate(windows, 1)
    )
    for exchange, code, windows in _trading.product_sessions()
}
FUTURES_PRODUCTS = tuple(_SESSIONS)


def get_product_sessions(
    exchange_id: str,
    product_id: str,
) -> tuple[ProductSession, ...]:
    """返回静态表中给定期货品种的交易时段。"""
    return _SESSIONS.get((exchange_id, product_id), ())
