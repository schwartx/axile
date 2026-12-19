"""同一账户的连接观察、当前阶段与按分区发布的只读状态。"""

from __future__ import annotations

import asyncio
import json
import threading
from collections import Counter
from dataclasses import asdict
from hashlib import blake2b

from loguru import logger

from axile.common.serialization import to_payload
from axile.executor.algorithms.utils.clock import clock_now_ms
from axile.executor.connection_state import ConnectionObservation
from axile.server.account_orders import link_executions, merge_snapshot
from axile.server.account_runtime import account_pb2 as pb
from axile.server.account_runtime import providers
from axile.server.account_runtime.activity import read_activity
from axile.server.account_runtime.orders import cancellation_failures, order_snapshot, orders_message
from axile.server.account_runtime.transport import encode
from axile.server.connection_state import ConnectionBinding, record_connection_observation
from axile.server.db.models import now_str

PHASE_ORDER = ("triggered", "snapshot", "planning", "executing", "settling")


class AccountState:
    """连接和阶段变化唤醒同一组读者。慢流只记最后交付的版本。"""

    def __init__(self, binding: ConnectionBinding):
        self.binding = binding
        self._lock = threading.RLock()
        self._sequence = 0
        self._market: tuple[int, pb.MarketConnection | None] = (-1, None)
        self._latest: ConnectionObservation | None = None
        self._progress: dict[str, object] | None = None
        self._session: ConnectionObservation | None = None
        self._last_success_at: str | None = None
        self._last_failure: dict[str, object] | None = None
        self.loop = asyncio.get_running_loop()
        self.changed = asyncio.Event()
        self.progress = pb.Progress()
        self.revision = 0
        self.orders = pb.OrderUpdate(unavailable=True)
        self.order_key = None
        self.quota = pb.Quota()
        self.equity = pb.Equity()
        self.readers = Counter()
        self._published = asyncio.Event()

    def observe(self, observation: ConnectionObservation) -> None:
        """序列化观察来源；同一观察回放不刷新确认时间。"""
        with self._lock:
            if observation.kind == "progress":
                self._sequence += 1
                self._progress = observation.progress
                self.loop.call_soon_threadsafe(self.changed.set)
                return
            if observation == self._latest:
                return
            self._sequence += 1
            self._latest = observation
            if observation.kind == "session":
                self._session = observation
            elif (
                observation.status in {"error", "recovering"}
                and self._session is not None
                and self._session.status in {"ok", "recovering"}
            ):
                self._session = observation
            if observation.kind == "access" and observation.status == "ok":
                self._last_success_at = observation.observed_at
            if observation.status in {"error", "cooldown"}:
                self._last_failure = {
                    key: value for key, value in asdict(observation).items() if key not in {"status", "kind"}
                }
            sequence = self._sequence
            history = {"last_success_at": self._last_success_at, "last_failure": self._last_failure}
        if observation.kind == "session":
            record_connection_observation(self.binding, sequence, observation, history=history)
        self.loop.call_soon_threadsafe(self.changed.set)

    @property
    def needs_reconciliation(self) -> bool:
        """原生连接故障恢复后仍需一次真实核对，成功回调不能直接恢复会话就绪。"""
        with self._lock:
            return self._session is not None and self._session.status in {"error", "recovering"}

    def begin(self, execution_id, kind):
        """新的执行拥有独立的阶段身份。"""
        self.progress = pb.Progress(
            execution_id=execution_id,
            phase="triggered",
            changed_at=now_str(),
            status="RUNNING",
            kind=kind.value,
        )
        self.changed.set()

    def report(self, execution_id, phase):
        """从渠道线程投递阶段，所有写操作在账户事件循环内排序。"""
        self.loop.call_soon_threadsafe(self._advance, execution_id, phase)

    def _advance(self, execution_id, phase):
        if execution_id != self.progress.execution_id or phase not in PHASE_ORDER:
            return
        if PHASE_ORDER.index(phase) > PHASE_ORDER.index(self.progress.phase):
            self.progress.phase = phase
            self.progress.changed_at = now_str()
            self.changed.set()

    def finish(self, execution_id):
        """清空已结束的进度，拒绝其迟到回调。"""
        if self.progress.execution_id == execution_id:
            self.progress.Clear()
            self.progress.changed_at = now_str()
            self.changed.set()

    def connection_table(self, run_id: str, step_id: str) -> dict | None:
        """只返回同一次连接已生成的步骤表，不触发柜台查询。"""
        with self._lock:
            if not self._progress or self._progress.get("run_id") != run_id:
                return None
            return self._progress.get("tables", {}).get(step_id)

    def connection(self, runtime):
        """单次访问成功不改变会话的核对结论。"""
        with self._lock:
            session = self._session
            sequence = self._sequence
            progress = self._progress
            if progress:
                progress = {k: v for k, v in progress.items() if k != "tables"}
        if progress:
            progress = _summary(progress)
            progress["steps"] = [_summary(step) for step in progress.get("steps", [])]
        status = "disconnected" if runtime.disconnected else session.status if session else "uninitialized"
        generation, market = self._market
        if runtime.disconnected or runtime.broker is None or generation != runtime.generation:
            market = None
        elif market and clock_now_ms() - market.sampled_at_ms > 5000:
            market = None
        return pb.Connection(
            market=market,
            trading=pb.TradingConnection(
                status=status,
                session=pb.ConnectionSession(
                    status=session.status,
                    observed_at=session.observed_at,
                    message=session.message,
                    label=session.label,
                    kind=session.kind,
                    presentation_json=encode(session.presentation) if session.presentation is not None else None,
                )
                if session
                else None,
                progress_json=encode(progress) if progress is not None else None,
            ),
            ready=runtime.ready,
            needs_reconciliation=self.needs_reconciliation or bool(runtime.unresolved_orders),
            trading_day=str(getattr(runtime.broker, "_trading_day", "") or ""),
            sequence=sequence,
            sampled_at_ms=clock_now_ms(),
        )

    def _orders(self, runtime):
        executor = runtime.broker
        if executor is None or runtime.disconnected:
            self.order_key = None
            return pb.OrderUpdate(sampled_at_ms=clock_now_ms(), unavailable=True, generation=runtime.generation)
        tracked = list(getattr(executor, "_manual_cancel_observations", {}))
        failures = cancellation_failures(executor, tracked, persist=False)
        book = executor.account_orders
        key = runtime.generation, book.ledger.order_snapshot_version, failures
        if key != self.order_key:
            data = book.snapshot()
            snapshot = orders_message(runtime, data, failures)
            self.orders = pb.OrderUpdate(generation=runtime.generation, version=data["version"], snapshot=snapshot)
            self.order_key = runtime.generation, data["version"], failures
        self.orders.sampled_at_ms = clock_now_ms()
        return self.orders

    def _sample_market(self, runtime):
        generation = runtime.generation
        market = None
        try:
            read = getattr(runtime.broker, "market_data_status", None)
            if read and not runtime.disconnected:
                market = pb.MarketConnection(status=read(), sampled_at_ms=clock_now_ms())
        except Exception:
            market = pb.MarketConnection(status="unavailable", sampled_at_ms=clock_now_ms())
        self._market = generation, market

    def read_quota(self, runtime):
        """按监控器或详情请求读取当前额度。"""
        quota = providers.snapshot(runtime.account_id)
        return pb.Quota(sampled_at_ms=clock_now_ms(), control_json=encode(quota) if quota else None)

    def _observations(self, runtime, topics, equity):
        if topics - {pb.WatchRequest.ESTIMATE}:
            self._sample_market(runtime)
        if pb.WatchRequest.DETAIL in topics:
            try:
                self.quota = self.read_quota(runtime)
            except Exception:
                logger.exception("账户额度采样失败")
        if equity is not None:
            try:
                estimate = getattr(runtime.broker, "estimate_equity", None)
                value = estimate(subscribed=equity) if estimate and (not equity or runtime.ready) else None
                self.equity = pb.Equity(sampled_at_ms=clock_now_ms(), estimate_json=encode(value) if value else None)
            except Exception:
                self.equity = pb.Equity()
                logger.exception("账户权益采样失败")

    async def publish(self, runtime):
        """仅按订阅需求采样。最后一个估值读者退出时释放渠道行情。"""
        previous = set()
        next_observation = 0
        while True:
            self.changed.clear()
            topics = set(self.readers)
            equity = pb.WatchRequest.ESTIMATE
            due = self.loop.time() >= next_observation
            if topics != previous or due:
                if topics or equity in previous:
                    sample = None
                    if (equity in topics) != (equity in previous) or (due and equity in topics):
                        sample = equity in topics
                    await asyncio.to_thread(self._observations, runtime, topics, sample)
                previous = topics
                if due:
                    next_observation = self.loop.time() + 1
                if topics != self.readers.keys():
                    continue
            if not topics:
                await self.changed.wait()
                continue
            if topics.intersection((pb.WatchRequest.DETAIL, pb.WatchRequest.ORDERS)):
                try:
                    self.orders = self._orders(runtime)
                except Exception:
                    self.order_key = None
                    self.orders = pb.OrderUpdate(unavailable=True, generation=runtime.generation)
                    logger.exception("委托快照读取失败")
            self.revision += 1
            self._published.set()
            self._published = asyncio.Event()
            try:
                await asyncio.wait_for(self.changed.wait(), max(0.001, next_observation - self.loop.time()))
            except TimeoutError:
                pass

    def _execution_frame(self):
        frame = pb.Progress()
        frame.CopyFrom(self.progress)
        frame.sampled_at_ms = clock_now_ms()
        return frame

    def end_stream(self) -> None:
        """唤醒正在等下一版快照的读者。"""
        self._published.set()

    async def watch(self, runtime, request, *, include_ledger):
        """每个订阅首发当前值，此后只比较业务内容，忽略采样时钟。"""
        topics = {request.topic}
        if request.equity:
            topics.add(pb.WatchRequest.ESTIMATE)
        self.readers.update(topics)
        self.changed.set()
        revision = self.revision
        previous = None
        try:
            while not runtime.closing:
                if revision == self.revision:
                    await self._published.wait()
                    continue
                revision = self.revision
                frame = await self._frame(runtime, request, include_ledger)
                key = _content_key(frame)
                if key != previous:
                    frame.revision = revision
                    frame.reset = previous is None
                    previous = key
                    yield frame
        finally:
            self.readers -= Counter(topics)
            self.changed.set()

    async def _frame(self, runtime, request, include_ledger):
        frame = pb.AccountUpdate(account_id=self.binding.account_id, instance_id=self.binding.instance_id)
        topic = request.topic
        if topic in (pb.WatchRequest.DETAIL, pb.WatchRequest.SUMMARY):
            frame.execution.CopyFrom(self._execution_frame())
        if topic == pb.WatchRequest.DETAIL:
            frame.quota.CopyFrom(self.quota)
        if topic == pb.WatchRequest.ESTIMATE or request.equity:
            frame.equity.CopyFrom(self.equity if runtime.ready else pb.Equity())
        if include_ledger and topic != pb.WatchRequest.ESTIMATE:
            frame.connection.CopyFrom(self.connection(runtime))
            if topic != pb.WatchRequest.SUMMARY:
                await self._attach_ledger(runtime, frame, request)
        return frame

    async def _attach_ledger(self, runtime, frame, request):
        broker = runtime.broker
        if broker is not None and frame.connection.ready:
            if request.assets or request.topic == pb.WatchRequest.ASSETS:
                try:
                    assets = broker.ledger.read_assets(None, execution=None)
                except RuntimeError:
                    pass  # 未核清不能用旧快照补齐。
                else:
                    frame.assets_json = encode(display_fields(to_payload(assets, mode="json")))
            if request.HasField("activity_symbol") or request.topic == pb.WatchRequest.ACTIVITY:
                activity = read_activity(
                    runtime, broker, request.activity_symbol or None, request.activity_limit or 100
                )
                await link_executions(runtime.config, activity["orders"] + activity["ended_orders"])
                frame.activity_json = encode(display_fields(activity))

        if frame.connection.ready and request.topic in (pb.WatchRequest.ORDERS, pb.WatchRequest.DETAIL):
            snapshot = self._current_orders(runtime)
            if snapshot is not None:
                await link_executions(runtime.config, snapshot["data"])
                snapshot = display_fields(snapshot)
                frame.current_orders_json = encode(snapshot)

    def _current_orders(self, runtime):
        part = self.orders
        if (
            not part.HasField("snapshot")
            or part.unavailable
            or part.generation != runtime.generation
            or clock_now_ms() - part.sampled_at_ms > 5000
        ):
            return
        snapshot = order_snapshot(self.binding, part.snapshot)
        return merge_snapshot(snapshot, runtime.receipts)


