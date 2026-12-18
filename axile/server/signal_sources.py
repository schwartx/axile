"""信号服务按需读取合约参数。私有参数只通过来源账户进程查询。"""

import asyncio
import json

from axile.channels import get_channel
from axile.channels.market_data import MarketDataConfiguration, MarketDataUnavailable
from axile.channels.rebalance_signal import SignalAccountConfig, SignalQuoteSource, signal_market_descriptor
from axile.server import product_rules
from axile.server.account_runtime import account_pb2 as pb
from axile.server.account_runtime.supervisor import existing
from axile.server.account_runtime.transport import rpc
from axile.server.db.models.account import AccountSnapshot
from axile.server.market_data import market_config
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
    if descriptor.market in ("ashare", "ctp"):
        return None
    if config.follow_account_id is None:
        raise ValueError("请选择合约参数账户")
    channel = descriptor.channel
    if get_channel(channel).signal_parameters is None:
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
    try:
        return market_config(channel, account.account_config)
    except MarketDataUnavailable as exc:
        raise ValueError(str(exc)) from exc
    except ImportError as exc:
        raise ValueError("当前服务未安装所选渠道的行情依赖") from exc


async def _parameters(account: AccountSnapshot, symbols: list[str]) -> dict[str, dict]:
    reply = await rpc(existing(account).stub.GetSignalParameters, pb.Symbols(symbols=symbols))
    return json.loads(reply.parameters_json)


async def signal_contract_reader(config: SignalAccountConfig, market: str) -> ContractReader | None:
    """把所选账户绑定到本轮只读回调。子进程只能提交合约代码。"""
    if config.follow_target and signal_market_descriptor(market).market == "ctp":
        return await asyncio.to_thread(product_rules.reader)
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
            raise ValueError("读取合约参数超时") from None

    return read
