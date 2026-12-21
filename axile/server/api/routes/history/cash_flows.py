"""账户出入金流水查询。"""

from fastapi import APIRouter, Query

from axile.brokers import get_broker_plugin
from axile.brokers.rebalance_signal import SIGNAL_BROKER
from axile.server.api.routes.account_cash_flows import AccountId, operation
from axile.server.api.routes.account_support import _get_account_or_404
from axile.server.asset_snapshots import latest_asset_snapshot

router = APIRouter()


@router.get("/{account_id}/cash-flows", response_model=None)
async def list_cash_flows(
    account_id: AccountId, limit: int = Query(100, ge=1, le=500), offset: int = Query(0, ge=0, le=2**63 - 1)
):
    """按账户读取流水，币种与同步能力从该账户交易接口继承。"""
    account = await _get_account_or_404(account_id)
    descriptor = get_broker_plugin(str(account.broker_type)).descriptor
    result = await operation(account_id, "list", limit=limit, offset=offset)
    currency = descriptor.currency
    if account.broker_type == SIGNAL_BROKER:
        snapshot = await latest_asset_snapshot(account_id)
        currency = (snapshot or {}).get("assets", {}).get("currency") or (
            account.account_config.get("manual_assets") or {}
        ).get("currency", "")
    return {**result, "currency": currency, "sync_supported": descriptor.cash_flow_sync}