def _content_key(frame):
    """比较时排除发送时间；不保留上一份持仓或委托载荷。"""
    stamps = [
        (item, item.sampled_at_ms)
        for item in (frame.connection, frame.connection.market, frame.execution, frame.quota, frame.equity)
        if item.sampled_at_ms
    ]
    for item, _ in stamps:
        item.sampled_at_ms = 0
    activity = frame.activity_json
    if activity:
        data = json.loads(activity)
        data.pop("sampled_at", None)
        frame.activity_json = encode(data)
    sequence = frame.connection.sequence
    if sequence:
        frame.connection.sequence = 0
    key = blake2b(frame.SerializeToString(), digest_size=16).digest()
    if sequence:
        frame.connection.sequence = sequence
    for item, stamp in stamps:
        item.sampled_at_ms = stamp
    if activity:
        frame.activity_json = activity
    return key


# 渠道原始报文不出网，只保留表格使用的展示值。
_DISPLAY = set(
    """min_volume stop_price filled_amount value percent target_volume target_value target_percent
cum_quote activate_price price_rate error_msg ord_rej_reason_detail cancel_reason status_msg exchange_trade_id
amount cost realized_pnl is_maker time_in_force reduce_only position_side price_type volume_condition time_condition
position_price position_profit margin open_cost position_cost frozen close_profit commission open_price float_profit
last_price today_volume yesterday_volume diluted_price diluted_profit open_profit unrealized_pnl liquidation_price
mark_price break_even_price initial_margin maintenance_margin isolated_margin isolated_wallet adl margin_asset
short_frozen long_frozen available_now long_yd short_yd quote_asset""".split()
)


def _fields(data):
    if not isinstance(data, dict):
        return {}
    return {k: v for k, v in data.items() if k in _DISPLAY and isinstance(v, (str, bool, int, float))}


def display_fields(value):
    """只保留可展示的渠道字段。"""
    if isinstance(value, list):
        return [display_fields(item) for item in value]
    if not isinstance(value, dict):
        return value
    result = {k: display_fields(v) for k, v in value.items() if k != "raw"}
    if value.get("raw") and isinstance(value["raw"], str):
        try:
            raw = json.loads(value["raw"])
        except ValueError:
            return result
        fields = _fields(raw)
        if isinstance(raw, dict) and "position_attributes" in raw:
            fields["position_attributes"] = _fields(raw["position_attributes"])
        if fields:
            result["raw"] = json.dumps(fields, ensure_ascii=False)
    return result


def _summary(item):
    if not (error := item.get("error")):
        return item
    return {**item, "error": {"reason_code": error.get("reason_code"), "message": "连接步骤失败"}}
