"""常驻 worker 中试跑数据不可泄漏到实盘，也不能跨认证身份复用。"""

import json
from unittest.mock import Mock

import requests
from requests.adapters import HTTPAdapter

from axile.server.context import Context
from axile.server.portfolio_function import calculate_portfolio_target

_CODE = """
from requests import get

def calculate_portfolio(context):
    response = get("https://example.invalid/weights", headers={"Authorization": "user-a"})
    return response.json()
"""


def _reply(value: int):
    response = requests.Response()
    response.status_code = 200
    response._content = json.dumps({"c2703": value / 10}).encode()
    return response


def test_trial_cache_is_local_to_the_script_and_identity(tmp_path, monkeypatch):
    send = Mock(side_effect=[_reply(1), _reply(2), _reply(3)])
    monkeypatch.setattr(HTTPAdapter, "send", send)
    prefix = str(tmp_path / "trial")
    context = Context(None)
    calculate_portfolio_target(_CODE, context, cache_prefix=prefix, output={})
    hit = calculate_portfolio_target(_CODE + "\n# edit", context, cache_prefix=prefix, output={})
    other = calculate_portfolio_target(_CODE.replace("user-a", "user-b"), context, cache_prefix=prefix, output={})
    live = calculate_portfolio_target(_CODE, context)
    assert hit.targets == {"c2703": 0.1}
    assert other.targets == {"c2703": 0.2}
    assert live.targets == {"c2703": 0.3}
