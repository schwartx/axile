"""按账户读取行情和合约规格。"""

import asyncio

from axile.main.instrument_catalog import query_instruments
from axile.main.supervisor import get_supervisor, session
from axile.shared._native._trading import PriceData
from axile.shared.catalog import get_catalog
from axile.shared.connection_state import AccountConnectionUnavailable
from axile.shared.db.models.account import Account
from axile.shared.instrument_catalog import CatalogError
from axile.shared.instrument_catalog_records import catalog_date, normalize_catalog_symbol
from axile.shared.market_data import read_market_data
from axile.shared.protocol.transport import rpc
from axile.shared.serialization import from_payload


async def _fill_ctp_contract_specs(account: Account, quotes: dict[str, PriceData], *, timeout: float) -> None:
    """优先用缓存，缺项时通过所选账户的交易会话精确查询。"""
    date = catalog_date()
    missing: dict[str, list[str]] = {}
    for key, quote in quotes.items():
        if exchange := quote.exchange_id:
            symbol = f"{exchange}.{quote.symbol}"
            specs = get_catalog().cached(normalize_catalog_symbol(symbol), date)
            if specs is not None:
                quotes[key] = quote.updated(volume_multiple=specs[0], price_tick=specs[1])
            else:
                missing.setdefault(symbol, []).append(key)
    if not missing:
        return
    try:
        specs = await query_instruments(account, list(missing), timeout=timeout, require_specs=True)
    except (CatalogError, AccountConnectionUnavailable):
        return
    for symbol, pending_quotes in missing.items():
        for key in pending_quotes:
            quotes[key] = quotes[key].updated(
                volume_multiple=specs[symbol]["multiplier"], price_tick=specs[symbol]["tick"]
            )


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
        await _fill_ctp_contract_specs(account, rows, timeout=timeout)
    return rows
