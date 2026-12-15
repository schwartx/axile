"""信号服务按需读取合约参数。来源账户、凭据和柜台会话仅留在主服务。"""

import asyncio

from axile.channels import get_channel
from axile.channels.market_data import MarketDataConfiguration
from axile.channels.rebalance_signal import SignalAccountConfig, SignalQuoteSource, signal_market_descriptor
from axile.executor.instrument_catalog import CatalogError
from axile.server.db.models.account import AccountSnapshot
from axile.server.execution.registry import (
    clear_account_asset_refresh,
    get_queued_execution_id,
    try_register_account_asset_refresh,
)
from axile.server.execution.resident_connection import AccountConnectionUnavailable
from axile.server.execution.worker_backend.manager import WorkerBackendExecutionError, get_worker_backend_manager
from axile.server.portfolio_runner import ContractReader
from axile.server.repositories import get_account_snapshot


async def _source(account_id: int, channel: str) -> AccountSnapshot:
    account = await get_account_snapshot(account_id)
    if account is None or account.archived_at is not None or account.trade_channel != channel:
        raise ValueError("来源账户不存在、已归档或渠道不匹配，请重新选择")
    return account


async def _parameter_account(config: SignalAccountConfig, market: str) -> AccountSnapshot | None:
    if not config.follow_target:
        return None
    descriptor = signal_market_descriptor(market)
    if descriptor.market == "ashare":
        return None
    if config.follow_account_id is None:
        raise ValueError("请选择合约参数账户")
    channel = "ctp" if descriptor.market == "ctp" else descriptor.channel
    if channel != "ctp" and get_channel(channel).signal_parameters is None:
        raise ValueError("该市场不支持从账户读取合约参数")
    return await _source(config.follow_account_id, channel)


async def validate_signal_sources(config: SignalAccountConfig, market: str) -> None:
    """保存时核对引用，使用时仍按最新账户配置读取。"""
    source = config.quote_source
    if source.kind == "ctp" and source.account_id is not None:
        await _source(source.account_id, "ctp")
    await _parameter_account(config, market)


async def signal_market_config(
    source: SignalQuoteSource, follow_account_id: int | None = None
) -> MarketDataConfiguration | None:
    """预置行情沿用所选账户的网络与代理，连接设置不传入组合进程。"""
    if source.kind == "ctp":
        channel, account_id = "ctp", source.account_id
    elif source.kind == "channel":
        channel, account_id = source.channel, follow_account_id
    else:
        return None
    if account_id is None:
        return None
    account = await _source(account_id, channel)
    configure = get_channel(channel).configure_market_data
    if configure is None:
        raise ValueError("当前服务不支持该渠道的账户行情")
    try:
        return configure(account.account_config)
    except ImportError as exc:
        raise ValueError("当前服务未安装所选渠道的行情依赖") from exc


async def _ctp_parameters(account: AccountSnapshot, symbol: str, *, prepare: bool) -> dict:
    manager = get_worker_backend_manager()
    account_id = account.id
    assert account_id is not None
    if get_queued_execution_id(account_id) or not try_register_account_asset_refresh(account_id):
        raise ValueError("CTP 来源账户正在执行或查询，请稍后重试")
    try:
        if prepare:
            # 首次用到合约时复用或准备会话，保留主动断开和冷却限制。
            await manager.prepare_account(account)
        spec = manager.instrument_catalog.cached_signal_specs(symbol)
        if spec is not None and spec.has_specs:
            row = spec.wire()
        else:
            records = await manager.query_instruments(account, [symbol], require_specs=True)
            row = records[symbol]
        if row["kind"] != "FUTURE":
            raise ValueError(f"{symbol} 不是期货合约")
        rates = await manager.query_ctp_account(account, "query_signal_rates", str(row["symbol"]))
        return {**rates, "volume_multiple": row["multiplier"], "tick": row["tick"]}
    except (AccountConnectionUnavailable, WorkerBackendExecutionError, CatalogError) as exc:
        raise ValueError(f"{symbol} 读取合约资料失败，{exc}") from None
    finally:
        clear_account_asset_refresh(account_id)


async def _parameters(account: AccountSnapshot, symbols: list[str]) -> dict[str, dict]:
    if account.trade_channel == "ctp":
        # 每次只占用一份合约的查询槽。取消等待时，已发出的查询结束后才释放槽位。
        result = {}
        for index, symbol in enumerate(symbols):
            result[symbol] = await asyncio.shield(_ctp_parameters(account, symbol, prepare=index == 0))
        return result
    provider = get_channel(account.trade_channel).signal_parameters
    assert provider is not None
    return await asyncio.to_thread(provider, account.account_config, symbols)


async def signal_contract_reader(config: SignalAccountConfig, market: str) -> ContractReader | None:
    """把所选账户绑定到本轮只读回调。子进程只能提交合约代码。"""
    account = await _parameter_account(config, market)
    if account is None:
        return None
    loop = asyncio.get_running_loop()

    def read(symbols: list[str], remaining: float) -> dict[str, dict]:
        task = asyncio.run_coroutine_threadsafe(_parameters(account, symbols), loop)
        try:
            return task.result(timeout=remaining)
        except TimeoutError:
            task.cancel()
            raise ValueError("读取合约参数超时，已查到的柜台费率将在本次连接内复用") from None

    return read
