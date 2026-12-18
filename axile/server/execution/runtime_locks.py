"""主服务中账户资产和组合刷新占位。"""

from axile.server.execution.receipts import busy

# 只保护主服务中的并发刷新。交易端使用账户进程的 Executor 锁。
_accounts: set[int] = set()
_portfolios: set[int] = set()


async def try_register_account_asset_refresh(account_id: int) -> bool:
    """有交易意图时让出账户，检查和占用在同一事件循环完成。"""
    return await _try_register_refresh(account_id)


def clear_account_asset_refresh(account_id: int):
    """释放账户刷新。"""
    _accounts.discard(account_id)


async def try_register_target_refresh(portfolio_id: int, account_id: int | None) -> bool:
    """组合和关联账户都空闲时才刷新。"""
    return await _try_register_refresh(account_id, portfolio_id)


async def _try_register_refresh(account_id: int | None, portfolio_id: int | None = None) -> bool:
    if account_id is not None and await busy(account_id):
        return False
    if portfolio_id in _portfolios or account_id in _accounts:
        return False
    if portfolio_id is not None:
        _portfolios.add(portfolio_id)
    if account_id is not None:
        _accounts.add(account_id)
    return True


def clear_target_refresh(portfolio_id: int, account_id: int | None):
    """释放组合和账户刷新。"""
    _portfolios.discard(portfolio_id)
    if account_id is not None:
        clear_account_asset_refresh(account_id)
