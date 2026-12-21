"""合约查询契约和独立执行器的进程内查询。服务端共享目录由 Rust 主管持有。"""

from __future__ import annotations

import os
import threading
from collections.abc import Callable, Mapping
from dataclasses import dataclass, field
from uuid import uuid4

from axile.brokers.cn_futures import catalog_year
from axile.executor.algorithms.utils.clock import clock_monotonic, get_default_clock
from axile.executor.instrument_catalog_records import Instrument, normalize_catalog_symbol

type Query = Callable[[list[str] | None, float | None], list[Instrument]]


def catalog_keys(symbols: list[str]) -> dict[str, str]:
    """在请求账户的交易时钟下统一郑商所年份别名。"""
    year = catalog_year()
    return {raw: normalize_catalog_symbol(raw, reference_year=year) for raw in symbols}


class CatalogError(RuntimeError):
    """必要资料不可用时在下单前终止执行。"""

    def __init__(
        self, message: str, reason_code: str = "CATALOG.UNAVAILABLE", *, causes: list[dict[str, str]] | None = None
    ) -> None:
        super().__init__(message)
        self.reason_code = reason_code
        self.execution_error = message
        self.causes = list(causes or [])


def catalog_deadline(timeout: float | None) -> float | None:
    """目录服务只限制本次查询的等待时间。"""
    return None if timeout is None else clock_monotonic() + timeout


def catalog_remaining(deadline: float | None) -> float | None:
    """取得一次批量查询的剩余额度；到期后不允许再开始原生请求。"""
    if deadline is None:
        return None
    remaining = deadline - clock_monotonic()
    if remaining <= 0:
        raise CatalogError("合约资料查询超时", "CATALOG.TIMEOUT")
    return remaining


@dataclass(frozen=True)
class CatalogLimits:
    """目录批次预算；未指定总预算的 CTP 执行准备保留单次响应超时。"""

    ensure: float = 15.0
    demand_source: float = 5.0
    source: float = 60.0
    refresh: float = 180.0

    @classmethod
    def from_env(cls) -> CatalogLimits:
        """配置等待完整响应的预算，与交易接口请求发送间隔分别处理。"""
        defaults = cls()
        source = float(os.getenv("AXILE_CATALOG_SOURCE_TIMEOUT", str(defaults.source)))
        refresh = float(os.getenv("AXILE_CATALOG_REFRESH_TIMEOUT", str(defaults.refresh)))
        if not 0 < source <= refresh:
            raise ValueError("合约目录预算须满足 0 < source <= refresh")
        return cls(source=source, refresh=refresh)


@dataclass(eq=False)
class _Attempt:
    deadline: float | None = None
    source_name: str = ""
    done: threading.Event = field(default_factory=threading.Event)
    rows: list[Instrument] | None = None
    error: Exception | None = None


