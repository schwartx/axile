"""按账户读取行情和合约规格。"""

import asyncio

from axile.main.supervisor import get_supervisor, session
from axile.shared._native._trading import PriceData
from axile.shared.connection_state import AccountConnectionUnavailable
from axile.shared.db.models.account import Account
from axile.shared.market_data import read_market_data
from axile.shared.protocol.transport import rpc
from axile.shared.serialization import from_payload


async def account_quotes(
    account: Account, symbols: list[str], *, timeout: float, allow_stale: bool
) -> dict[str, PriceData]:
    """独立源提供行情；仅显式允许参考价时复用 CTP 账户，缺项再补查。"""
    rows = {}
    if allow_stale and account.broker_type == "ctp":
        try:
            reply = await rpc(get_supervisor().get_valuation_quotes(session(account), symbols, timeout))
        except AccountConnectionUnavailable:
            pass
        else:
            rows = {key: from_payload(PriceData, value) for key, value in reply.items()}
    missing = [symbol for symbol in symbols if symbol not in rows]
    if missing:
        rows.update(
            await asyncio.to_thread(
                read_market_data, str(account.broker_type), account.account_config, missing, timeout=timeout
            )
        )
    if account.broker_type == "ctp":
        return await get_supervisor().enrich_quotes(session(account), rows, timeout)
    return rows
