"""飞书通知备用资产查询的边界测试。"""

import asyncio
from datetime import datetime, timedelta
from types import SimpleNamespace

from axile.executor.ctp.ctp_execute import CTPExecutor
from axile.executor.models.unified_account_assets import Position, PositionDirection, UnifiedAccountAssets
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
    other_account = build_account(id=330, portfolio_id=None)
    symbols = ("IF2612", "T2612", "IC2612", "rb2701")
    current = UnifiedAccountAssets(
        available_cash=20_000,
        total_asset=100_000,
        market_value=None,
        positions=[
            Position(
                symbol=symbol,
                direction=PositionDirection.LONG,
                volume=2,
                available_volume=2,
                market_value=None,
                extra={"valuation_reason": "missing_quote", "volume_multiple": 10},
            )
            for symbol in symbols
        ],
    )

    def priced(symbol: str, price: float, quote_time: datetime) -> dict:
        return {
            "symbol": symbol,
            "direction": "多头",
            "volume": 1,
            "available_volume": 1,
            "market_value": price * 10,
            "extra": {"last_price": price, "quote_timestamp": int(quote_time.timestamp() * 1000)},
        }

    day = now - timedelta(hours=7)
    stale = now - timedelta(hours=25)
    positions = current.model_dump(mode="json")["positions"]
    snapshots = [
        (account.id, day, [priced("IF2612", 100, day), priced("rb2701", 300, day)]),
        (account.id, day + timedelta(minutes=1), [priced("T2612", 200, day)]),
        (account.id, day + timedelta(minutes=2), [priced("IF2612", 999, day - timedelta(hours=1))]),
        (account.id, day + timedelta(minutes=3), [priced("IF2612", 999, now + timedelta(minutes=1))]),
        (account.id, day + timedelta(minutes=4), [priced("IC2612", 400, stale)]),
        (account.id, now - timedelta(minutes=1), positions),
        (other_account.id, now - timedelta(minutes=1), [priced("IC2612", 999, day)]),
    ]

    async def scenario():
        async with notification_assets.SessionLocal() as session:
            session.add_all([account, other_account])
            await session.flush()
            rows = [
                AccountAssetSnapshot(
                    account_id=account_id,
                    created_at=when.isoformat(),
                    source="manual",
                    assets={
                        "total_asset": 100_000,
                        "available_cash": 20_000,
                        "market_value": None,
                        "positions": snapshot_positions,
                    },
                )
                for account_id, when, snapshot_positions in snapshots
            ]
            session.add_all(rows)
            await session.flush()
            night_snapshot_id = rows[-2].id
            await session.commit()
        return night_snapshot_id, await notification_assets.load_notification_snapshot(account)

    night_snapshot_id, snapshot = asyncio.run(scenario())
    assert snapshot is not None
    assert snapshot["id"] == night_snapshot_id
    assert snapshot["assets"]["positions"] == positions

    executor = SimpleNamespace(
        _get_ctp_session_block_reason=lambda symbol: None if symbol == "rb2701" else "CTP.SESSION.CLOSED"
    )
    notification_view = CTPExecutor._notification_valuation_assets(executor, current, snapshot)
    assert [position.market_value for position in notification_view.positions] == [2_000, 4_000, None, None]
    assert notification_view.positions[0].extra["valuation_reference"] is True
    assert notification_view.market_value is None
    assert all(position.market_value is None for position in current.positions)
