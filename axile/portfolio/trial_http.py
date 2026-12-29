"""组合试跑专用的 requests 视图，绝不修改常驻账户进程的全局模块。"""

from __future__ import annotations

import builtins
import io
import json
import os
from contextlib import suppress
from functools import lru_cache
from hashlib import sha256
from pathlib import Path
from tempfile import NamedTemporaryFile, TemporaryDirectory
from types import ModuleType

from axile.algorithms.utils.clock import clock_now_ms

_TTL = 86_400_000
_MAX_BODY = 4 * 1024 * 1024


@lru_cache(maxsize=1)
def _root() -> TemporaryDirectory:
    return TemporaryDirectory(prefix="axile-trial-")


def clear_cache(token: str) -> None:
    """删除组合各账户的临时响应，旧标识不会复用。"""
    for path in Path(_root().name).glob(sha256(token.encode()).hexdigest()[:32] + "-*.response"):
        path.unlink(missing_ok=True)


def cache_prefix(token: str, account: str) -> str:
    """只有主服务创建临时目录，子进程仅接收由服务生成的文件前缀。"""
    root = Path(_root().name)
    now = clock_now_ms()
    size = 0
    files = []
    for path in root.glob("*.response"):
        with suppress(OSError):
            stat = path.stat()
            files.append((stat.st_mtime, stat.st_size, path))
    for modified, length, path in sorted(files, reverse=True):
        size += length
        if size > 64 * 1024 * 1024 or now - modified * 1000 >= _TTL:
            with suppress(OSError):
                path.unlink()
    return str(root / f"{sha256(token.encode()).hexdigest()[:32]}-{sha256(account.encode()).hexdigest()[:32]}")


def _read(path, request, session):
    import requests

    try:
        with path.open("rb") as f:
            meta = json.loads(f.readline())
            if not 0 <= clock_now_ms() - meta["at"] < _TTL:
                return None
            response = requests.Response()
            response.headers.update(meta["headers"])
            response.encoding = meta["encoding"]
            response.reason = meta["reason"]
            response.status_code = 200
            response.raw = io.BytesIO(f.read())
            _ = response.content
            response.request = request
            response.url = request.url
            response.connection = session.get_adapter(request.url)
            return response, meta["at"]
    except (OSError, ValueError, KeyError, TypeError):
        return None


def _write(path, response, now):
    headers = {k: response.headers[k] for k in ("Content-Type", "Content-Language") if k in response.headers}
    meta = dict(at=now, headers=headers, encoding=response.encoding, reason=response.reason)
    with NamedTemporaryFile(dir=path.parent, delete_on_close=False) as f:
        f.write(json.dumps(meta).encode() + b"\n")
        f.write(response.content)
        f.close()
        os.replace(f.name, path)


def _requests_view(prefix: str, output: dict[str, str], namespace: dict[str, object]) -> ModuleType:
    import requests

    class TrialSession(requests.Session):
        _sending = False

        def send(self, request, **kwargs):
            # requests 跟随重定向时会递归调用 send，跳转后的响应同样不缓存。
            if self._sending:
                return super().send(request, **kwargs)
            self._sending = True
            try:
                return self._send_trial(request, **kwargs)
            finally:
                self._sending = False

        def _send_trial(self, request, **kwargs):
            # 仅按脚本声明的完整 URL 复用只读 POST，不能消费文件或流式请求体。
            declared = namespace.get("TRIAL_READ_ONLY_POSTS")
            cacheable = request.method == "GET" and request.body is None
            if request.method == "POST" and isinstance(declared, (list, tuple, set, frozenset)):
                cacheable = request.url in declared and isinstance(request.body, (bytes, str, type(None)))
            if (
                not cacheable
                or kwargs.get("stream", self.stream)
                or kwargs.get("cert", self.cert)
                or request.hooks.get("response")
                or not request.url
                or not request.url.startswith(("http://", "https://"))
                or "no-store" in str(request.headers.get("Cache-Control", "")).lower()
            ):
                return super().send(request, **kwargs)
            body = request.body.encode() if isinstance(request.body, str) else request.body
            identity = [
                request.method,
                request.url,
                sha256(body).hexdigest() if body is not None else None,
                sorted(request.headers.items()),
                kwargs.get("verify", self.verify),
                kwargs.get("proxies"),
            ]
            digest = sha256(json.dumps(identity, default=str, sort_keys=True).encode()).hexdigest()
            path = Path(f"{prefix}-{digest}.response")
            hit = _read(path, request, self)
            if hit:
                response, at = hit
                output["cache_hit"] = str(min(int(output.get("cache_hit") or at), at))
                return response
            response = super().send(request, **kwargs)
            if (
                response.status_code == 200
                and not response.history
                and not response.is_redirect
                and "Set-Cookie" not in response.headers
                and "no-store" not in response.headers.get("Cache-Control", "").lower()
                and len(response.content) <= _MAX_BODY
            ):
                now = clock_now_ms()
                with suppress(OSError, TypeError):
                    _write(path, response, now)
                    output["cache_saved"] = str(now)
            return response

    def request(method, url, **kwargs):
        with TrialSession() as session:
            return session.request(method, url, **kwargs)

    def get(url, params=None, **kwargs):
        return request("GET", url, params=params, **kwargs)

    def post(url, data=None, json=None, **kwargs):
        return request("POST", url, data=data, json=json, **kwargs)

    view = ModuleType("requests")
    vars(view).update(vars(requests), Session=TrialSession, session=TrialSession, get=get, post=post, request=request)
    return view


def trial_namespace(prefix: str, output: dict[str, str]) -> dict[str, object]:
    """仅替换脚本自身的 import requests，不影响 SDK、行情、交易和其它线程。"""
    view = None

    def load(name, globals=None, locals=None, fromlist=(), level=0):
        nonlocal view
        module = builtins.__import__(name, globals, locals, fromlist, level)
        if level == 0 and module.__name__ == "requests" and name.split(".")[0] == "requests":
            if view is None:
                view = _requests_view(prefix, output, namespace)
            return view
        return module

    namespace = {"__builtins__": {**vars(builtins), "__import__": load}}
    return namespace
