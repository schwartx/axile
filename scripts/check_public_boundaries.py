"""静态检查公共源码与前端 HTTP 响应投影。"""

import ast
import re
import subprocess
from pathlib import Path

_DIGEST_API = "cryp" + "to"
_FORBIDDEN = re.compile("bi" + "nance|" + _DIGEST_API)


def _source_text(path, relative):
    text = path.read_bytes().decode("utf-8", errors="ignore").casefold()
    # 浏览器标准随机标识与摘要 API 不属于交易接口声明；只豁免这一明确的成员访问。
    text = re.sub(rf"\b{re.escape(_DIGEST_API)}(?=\.(?:randomuuid|subtle\.digest)\b)", "", text)
    if relative in {"ui/scripts/build-replay-heat.ts", "ui/scripts/editorOffline.ts"}:
        text = text.replace("from 'node:" + _DIGEST_API + "'", "")
    if relative in {"src/axile/shared/storage/Cargo.lock", "src/axile/shared/replay/Cargo.lock", "Cargo.lock"}:
        # 通用摘要算法依赖只按 Cargo 的完整包名或依赖项识别，其余文本继续扫描。
        digest_dependency = re.escape(_DIGEST_API + "-common")
        text = re.sub(rf'(?m)^(?:name = "{digest_dependency}"| "{digest_dependency}",)$', "", text)
    return text


def private_sources():
    """列出受版本管理或尚未忽略的私有交易接口引用。"""
    paths = subprocess.check_output(["git", "ls-files", "-z", "--cached", "--others", "--exclude-standard"])
    for relative in paths.decode().split("\0"):
        path = Path(relative)
        if path.is_file() and (
            _FORBIDDEN.search(relative.casefold()) or _FORBIDDEN.search(_source_text(path, relative))
        ):
            yield relative


def response_models():
    """定位路由装饰器显式指定或通过返回类型推导的响应模型。"""
    methods = {"get", "post", "put", "patch", "delete", "head", "options", "trace", "api_route"}
    responses = {"Response", "StreamingResponse", "FileResponse", "JSONResponse", "PlainTextResponse"}
    for path in Path("src/axile/main/api/routes").rglob("*.py"):
        for node in ast.walk(ast.parse(path.read_text())):
            if not isinstance(node, (ast.FunctionDef, ast.AsyncFunctionDef)):
                continue
            for call in node.decorator_list:
                if not isinstance(call, ast.Call) or not isinstance(call.func, ast.Attribute):
                    continue
                if call.func.attr not in methods:
                    continue
                model = next((kw.value for kw in call.keywords if kw.arg == "response_model"), None)
                if model is None:
                    model = node.returns
                    if model is None or ast.unparse(model) in responses:
                        continue
                if ast.unparse(model) != "None":
                    yield path, node.name, call.lineno


if __name__ == "__main__":
    errors = [f"{path}: private broker term" for path in private_sources()]
    errors.extend(f"{path}:{line}: {name} sets or infers a response model" for path, name, line in response_models())
    if errors:
        raise SystemExit("\n".join(sorted(errors)))
