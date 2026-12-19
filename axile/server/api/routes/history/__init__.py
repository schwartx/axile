"""账户只读接口。"""

from fastapi import APIRouter

from axile.server.api.routes.history import (
    accounts,
    assets,
    cash_flows,
    changes,
    control_audit,
    control_policy,
    evidence,
    executions,
    notifications,
    orders,
    performance,
    portfolios,
    replay,
    schedule,
    settlements,
    signals,
)

router = APIRouter()
router.include_router(accounts.router)
router.include_router(assets.router)
router.include_router(cash_flows.router)
router.include_router(changes.router)
router.include_router(control_audit.router)
router.include_router(control_policy.router)
router.include_router(evidence.router)
router.include_router(executions.router)
router.include_router(notifications.router)
router.include_router(orders.router)
router.include_router(performance.router)
router.include_router(portfolios.router)
router.include_router(replay.router)
router.include_router(schedule.router)
router.include_router(settlements.router)
router.include_router(signals.router)
