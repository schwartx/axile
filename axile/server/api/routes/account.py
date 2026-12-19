"""账户相关路由的聚合入口."""

from fastapi import APIRouter

from axile.server.api.routes.account_analysis import router as account_analysis_router
from axile.server.api.routes.account_cash_flows import router as account_cash_flows_router
from axile.server.api.routes.account_control_monitor_routes import router as account_control_monitor_router
from axile.server.api.routes.account_crud import router as account_crud_router
from axile.server.api.routes.account_ctp_tools import router as account_ctp_tools_router
from axile.server.api.routes.account_feishu import router as account_feishu_router
from axile.server.api.routes.account_orders import router as account_orders_router
from axile.server.api.routes.account_performance import router as account_performance_router
from axile.server.api.routes.account_rebalance import router as account_rebalance_router
from axile.server.api.routes.account_signal import router as account_signal_router
from axile.server.api.routes.history import router as history_router

router = APIRouter(prefix="/account", tags=["account"])
router.include_router(account_control_monitor_router)
router.include_router(account_crud_router)
router.include_router(account_signal_router)
router.include_router(account_ctp_tools_router)
router.include_router(account_cash_flows_router)
router.include_router(account_orders_router)
router.include_router(account_performance_router)
router.include_router(account_analysis_router)
router.include_router(account_rebalance_router)
router.include_router(account_feishu_router)
router.include_router(history_router)
