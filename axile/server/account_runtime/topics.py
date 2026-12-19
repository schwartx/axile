"""低频主题直接读取账户配置、调度器和已提交的业务事实。"""

from axile.channels import get_channel
from axile.channels.rebalance_signal import SIGNAL_CHANNEL
from axile.server.account_runtime import account_pb2 as pb
from axile.server.account_runtime.replay import replay_status
from axile.server.account_runtime.transport import encode
from axile.server.asset_snapshots import latest_asset_snapshot
from axile.server.native_store import native_operation
from axile.server.target_sizing import read_account_target
from axile.server.target_weight_snapshots import (
    get_latest_account_target_snapshot,
    get_previous_account_target_snapshots,
)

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


def position_fields(position, canonicalize):
    """保留渠道合约身份和有符号净仓，供前端按品种汇总。"""
    fields = {}
    if (symbol := position.get("symbol")) and (canonical := canonicalize(symbol)) != symbol:
        fields["canonical_symbol"] = canonical
    if (net := (position.get("extra") or {}).get("net_position")) is not None:
        fields["net_position"] = net
    return fields


def _observation(snapshot, channel):
    if snapshot is None:
        return None
    assets = snapshot["assets"]
    canonicalize = get_channel(channel).canonicalize_symbol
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
            | position_fields(pos, canonicalize)
            for pos in positions
        ]
        if positions is not None
        else None,
    }


async def _target(account):
    portfolio_id = account.portfolio_id
    snapshot = await get_latest_account_target_snapshot(account.id, portfolio_id) if portfolio_id else None
    target = await read_account_target(account, snapshot)
    target["portfolio_id"] = portfolio_id
    if not snapshot:
        return target
    canonicalize = get_channel(account.trade_channel).canonicalize_symbol
    quotes = snapshot.get("reference_quotes", {})
    if account.trade_channel == "ctp" and snapshot["source"] == "manual" and snapshot["target_mode"] == "quantity":
        target["strategy_quantity"] = True
        target["quantities"] = snapshot["normalized_weights"]
    symbols = (
        set(target["weights"]) | set(target.get("quantities") or {}) | set(target.get("portfolio_closed_symbols") or [])
    )
    target["symbols"] = {
        s: key for s in symbols if (key := canonicalize(quotes[s]["symbol"] if s in quotes else s)) != s
    }
    target["reference_quote_times"] = {canonicalize(q["symbol"]): q["update_time"] for q in quotes.values()}
    closed = {canonicalize(s) for s in snapshot.get("portfolio_closed_symbols") or []}
    if closed and snapshot["normalized_weights"] == {}:
        target["previous"] = await _previous_target(account, snapshot, closed)
    return target


async def _previous_target(account, snapshot, closed):
    """全休市时提供最近完整目标，由订阅方核对当前持仓是否也全休市。"""
    canonicalize = get_channel(account.trade_channel).canonicalize_symbol
    before_id = snapshot["id"]
    while previous := await get_previous_account_target_snapshots(
        account.id, snapshot["portfolio_id"], before_id=before_id
    ):
        for candidate in previous:
            if candidate["target_mode"] != snapshot["target_mode"] or candidate.get("portfolio_closed_symbols"):
                continue
            target = await read_account_target(account, candidate)
            if target["quantities"] is not None and closed.issuperset(map(canonicalize, target["quantities"])):
                return target
        before_id = previous[-1]["id"]
    return None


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
        frame.observation_json = encode(_observation(await latest_asset_snapshot(account.id), account.trade_channel))
    elif topic == Topic.PERFORMANCE:
        follow = account.trade_channel == SIGNAL_CHANNEL and account.account_config.get("follow_target") is True
        frame.performance_json = encode(
            await native_operation("account_returns", {"account_id": account.id, "follow": follow})
        )
    elif topic == Topic.RESULT:
        frame.result_json = encode(await native_operation("last_execution", {"account_id": account.id}))
    elif topic == Topic.TARGET:
        frame.target_json = encode(await _target(account))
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
