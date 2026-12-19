"""账户出入金流水查询。"""

from fastapi import APIRouter, Query

from axile.channels import get_channel
from axile.channels.rebalance_signal import SIGNAL_CHANNEL
from axile.server.api.routes.account_cash_flows import AccountId, operation
from axile.server.api.routes.account_support import _get_account_or_404
from axile.server.asset_snapshots import latest_asset_snapshot

router = APIRouter()


@router.get("/{account_id}/cash-flows", response_model=None)
async def list_cash_flows(
    account_id: AccountId, limit: int = Query(100, ge=1, le=500), offset: int = Query(0, ge=0, le=2**63 - 1)
):
    """按账户读取流水，币种与同步能力从该账户渠道继承。"""
    account = await _get_account_or_404(account_id)
    descriptor = get_channel(str(account.trade_channel)).descriptor
    result = await operation(account_id, "list", limit=limit, offset=offset)
    currency = descriptor.currency
    if account.trade_channel == SIGNAL_CHANNEL:
        snapshot = await latest_asset_snapshot(account_id)
        currency = (snapshot or {}).get("assets", {}).get("currency") or (
            account.account_config.get("manual_assets") or {}
        ).get("currency", "")
    return {**result, "currency": currency, "sync_supported": descriptor.cash_flow_sync}
