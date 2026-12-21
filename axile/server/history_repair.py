"""按绩效观察时点读取交易接口历史数据，不创建交易会话或改写执行事实。"""

import asyncio
from collections import defaultdict
from collections.abc import Callable
from dataclasses import dataclass
from datetime import datetime
from math import isfinite

from fastapi import HTTPException

from axile.brokers import get_broker_plugin
from axile.brokers.contracts import HistoryAdvance
from axile.server.db.models.account import Account
from axile.server.market_data import market_config


@dataclass
class HistoryProgress:
    """一次查询的进度，仅由该请求串行处理的批次更新。"""

    progress_id: str
    changed: Callable[[], None]
    done: int = 0
    total: int = 0

    def start(self, total: int) -> None:
        """确定本次查询的批量。"""
        self.total = total
        self.changed()

    def advance(self, count: int) -> None:
        """计入本批已核对的条目，包括无法补齐的部分。"""
        self.done += count
        self.changed()


def _close(at_us: int) -> int:
    # 只取观察时点之前那一分钟的收盘，不能用本分钟尚未发生的成交。
    return at_us // 60_000_000 * 60_000 - 1


async def _prices(
    account: Account,
    symbol: str,
    closes: set[int],
    currency: str | None = None,
    advance: HistoryAdvance | None = None,
) -> dict[int, float]:
    plugin = get_broker_plugin(account.broker_type)
    if not plugin.history_prices or not plugin.configure_market_data:
        raise HTTPException(422, detail="该交易接口不支持历史行情")
    try:
        market = market_config(account.broker_type, account.account_config)
        prices = await asyncio.to_thread(plugin.history_prices, market, symbol, sorted(closes), currency, advance)
        return {at: p for at, p in prices.items() if at in closes and isfinite(p) and p > 0}
    except Exception:
        raise HTTPException(502, detail="历史行情查询失败，请稍后重试") from None


async def fetch_quotes(account: Account, gaps: list[dict], progress: HistoryProgress) -> list[dict]:
    """按合约批量查询，同一分钟只取一次。"""
    grouped = defaultdict(lambda: defaultdict(list))
    for gap in gaps:
        at = datetime.fromisoformat(gap["time"])
        grouped[gap["symbol"]][_close(round(at.timestamp() * 1_000_000))].append(gap["time"])
    progress.start(sum(map(len, grouped.values())))
    result = []
    for symbol, minutes in grouped.items():
        prices = await _prices(account, symbol, set(minutes), advance=progress.advance)
        for at, price in prices.items():
            result.extend({"symbol": symbol, "time": time, "price": price} for time in minutes[at])
    return result


async def supplement_rates(account: Account, items: list[dict], currency: str) -> None:
    """冻结可核对的历史汇率，不覆盖已有成交汇率。"""
    pending = defaultdict(list)
    for item in items:
        if item.pop("needs_rate", False):
            pending[item["currency"]].append(item)
    for source, entries in pending.items():
        prices = await _prices(account, source, {_close(item["time_us"]) for item in entries}, currency)
        for item in entries:
            at = _close(item["time_us"])
            rate = prices.get(at)
            if rate and isfinite(rate * item["amount"]):
                item.update(rate=rate, rate_at_us=at * 1000, status="可采用", selectable=True, conflict=False)
