"""按绩效观察时点读取渠道历史数据，不创建交易会话或改写执行事实。"""

import asyncio
import json
from collections import defaultdict
from dataclasses import dataclass
from datetime import datetime
from math import isfinite

from fastapi import HTTPException

from axile.channels import get_channel
from axile.channels.contracts import HistoryAdvance
from axile.server.account_runtime import account_pb2 as pb
from axile.server.account_runtime.supervisor import existing
from axile.server.account_runtime.transport import encode, rpc
from axile.server.connection_state import AccountConnectionUnavailable
from axile.server.db.models.account import AccountContext
from axile.server.execution.receipts import busy
from axile.server.market_data import market_config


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
        market = market_config(account.trade_channel, account.account_config)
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


async def fetch_trades(account: AccountContext, orders: list[dict], progress: HistoryProgress) -> list[dict]:
    """按合约和委托小时分批，逐批释放账户槽并更新进度。"""
    if get_channel(account.trade_channel).history_trades is None:
        raise HTTPException(422, detail="该渠道不支持历史成交")
    progress.total = len(orders)
    groups = defaultdict(list)
    for order in orders:
        groups[order["symbol"], order["created_at_us"] // 3_600_000_000].append(encode(order))
    result = []
    for batch in groups.values():
        if await busy(account.id):
            raise HTTPException(409, detail="账户正在执行，请稍后重试")
        try:
            reply = await rpc(existing(account).stub.GetHistoryTrades, pb.HistoryOrders(orders_json=batch))
        except AccountConnectionUnavailable as exc:
            raise HTTPException(503, detail="请先连接账户，再查询历史成交") from exc
        except (RuntimeError, TimeoutError) as exc:
            raise HTTPException(502, detail="历史成交查询失败，请稍后重试") from exc
        result.extend(json.loads(row) for row in reply.trades_json)
        progress.advance(len(batch))
    return result


async def supplement_rates(account: AccountContext, items: list[dict], currency: str) -> None:
    """冻结可核对的历史汇率，不覆盖已有成交汇率。"""
    pending = defaultdict(list)
    for item in items:
        if item.pop("needs_rate", False):
            pending[item["currency"]].append(item)
    for source, entries in pending.items():
        timed = [(_close(item["time_us"]), item) for item in entries]
        prices = await _prices(account, source, {at for at, _ in timed}, currency)
        for at, item in timed:
            rate = prices.get(at)
            if rate and isfinite(rate * item["amount"]):
                item.update(rate=rate, rate_at_us=at * 1000, status="可采用", selectable=True, conflict=False)
