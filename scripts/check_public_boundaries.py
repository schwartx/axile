"""静态检查公共源码与主进程 HTTP 服务边界。"""

import ast
import re
import subprocess
import tomllib
from pathlib import Path

_DIGEST_API = "cryp" + "to"
_FORBIDDEN = re.compile("bi" + "nance|" + _DIGEST_API)


def _source_text(path, relative):
    text = path.read_bytes().decode("utf-8", errors="ignore").casefold()
    # 浏览器标准随机标识与摘要 API 不属于交易接口声明；只豁免这一明确的成员访问。
    text = re.sub(rf"\b{re.escape(_DIGEST_API)}(?=\.(?:randomuuid|subtle\.digest)\b)", "", text)
    if relative in {"ui/scripts/build-replay-heat.ts", "ui/scripts/editorOffline.ts"}:
        text = text.replace("from 'node:" + _DIGEST_API + "'", "")
    if relative in {"axile/shared/storage/Cargo.lock", "axile/shared/replay/Cargo.lock", "Cargo.lock"}:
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


def python_web_servers():
    """主进程的请求处理由 Axum 统一承接。"""
    frameworks = {"fastapi", "starlette", "uvicorn"}
    project = Path("pyproject.toml")
    for dependency in tomllib.loads(project.read_text(encoding="utf-8"))["project"]["dependencies"]:
        name = re.split(r"[^a-z0-9_.-]", dependency.casefold(), maxsplit=1)[0]
        if name in frameworks:
            yield f"{project}: Python web server dependency {name}"
    for path in Path("axile").rglob("*.py"):
        for node in ast.walk(ast.parse(path.read_text(encoding="utf-8"))):
            if isinstance(node, ast.Import):
                modules = [item.name for item in node.names]
            elif isinstance(node, ast.ImportFrom) and node.module:
                modules = [node.module]
            else:
                continue
            for module in modules:
                if module.split(".")[0] in frameworks:
                    yield f"{path}:{node.lineno}: Python web server import {module}"


if __name__ == "__main__":
    errors = [f"{path}: private broker term" for path in private_sources()]
    errors.extend(python_web_servers())
    if errors:
        raise SystemExit("\n".join(sorted(errors)))
