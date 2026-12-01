"""为飞书通知读取与账户页面一致的最近可信资产快照。"""

from __future__ import annotations

from datetime import datetime
from typing import cast

import loguru
from sqlalchemy.ext.asyncio import AsyncSession
from sqlmodel import col, select

from axile.common.trade_channel import TradeChannel
from axile.executor.algorithms.utils.clock import clock_now
from axile.executor.ctp_notification_valuation import (
    NOTIFICATION_QUOTE_MAX_AGE_SECONDS,
    NotificationReferenceQuote,
    snapshot_reference_quotes,
)
from axile.server.asset_observations import valid_asset_snapshot_condition
from axile.server.core.db import SessionLocal
from axile.server.db.models import AccountAssetSnapshot
from axile.server.db.models.account import AccountContext
from axile.server.repositories import get_recent_account_asset_snapshots_for_accounts


async def _load_ctp_reference_quotes(session: AsyncSession, account_id: int) -> dict[str, NotificationReferenceQuote]:
    """仅扫描同账户、仍可能含有效行情的快照，并按行情时间取最新价。"""
    now = clock_now().timestamp()
    # 创建时间只缩小扫描范围；是否过期仍由合约行情时间决定。
    since = datetime.fromtimestamp(now - NOTIFICATION_QUOTE_MAX_AGE_SECONDS).replace(microsecond=0).isoformat()
    created_at = col(AccountAssetSnapshot.created_at)
    stream = await session.stream_scalars(
        select(col(AccountAssetSnapshot.assets))
        .where(
            col(AccountAssetSnapshot.account_id) == account_id, created_at >= since, valid_asset_snapshot_condition()
        )
        .order_by(created_at.desc(), col(AccountAssetSnapshot.id).desc())
        .execution_options(yield_per=32)
    )
    references: dict[str, NotificationReferenceQuote] = {}
    try:
        async for assets in stream:
            for symbol, quote in snapshot_reference_quotes(assets, now=now).items():
                previous = references.get(symbol)
                if previous is None or quote["quote_timestamp"] > previous["quote_timestamp"]:
                    references[symbol] = quote
    finally:
        await stream.close()
    return references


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
                "assets": cast("dict[str, object]", snapshot.assets),
            }
            if account.trade_channel == TradeChannel.CTP:
                try:
                    result["ctp_reference_quotes"] = await _load_ctp_reference_quotes(session, account.id)
                except Exception as exc:
                    loguru.logger.opt(exception=exc).warning("飞书通知 CTP 参考价读取失败: account_id={}", account.id)
            return result
    except Exception as exc:
        loguru.logger.opt(exception=exc).warning("飞书通知备用资产快照读取失败: account_id={}", account.id)
        return None
