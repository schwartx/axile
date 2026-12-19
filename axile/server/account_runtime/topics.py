"""低频主题直接读取账户配置、调度器和已提交的业务事实。"""

from axile.channels import get_channel
from axile.channels.rebalance_signal import SIGNAL_CHANNEL
from axile.server.account_runtime import account_pb2 as pb
from axile.server.account_runtime.replay import replay_status
from axile.server.account_runtime.transport import encode
from axile.server.asset_snapshots import latest_asset_snapshot
from axile.server.integrity import plan_executable_target
from axile.server.native_store import native_operation
from axile.server.target_sizing import read_account_target
from axile.server.target_weight_snapshots import get_latest_account_target_snapshot

Topic = pb.WatchRequest


def _basic(account):
    currency = get_channel(account.trade_channel).descriptor.currency
    if account.trade_channel == SIGNAL_CHANNEL:
        currency = (account.account_config.get("manual_assets") or {}).get("currency", "")
    return pb.AccountBasic(
        name=account.name,
        remark=account.remark,
        trade_channel=account.trade_channel,
        market=account.market,
        currency=str(currency),
        long_leverage=account.long_leverage,
        short_leverage=account.short_leverage,
        portfolio_id=account.portfolio_id,
        updated_at=account.updated_at,
    )


def _observation(snapshot):
    if snapshot is None:
        return None
    assets = snapshot["assets"]
    positions = assets.get("positions")
    return {
        "id": snapshot["id"],
        "created_at": snapshot["created_at"],
        "total_asset": assets.get("total_asset"),
        "available_cash": assets.get("available_cash"),
        "currency": assets.get("currency"),
        "positions_known": assets.get("positions_known"),
        "positions": [
            {field: pos[field] for field in ("symbol", "direction", "volume", "market_value") if field in pos}
            for pos in positions
        ]
        if positions is not None
        else None,
    }


async def _reconciliation(account):
    snapshot = await latest_asset_snapshot(account.id)
    latest = (
        await get_latest_account_target_snapshot(account.id, account.portfolio_id) if account.portfolio_id else None
    )
    target = await read_account_target(account, latest)
    assets = snapshot["assets"] if snapshot else {}
    positions = assets.get("positions")
    signal = account.trade_channel == SIGNAL_CHANNEL
    known = positions is not None and (not signal or assets.get("positions_known"))
    count = pending = None
    if (
        known
        and target["quantities"] is not None
        and (
            signal
            or target["target_mode"] == "quantity"
            or all(isinstance(row.get("market_value"), (int, float)) for row in positions)
        )
    ):
        count = plan_executable_target(
            positions,
            target["weights"],
            target["quantities"],
            float(assets.get("total_asset") or 0),
            target_mode=target["target_mode"],
            canonicalize_symbol=get_channel(account.trade_channel).canonicalize_symbol,
            closed_symbols=target.get("portfolio_closed_symbols", ()),
        ).off_symbol_count
    elif signal:
        pending = "target" if known else "positions"
    return pb.Reconciliation(
        off_symbol_count=count,
        pending=pending,
        target_calculated_at=target["calculated_at"],
        observation_id=snapshot["id"] if snapshot else None,
    )


async def read_topic(runtime, topic, frame):
    """一次只读取请求的主题。"""
    account = runtime.config
    if topic == Topic.BASIC:
        frame.basic.CopyFrom(_basic(account))
    elif topic == Topic.SCHEDULE:
        schedule = runtime.schedule
        frame.schedule.CopyFrom(
            pb.AccountSchedule(
                is_started=account.is_started,
                is_scheduled=schedule.cron is not None,
                next_run_time=schedule.master.isoformat() if schedule.master else None,
            )
        )
    elif topic == Topic.OBSERVATION:
        frame.observation_json = encode(_observation(await latest_asset_snapshot(account.id)))
    elif topic == Topic.PERFORMANCE:
        follow = account.trade_channel == SIGNAL_CHANNEL and account.account_config.get("follow_target") is True
        frame.performance_json = encode(
            await native_operation("account_returns", {"account_id": account.id, "follow": follow})
        )
    elif topic == Topic.RESULT:
        frame.result_json = encode(await native_operation("last_execution", {"account_id": account.id}))
    elif topic == Topic.RECONCILIATION:
        frame.reconciliation.CopyFrom(await _reconciliation(account))
    elif topic == Topic.RECORDING:
        frame.recording.CopyFrom(replay_status(runtime))
    elif topic == Topic.REPAIR:
        progress = runtime.repair
        frame.repair.CopyFrom(
            pb.RepairProgress(progress_id=progress.progress_id, done=progress.done, total=progress.total)
            if progress
            else pb.RepairProgress()
        )
    elif topic == Topic.JOURNAL:
        frame.journal_event_id = await native_operation("latest_execution_event", {"account_id": account.id})
    elif topic == Topic.FLOWS:
        frame.flow_updated_at_us = await native_operation("latest_cash_flow_change", {"account_id": account.id})
