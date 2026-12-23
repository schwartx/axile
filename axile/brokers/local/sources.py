"""信号服务按需读取合约参数。私有参数只通过来源账户进程查询。"""

from collections.abc import Mapping

from axile.brokers import BrokerDescriptor, get_broker_plugin
from axile.brokers.local.signal import SignalAccountConfig, SignalQuoteSource
from axile.shared.db.models.account import Account
from axile.shared.market import CN_FUTURES, CN_STOCK
from axile.shared.repositories import get_account


async def _source(account_id: int, broker_type: str) -> Account:
    account = await get_account(account_id)
    if account is None or account.archived_at is not None or account.broker_type != broker_type:
        raise ValueError("来源账户不存在、已归档或交易接口不匹配，请重新选择")
    return account


def parameter_account_id(config: SignalAccountConfig, descriptor: BrokerDescriptor) -> int | None:
    """国内期货用本地品种规则，股票无需合约参数。"""
    if descriptor.market in (CN_STOCK, CN_FUTURES):
        return None
    if config.follow_account_id is None:
        raise ValueError("请选择合约参数账户")
    if not get_broker_plugin(descriptor.broker_type).signal_parameters:
        raise ValueError("该市场不支持从账户读取合约参数")
    return config.follow_account_id


async def validate_signal_sources(config: SignalAccountConfig, descriptor: BrokerDescriptor) -> None:
    """保存时核对引用，使用时仍按最新账户配置读取。"""
    source = config.quote_source
    if source.kind == "ctp" and source.account_id is not None:
        await _source(source.account_id, "ctp")
    if (account_id := parameter_account_id(config, descriptor)) is not None:
        await _source(account_id, descriptor.broker_type)


async def signal_market_config(source: SignalQuoteSource, follow_account_id: int | None = None) -> Mapping[str, object]:
    """只提取行情凭据，交易账户配置不传给组合进程。"""
    if source.kind == "ctp" and source.account_id is not None:
        from axile.shared._native import _core

        account = await _source(source.account_id, "ctp")
        fields = get_broker_plugin("ctp").market_fields
        if not fields:
            raise ValueError("CTP 尚未声明行情字段")
        return _core.ctp_market_config({k: account.account_config.get(k) for k in fields})
    if source.kind in ("ctp", "tq"):
        return source.futures_config()
    if source.kind == "gm":
        return source.gm_values()
    if source.kind == "broker" and follow_account_id is not None:
        account = await _source(follow_account_id, source.broker_type)
        fields = get_broker_plugin(source.broker_type).market_fields
        if fields is None:
            raise ValueError("该交易接口尚未接入独立行情")
        return {key: account.account_config[key] for key in fields if key in account.account_config}
    return {}