class _LocalCatalog:
    """未连接主服务的独立执行器只向本地登录会话查询缺项。"""

    def __init__(self) -> None:
        self.limits = CatalogLimits()
        self._lock = threading.Lock()
        self._rows: dict[str, Instrument] = {}
        self._sources: dict[str, Query] = {}
        self._pending: dict[tuple[bool, str], _Attempt] = {}

    def register(self, name: str, query: Query) -> None:
        with self._lock:
            self._sources[name] = query

    def unregister(self, name: str) -> None:
        with self._lock:
            self._sources.pop(name, None)

    def _find(self, symbol: str) -> Instrument | None:
        if "." in symbol:
            row = self._rows.get(symbol)
            return row if row is not None and not row.expired() else None
        matches = [row for row in self._rows.values() if row.symbol == symbol and not row.expired()]
        if len(matches) > 1:
            raise CatalogError(f"合约代码存在交易所歧义: {symbol}", "CATALOG.AMBIGUOUS")
        return matches[0] if matches else None

    def _pending_attempt(self, symbol: str, require_specs: bool) -> _Attempt | None:
        attempt = self._pending.get((require_specs, symbol))
        now = clock_monotonic()
        if attempt is not None and (attempt.deadline is None or attempt.deadline > now):
            return attempt
        local = symbol.split(".", 1)[-1]
        matches = [
            a
            for (specs, key), a in self._pending.items()
            if specs == require_specs
            and (a.deadline is None or a.deadline > now)
            and (key == local or ("." not in symbol and key.split(".", 1)[-1] == local))
        ]
        return matches[0] if len(matches) == 1 else None

    def ensure(
        self,
        symbols: list[str],
        checkpoint: Callable[[], None] | None,
        timeout: float | None,
        *,
        require_specs: bool,
        source_name: str,
    ) -> dict[str, Instrument]:
        if timeout is None and not require_specs:
            timeout = self.limits.ensure
        deadline = catalog_deadline(timeout)
        keys = catalog_keys(symbols)
        while True:
            with self._lock:
                current = {raw: self._find(key) for raw, key in keys.items()}
                if require_specs:
                    current = {raw: row if row is not None and row.has_specs else None for raw, row in current.items()}
                if all(row is not None for row in current.values()):
                    return {raw: row for raw, row in current.items() if row is not None}
                missing = list(dict.fromkeys(keys[raw] for raw, row in current.items() if row is None))
                fresh, waits = [], []
                batch = _Attempt(deadline=deadline, source_name=source_name)
                for symbol in missing:
                    attempt = self._pending_attempt(symbol, require_specs)
                    if attempt is None:
                        self._pending[require_specs, symbol] = attempt = batch
                        fresh.append(symbol)
                    waits.append(attempt)
                if fresh:
                    threading.Thread(
                        target=self._fill,
                        args=(fresh, batch, require_specs),
                        daemon=True,
                        name="instrument-demand",
                    ).start()
            for attempt in dict.fromkeys(waits):
                while not attempt.done.is_set():
                    if checkpoint is not None:
                        checkpoint()
                    remaining = 0.05 if deadline is None else deadline - clock_monotonic()
                    if remaining <= 0:
                        raise CatalogError("等待合约资料超时", "CATALOG.TIMEOUT")
                    get_default_clock().event_wait(attempt.done, min(0.05, remaining))
                if checkpoint is not None:
                    checkpoint()
                catalog_remaining(deadline)
                # 成功的静态资料可跨账户复用，其他会话失败时仍由本账户补齐。
                if attempt.error is not None and attempt.source_name == source_name:
                    raise attempt.error
            catalog_remaining(deadline)

    def _call(self, query: Query, symbols: list[str] | None, timeout: float | None) -> list[Instrument]:
        attempt = _Attempt()
        deadline = catalog_deadline(timeout)

        def invoke() -> None:
            try:
                attempt.rows = query(symbols, timeout)
            except Exception as exc:
                attempt.error = exc
            finally:
                attempt.done.set()

        threading.Thread(target=invoke, daemon=True, name="instrument-source").start()
        while not attempt.done.is_set():
            remaining = catalog_remaining(deadline)
            get_default_clock().event_wait(attempt.done, 0.05 if remaining is None else min(0.05, remaining))
            with self._lock:
                if query not in self._sources.values():
                    raise CatalogError("合约查询来源已退出")
        catalog_remaining(deadline)
        if attempt.error is not None:
            raise attempt.error
        return attempt.rows or []

    def _fill(self, symbols: list[str], attempt: _Attempt, require_specs: bool) -> None:
        try:
            with self._lock:
                query = self._sources.get(attempt.source_name)
            if query is None:
                raise CatalogError("合约查询来源已退出")
            remaining = catalog_remaining(attempt.deadline)
            timeout = None if remaining is None else min(remaining, self.limits.demand_source)
            rows = self._call(query, symbols, timeout)
            for row in rows:
                row.validate(require_specs=require_specs)
            for symbol in symbols:
                matches = [r for r in rows if symbol in {r.key, r.symbol}]
                if not matches:
                    raise CatalogError(f"合约资料不存在: {symbol}", "CATALOG.NOT_FOUND")
                if any(row != matches[0] for row in matches[1:]):
                    raise CatalogError(f"合约代码存在交易所歧义: {symbol}", "CATALOG.AMBIGUOUS")
            with self._lock:
                if self._sources.get(attempt.source_name) is not query:
                    raise CatalogError("合约查询来源已退出")
                catalog_remaining(attempt.deadline)
                for row in rows:
                    current = self._rows.get(row.key)
                    if row.has_specs or current is None or not current.has_specs:
                        self._rows[row.key] = row
        except Exception as exc:
            attempt.error = exc
        finally:
            with self._lock:
                for symbol in symbols:
                    if self._pending.get((require_specs, symbol)) is attempt:
                        del self._pending[require_specs, symbol]
            attempt.done.set()


_LOCAL = _LocalCatalog()


class LocalInstrumentCatalogProvider:
    """独立执行器共用进程级缓存，每个会话有独立的来源身份。"""

    def __init__(self) -> None:
        self.owner = uuid4().hex

    def bind(self, query: Query) -> None:
        """登录完成后注册查询能力。"""
        _LOCAL.register(self.owner, query)

    def ensure(
        self,
        symbols: list[str],
        checkpoint: Callable[[], None] | None = None,
        timeout: float | None = None,
        *,
        require_specs: bool = False,
    ) -> Mapping[str, Instrument]:
        """仅请求必要资料。"""
        return _LOCAL.ensure(symbols, checkpoint, timeout, require_specs=require_specs, source_name=self.owner)

    def close(self) -> None:
        """注销来源。"""
        _LOCAL.unregister(self.owner)
