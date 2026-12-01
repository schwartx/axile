"""飞书通知备用资产查询的边界测试。"""

import asyncio
from datetime import datetime, timedelta
from types import SimpleNamespace

from axile.executor.ctp.ctp_execute import CTPExecutor
from axile.executor.models.unified_account_assets import UnifiedAccountAssets
from axile.server.db.models import AccountAssetSnapshot
from axile.server.execution import notification_assets
from tests.unit.server._execution_test_support import build_account


def test_load_notification_snapshot_uses_shared_query(monkeypatch) -> None:
    """仅配置通知函数的账户读取页面同源快照，并保留 ID 与时间。"""
    calls: list[tuple[list[int], int]] = []

    class FakeSession:
        async def __aenter__(self):
            return self

        async def __aexit__(self, *_args):
            return False

    async def fake_query(_session, account_ids, *, limit):
        calls.append((account_ids, limit))
        return {7: [SimpleNamespace(id=42, created_at="2026-09-23 11:19", assets={"total_asset": 1000})]}

    monkeypatch.setattr(notification_assets, "SessionLocal", FakeSession)
    monkeypatch.setattr(notification_assets, "get_recent_account_asset_snapshots_for_accounts", fake_query)
    account = SimpleNamespace(id=7, trade_channel="gm", execution_notification_code="def notify(context): pass")
    result = asyncio.run(notification_assets.load_notification_snapshot(account))
    assert result == {"id": 42, "created_at": "2026-09-23 11:19", "assets": {"total_asset": 1000}}
    assert calls == [([7], 1)]
    assert (
        asyncio.run(
            notification_assets.load_notification_snapshot(SimpleNamespace(id=7, execution_notification_code=None))
        )
        is None
    )
    assert calls == [([7], 1)]


def test_load_notification_snapshot_failure_does_not_block(monkeypatch) -> None:
    """备用查询异常时继续执行，不把读取故障升级为交易故障。"""

    class FailingSession:
        async def __aenter__(self):
            raise RuntimeError("database unavailable")

        async def __aexit__(self, *_args):
            return False

    monkeypatch.setattr(notification_assets, "SessionLocal", FailingSession)
    result = asyncio.run(
        notification_assets.load_notification_snapshot(
            SimpleNamespace(id=7, execution_notification_code="def notify(context): pass")
        )
    )
    assert result is None


def test_ctp_notification_looks_past_unpriced_night_snapshot(monkeypatch) -> None:
    now = datetime(2026, 11, 30, 21, 30)
    monkeypatch.setattr("axile.executor.ctp.ctp_execute.clock_now", lambda: now)
    monkeypatch.setattr(notification_assets, "clock_now", lambda: now)
    account = build_account(id=329, portfolio_id=None, execution_notification_code="def notify(context): pass")
    position = {
        "symbol": "IF2612",
        "direction": "多头",
        "volume": 2,
        "available_volume": 2,
        "market_value": None,
        "extra": {"valuation_reason": "missing_quote", "volume_multiple": 10},
    }
    night = {"available_cash": 20_000, "total_asset": 100_000, "market_value": None, "positions": [position]}
    day = now - timedelta(hours=7)

    async def scenario():
        async with notification_assets.SessionLocal() as session:
            session.add(account)
            await session.flush()
            for when, price, quote_time in ((day, 100, day), (now, 999, now + timedelta(seconds=1)), (now, None, now)):
                assets = night
                if price is not None:
                    priced = {
                        **position,
                        "volume": 1,
                        "available_volume": 1,
                        "market_value": price * 10,
                        "extra": {"last_price": price, "quote_timestamp": int(quote_time.timestamp() * 1000)},
                    }
                    assets = {**night, "market_value": price * 10, "positions": [priced]}
                session.add(
                    AccountAssetSnapshot(
                        account_id=account.id, created_at=when.isoformat(), source="manual", assets=assets
                    )
                )
            await session.commit()
        return await notification_assets.load_notification_snapshot(account)

    snapshot = asyncio.run(scenario())
    assert snapshot is not None
    assert snapshot["assets"] == night
    current = UnifiedAccountAssets.model_validate(night)
    executor = SimpleNamespace(_get_ctp_session_block_reason=lambda _: "CTP.SESSION.CLOSED")
    notification_view = CTPExecutor._notification_valuation_assets(executor, current, snapshot)
    assert notification_view.market_value == 2_000
    assert notification_view.positions[0].extra["valuation_reference"] is True
    assert current.market_value is None
