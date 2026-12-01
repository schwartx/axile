"""为飞书通知读取与账户页面一致的最近可信资产快照。"""

from __future__ import annotations

from datetime import timedelta

import loguru
from sqlalchemy.ext.asyncio import AsyncSession
from sqlmodel import col, select

from axile.common.trade_channel import TradeChannel
from axile.executor.algorithms.utils.clock import clock_now
from axile.server.asset_observations import valid_asset_snapshot_condition
from axile.server.core.db import SessionLocal
from axile.server.db.models.account import AccountContext
from axile.server.db.models.account_asset import AccountAssetSnapshot
from axile.server.repositories import get_recent_account_asset_snapshots_for_accounts


async def _load_ctp_valuation_history(session: AsyncSession, account_id: int) -> list[dict]:
    """读取同账户最近一天的持仓参考价，不把整份历史快照传给 worker。"""
    since = (clock_now() - timedelta(days=1)).replace(microsecond=0).isoformat()
    stream = await session.stream_scalars(
        select(col(AccountAssetSnapshot.assets)["positions"])
        .where(
            col(AccountAssetSnapshot.account_id) == account_id,
            col(AccountAssetSnapshot.created_at) >= since,
            valid_asset_snapshot_condition(),
        )
        .order_by(col(AccountAssetSnapshot.created_at).desc(), col(AccountAssetSnapshot.id).desc())
        .execution_options(yield_per=32)
    )
    history = []
    try:
        async for positions in stream:
            if not isinstance(positions, list):
                continue
            for position in positions:
                if not isinstance(position, dict) or not position.get("market_value"):
                    continue
                extra = position.get("extra")
                if isinstance(extra, dict):
                    history.append(
                        {
                            "symbol": position.get("symbol"),
                            "last_price": extra.get("last_price"),
                            "quote_timestamp": extra.get("quote_timestamp"),
                            "quote_update_time": extra.get("quote_update_time"),
                        }
                    )
    finally:
        await stream.close()
    return history


async def load_notification_snapshot(account: AccountContext) -> dict[str, object] | None:
    """仅为配置了执行通知的账户读取备用快照，查询失败不影响执行。"""
    if not account.execution_notification_code or account.id is None:
        return None
    try:
        async with SessionLocal() as session:
            grouped = await get_recent_account_asset_snapshots_for_accounts(session, [account.id], limit=1)
            snapshots = grouped.get(account.id, [])
            if not snapshots:
                return None
            snapshot = snapshots[0]
            result: dict[str, object] = {
                "id": snapshot.id,
                "created_at": snapshot.created_at,
                "assets": snapshot.assets,
            }
            if account.trade_channel == TradeChannel.CTP:
                try:
                    result["ctp_valuation_history"] = await _load_ctp_valuation_history(session, account.id)
                except Exception as exc:
                    loguru.logger.opt(exception=exc).warning("飞书通知参考价读取失败: account_id={}", account.id)
            return result
    except Exception as exc:
        loguru.logger.opt(exception=exc).warning("飞书通知备用资产快照读取失败: account_id={}", account.id)
        return None
