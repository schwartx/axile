"""单服务端进程内的账户运行态互斥；等待锁时不得持有数据库事务。"""

import asyncio
from weakref import WeakValueDictionary

from axile.server.execution.receipts import busy

_locks: WeakValueDictionary[int, asyncio.Lock] = WeakValueDictionary()


def account_runtime_lock(account_id: int) -> asyncio.Lock:
    """串行化同一账户的对齐、盘前准备与删除，空闲锁自动回收。"""
    lock = _locks.get(account_id)
    if lock is None:
        lock = asyncio.Lock()
        _locks[account_id] = lock
    return lock


# 只保护主服务中的并发刷新。交易端使用账户进程的 Executor 锁。
_accounts: set[int] = set()
_portfolios: set[int] = set()


async def try_register_account_asset_refresh(account_id: int) -> bool:
    """有交易意图时让出账户，检查和占用在同一事件循环完成。"""
    if await busy(account_id) or account_id in _accounts:
        return False
    _accounts.add(account_id)
    return True


def clear_account_asset_refresh(account_id: int):
    """释放账户刷新。"""
    _accounts.discard(account_id)


async def try_register_target_refresh(portfolio_id: int, account_id: int | None) -> bool:
    """组合和关联账户都空闲时才刷新。"""
    if account_id is not None and await busy(account_id):
        return False
    if portfolio_id in _portfolios or account_id in _accounts:
        return False
    _portfolios.add(portfolio_id)
    if account_id is not None:
        _accounts.add(account_id)
    return True


def clear_target_refresh(portfolio_id: int, account_id: int | None):
    """释放组合和账户刷新。"""
    _portfolios.discard(portfolio_id)
    if account_id is not None:
        clear_account_asset_refresh(account_id)
