"""按绩效观察时点读取渠道历史数据，不创建交易会话或改写执行事实。"""

import asyncio
from collections import defaultdict
from collections.abc import Callable
from dataclasses import dataclass
from datetime import datetime
from math import isfinite

from fastapi import HTTPException

from axile.channels import get_channel
from axile.channels.contracts import HistoryAdvance
from axile.server.db.models.account import AccountContext
from axile.server.execution.registry import get_queued_execution_id, get_running_execution_id


@dataclass
class HistoryProgress:
    """一次查询的进度，仅由该请求串行处理的批次更新。"""

    done: int = 0
    total: int = 0

    def advance(self, count: int) -> None:
        """计入本批已核对的条目，包括无法补齐的部分。"""
        self.done += count


def _close(at_us: int) -> int:
    # 只取观察时点之前那一分钟的收盘，不能用本分钟尚未发生的成交。
    return at_us // 60_000_000 * 60_000 - 1


async def _prices(
    account: AccountContext,
    symbol: str,
    closes: set[int],
    currency: str | None = None,
    advance: HistoryAdvance | None = None,
) -> dict[int, float]:
    plugin = get_channel(account.trade_channel)
    if not plugin.history_prices or not plugin.configure_market_data:
        raise HTTPException(422, detail="该渠道不支持历史行情")
    try:
        market = plugin.configure_market_data(account.account_config)
        prices = await asyncio.to_thread(plugin.history_prices, market, symbol, sorted(closes), currency, advance)
        return {at: p for at, p in prices.items() if at in closes and isfinite(p) and p > 0}
    except Exception:
        raise HTTPException(502, detail="历史行情查询失败，请稍后重试") from None


async def fetch_quotes(account: AccountContext, gaps: list[dict], progress: HistoryProgress) -> list[dict]:
    """按合约批量查询，同一分钟只取一次。"""
    grouped = defaultdict(lambda: defaultdict(list))
    for gap in gaps:
        at = datetime.fromisoformat(gap["time"])
        grouped[gap["symbol"]][_close(round(at.timestamp() * 1_000_000))].append(gap["time"])
    progress.total = sum(map(len, grouped.values()))
    result = []
    for symbol, minutes in grouped.items():
        prices = await _prices(account, symbol, set(minutes), advance=progress.advance)
        for at, price in prices.items():
            result.extend({"symbol": symbol, "time": time, "price": price} for time in minutes[at])
    return result


async def read_history[T, A](account: AccountContext, provider: Callable[[dict, A], T], argument: A) -> T:
    """独立只读请求在执行时让路，不占用账户执行槽。"""
    assert account.id is not None
    if get_running_execution_id(account.id) or get_queued_execution_id(account.id):
        raise HTTPException(409, detail="账户正在执行，请稍后重试")
    try:
        return await asyncio.to_thread(provider, account.account_config, argument)
    except Exception:
        raise HTTPException(502, detail="历史数据查询失败，请检查账户读取权限或稍后重试") from None


async def fetch_trades(account: AccountContext, orders: list[dict], progress: HistoryProgress) -> list[dict]:
    """仅接受能与缺失委托逐笔关联的渠道返回值。"""
    provider = get_channel(account.trade_channel).history_trades
    if provider is None:
        raise HTTPException(422, detail="该渠道不支持历史成交")
    if not orders:
        return []
    progress.total = len(orders)
    return await read_history(account, lambda config, rows: provider(config, rows, progress.advance), orders)


async def supplement_rates(account: AccountContext, items: list[dict], currency: str) -> None:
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
