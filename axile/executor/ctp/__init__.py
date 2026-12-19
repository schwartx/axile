"""组装 CTP Broker 和账户执行流程。"""

from contextlib import contextmanager, nullcontext

from axile.common.trade_channel import TradeChannel
from axile.executor.ctp.options import OptionActionRecord, OptionActionStatus, OptionActionType
from axile.executor.order_submission_context import get_order_submission_context, validate_order_submission
from axile.executor.quota import dispatch, quota_wait_budget
from axile.executor.termination_cleanup import cleanup_query_allowed

__all__ = ["create_executor", "OptionActionRecord", "OptionActionStatus", "OptionActionType"]


def create_executor(account_config):
    """创建尚未连接的 CTP 账户。"""
    from functools import partial

    from axile.executor.connection_state import connection_monitor
    from axile.executor.core import Executor
    from axile.executor.ctp import settlement
    from axile.executor.ctp.broker import CTPBroker

    executor = Executor(
        TradeChannel("ctp"),
        account_config,
    )
    executor._startup_trades = []
    executor._validation_catalog = False
    executor.attach_broker(
        CTPBroker(
            account_config,
            dispatch_request=partial(_dispatch_request, executor),
            checkpoint=partial(_checkpoint, executor),
            connection=connection_monitor(executor),
            logger=executor.logger,
            on_order=partial(settlement.on_order, executor),
            on_trade=partial(settlement.on_trade, executor),
            on_quote=executor.on_quote,
            on_connection=partial(on_connection, executor),
            on_account_change=executor.invalidate_assets,
        ),
        read_account=settlement.get_account_assets,
        value_account=settlement.estimate_equity,
        book_trade=settlement.record_trade,
        initial_query=settlement.load_initial_assets,
        initial_account=settlement.initial_account_assets,
        execution_query=settlement.read_execution_assets,
    )
    return executor


def _checkpoint(executor):
    controller = executor.controller
    if controller is not None and not cleanup_query_allowed(controller):
        controller.checkpoint(executor.ledger)


def _catalog_control(executor, catalog):
    resident = getattr(executor, "resident_quota", None)
    return resident.catalog(executor.broker._catalog_checkpoint) if catalog and resident else nullcontext()


def _require_new_order_ready(executor, symbol=None):
    """未归属成交只阻止新增委托，不阻止健康会话撤销已知订单。"""
    from axile.executor.ctp.errors import CtpRequestError, CtpSessionRecoveryRequired

    executor.broker._require_session_ready()
    controller = executor.controller
    if controller is not None:
        controller.checkpoint(executor.ledger)
    context = get_order_submission_context() or {}
    bound = context.get("execution_id")
    try:
        executor.ledger.require_order_session(bound or executor.execution_context.get("execution_id"), bool(bound))
    except ValueError as exc:
        raise CtpRequestError(f"CTP {exc}") from exc
    except RuntimeError as exc:
        raise CtpSessionRecoveryRequired("本轮持仓账本失效，禁止新单") from exc
    if symbol:
        executor.broker._require_session_ready(symbol)


def on_connection(executor, state, reason=""):
    """只处理会话变化对账户的影响。"""
    from axile.executor.ctp import settlement

    if state == "synchronized":
        if executor._validation_catalog:
            from axile.executor.ctp.connection_validation import reconcile_sample

            reconcile_sample(executor)
        else:
            executor._instrument_provider.bind(executor.broker.query_catalog, channel="ctp")
    elif state == "ready":
        for row in executor._startup_trades:
            settlement._hold_trade(executor, row)
        executor._startup_trades.clear()
    elif state == "catalog_progress":
        executor._instrument_provider.progress(reason)
    elif state == "disconnected":
        executor.trading_disconnected(reason)
    else:
        settlement._session_changed(executor, state)


def _dispatch_request(executor, name, req, rid, send, scope, symbol, action, deadline):
    """在账户侧安排额度和报撤单持久化，原生请求由 Broker 发送。"""
    from axile.executor.ctp import settlement

    def invoke():
        guard = executor.get_control_session()

        @contextmanager
        def checked():
            with scope:
                if name in {"ReqOrderInsert", "ReqExecOrderInsert", "ReqOptionSelfCloseInsert"}:
                    _require_new_order_ready(executor, str(req.InstrumentID))
                if name == "ReqOrderAction":
                    validate_order_submission()
                settlement._link_control_request(executor, guard, rid, name, req)
                if name == "ReqOrderInsert":
                    validate_order_submission()
                    settlement._before_insert(
                        executor,
                        str(req.InstrumentID),
                        executor.broker._submitted_order_id(req),
                        req.VolumeTotalOriginal,
                    )
                elif name in {"ReqExecOrderInsert", "ReqOptionSelfCloseInsert"}:
                    executor.invalidate_assets()
                yield

        if name == "ReqOrderInsert":
            code = settlement._record_order(executor, name, req, rid, guard, send, send_scope=checked())
        else:
            with checked():
                code = (
                    settlement._record_order(executor, name, req, rid, guard, send)
                    if name == "ReqOrderAction"
                    else send()
                )
        if code == 0:
            return code, ""
        with executor.broker._lock:
            key = (
                (str(req.InstrumentID), executor.broker._submitted_order_id(req)) if name == "ReqOrderInsert" else None
            )
            settlement._request_rejected(executor, key, code)
        settlement._control_request_result(executor, rid, "broker_sync_rejected", {"return_code": code})
        policy = getattr(guard, "policy", None)
        preset = getattr(policy, "preset_key", "unknown")
        waited_ms, wait_hits = guard.current_wait() if guard is not None else (0, ())
        return code, (
            f"生效 preset={preset}，group=ctp_td_global，rule={','.join(wait_hits) or '当前有效规则'}，已等待={waited_ms}ms；"
        )

    if name == "ReqOrderInsert":
        return invoke()

    def run():
        return dispatch(
            executor,
            name,
            invoke,
            symbol=symbol,
            metadata={"option_action": action.value} if action is not None else None,
        )

    if not name.startswith("ReqQry"):
        return run()
    state = executor.broker._catalog_query_state
    with (
        _catalog_control(executor, getattr(state, "active", False)),
        quota_wait_budget(deadline, getattr(state, "deadline", None), getattr(state, "fee_deadline", None)),
    ):
        return run()
