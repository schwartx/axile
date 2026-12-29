"""仅供构建安装包或显式离线定位。依赖 Python 标准库，运行时不加载。"""

from __future__ import annotations

import ast
import ctypes
import hashlib
import json
import mmap
import re
import runpy
import struct
from functools import cache
from pathlib import Path
from typing import Any

# The native compiler emits a fixed-size, self-identifying type signature for
# each linked call. No developer labels, symbol table or paths are required.
_SIGNATURE = struct.Struct("<8sIB31B")
_MAGIC = b"AX4SIG\xaa\xfd"
_SCALARS = "01234567abcdefgh"  # second half permits AXTRACE4 null
_SECRET = re.compile(r"password|passwd|api_?key|signature|secret|token|listen_?key|authorization", re.I)
_FIELD = re.compile(r"[A-Za-z_]\w*")
_NUMBER = r"(?:[iu](?:8|16|32|64|128|size)|f(?:32|64))"
_CAST = re.compile(rf"\bas\s+{_NUMBER}\b|\b{_NUMBER}\s*::\s*(?:try_)?from\b|\b(?:static|reinterpret)_cast\s*<")
_REF = re.compile(r"\{(\w+)}")
_SITE = re.compile(r"\b(trace!|AX_TRACE)\s*\(")
_NOTE = re.compile(r"(?://|#) @(trace|summary|recovered) (.+)")
_LITERAL = re.compile(r"""[\s&(]*(?:[+-]?\s*\d|(?:true|false|None|nullptr)\b|(?:br?|r)?#*["'])""")
Site = dict[str, Any]


def fingerprint(root: Path, files: list[str]) -> str:
    """与 Rust 模块使用同一份显式输入清单，路径仅参与构建，不写入发行包。"""
    digest = hashlib.sha256()
    for name in files:
        digest.update(name.encode() + b"\0")
        digest.update((root / name).read_bytes())
    return digest.hexdigest()[:32]


def _groups(path: Path) -> dict[str, dict[str, str]]:
    def unique(items):
        result = dict(items)
        if len(result) != len(items):
            raise ValueError(f"Duplicate Trace translation in {path}")
        return result

    return json.loads(path.read_text(encoding="utf-8"), object_pairs_hook=unique)


def _native_id(path: str, line: int, column: int) -> int:
    # Keep in sync with axile-trace-site. C++17 provides only the line number.
    value = 2166136261
    for byte in "/".join(Path(path).parts[-2:]).encode():
        value = ((value ^ byte) * 16777619) & 0xFFFFFFFF
    return (((value ^ line) * 16777619) & 0xFFFFFFFF) ^ column


def _signatures(artifacts: list[Path]) -> dict[int, str]:
    layouts = {}
    for artifact in artifacts:
        with artifact.open("rb") as fp, mmap.mmap(fp.fileno(), 0, access=mmap.ACCESS_READ) as data:
            start = 0
            while (idx := data.find(_MAGIC, start)) >= 0:
                _, key, size, *tags = _SIGNATURE.unpack_from(data, idx)
                if not key or size > 31 or any(tags[size:]) or any(t >= len(_SCALARS) for t in tags):
                    raise ValueError(f"Invalid native Trace signature at {artifact.name}+{idx}")
                types = "".join(_SCALARS[t] for t in tags[:size])
                if layouts.setdefault(key, types) != types:
                    raise ValueError(f"Multiple signatures for one Trace site {key}")
                start = idx + _SIGNATURE.size
    return layouts


def _fields(raw: str) -> tuple[list[str], str]:
    """Read named scalar expressions. Commas inside calls/strings are not fields."""
    start = depth = 0
    fields = []
    # Restricted surface. We never evaluate source or try to infer its Rust type.
    for token in re.finditer(r'"(?:[^"\\]|\\.)*"|[\[\](){};,]', raw):
        symbol = token[0]
        if symbol in ("(", "[", "{"):
            depth += 1
        elif symbol in (")", "]", "}"):
            if depth == 0:
                if symbol != ")":
                    raise ValueError("Invalid Trace delimiters")
                if raw[start : token.start()].strip():
                    fields.append(raw[start : token.start()].strip())
                return fields, raw[: token.start()]
            depth -= 1
        elif symbol == "," and depth == 0:
            fields.append(raw[start : token.start()].strip())
            start = token.end()
    raise ValueError("Unterminated trace site")


def _names(fields: list[str], cpp: bool) -> list[str]:
    expressions = set()
    for field in fields:
        # Strip quoted protocol keys, not call arguments. A literal inside
        # a conversion or closure is just as ambiguous as a top-level one.
        value = field.split("=", 1)[-1].strip() if not cpp else field
        expression = re.sub(r'"(?:[^"\\]|\\.)*"', '""', value)
        if _CAST.search(expression):
            raise ValueError(f"Trace derives scalar types. Pass the original value in {field}")
        if re.search(r"\b\d|\b(?:true|false|nullptr)\b", expression):
            raise ValueError(f"Use a named fact instead of a literal or numeric position in {field}")
        if (
            not cpp
            and "=" in field
            and re.fullmatch(r"[&*]?(?:\w+\.)*" + re.escape(field.partition("=")[0].strip()), value)
        ):
            raise ValueError(f"Trace already infers the field name in {field}")
        if re.search(r"\b(?:if|match|then_some)\b", expression):
            raise ValueError(f"Trace the chosen branch or its existing result in {field}")
        if value in expressions:
            raise ValueError(f"Repeated Trace value in {field}")
        expressions.add(value)
        defaults = re.finditer(r"\b(?:Some|unwrap_or|map_or)\s*\(|\|\s*\w+\s*\|", value)
        if _LITERAL.match(value) or any(_LITERAL.match(value, match.end()) for match in defaults):
            raise ValueError(f"Use an observed Trace value or annotate the branch: {field}")
    if cpp:
        names = [field.rsplit(".", 1)[-1] for field in fields]
    else:
        names = []
        for arg in fields:
            if selected := re.fullmatch(r"\w+\(\w+\)\s*\{(.*)}", arg, re.S):
                names.extend(k.strip() for k in selected[1].split(",") if k.strip())
            else:
                label, equal, _ = arg.partition("=")
                names.append(label.strip() if equal else arg.rsplit(".", 1)[-1])
    if len(names) != len(set(names)) or len(names) > 31 or any(not _FIELD.fullmatch(n) for n in names):
        raise ValueError(f"Invalid or duplicate field in {names}")
    return names


def _rule(site: Site, names: list[str], test: str, text: str) -> None:
    def resolve(name: str) -> tuple[int, str]:
        if name not in names:
            raise ValueError(f"Unknown Trace field {name!r} in {site['source']}")
        if names.count(name) != 1:
            raise ValueError(f"Ambiguous Trace field {name!r}")
        index = names.index(name)
        tag = site["types"][index]
        if tag in "07ah":
            raise ValueError(f"Field {name} cannot be displayed")
        return index, tag if tag == "*" else str(_SCALARS.index(tag) % 8)

    rule: Site = {}
    if text.startswith(("@summary ", "@recovered ")):
        kind, text = text[1:].split(" ", 1)
        rule[kind] = True
    if (
        not text
        or len(text) > 192
        or _SECRET.search(text)
        or "://" in text
        or any(c in _REF.sub("", text) for c in "{}\t\r\n")
    ):
        raise ValueError(f"Invalid production message {text!r}")
    rule["text"] = _REF.sub(lambda ref: "{" + str(resolve(ref[1])[0]) + "}", text)
    if test.endswith("?"):
        name = test[:-1]
        index, _ = resolve(name)
        if site["types"][index] not in "*abcdefgh":
            raise ValueError(f"Trace field {name} is never null")
        rule["when"] = [index, None]
    elif test != "*":
        name, expected = test.split("=", 1)
        index, tag = resolve(name)
        if not expected or tag == "1" and expected not in {"true", "false"}:
            raise ValueError(f"Invalid condition {test}")
        if tag in "23":
            n = int(expected)
            if str(n) != expected or not ((0 <= n < 2**64) if tag == "2" else (-(2**63) <= n < 2**63)):
                raise ValueError(f"Invalid integer {expected}")
        if tag in "45":
            raise ValueError("Compare approximate numeric values at the originating decision")
        rule["when"] = [index, expected]
    rules = site.setdefault("rules", [])
    if any(
        "when" not in other
        or other["when"] == rule.get("when")
        or ("when" in rule and other["when"] == [rule["when"][0], None])
        for other in rules
    ):
        raise ValueError(f"Unreachable rule {test}")
    rules.append(rule)


def _annotate(site: Site, names: list[str], note: str, groups: dict[str, dict[str, str]], used: set[str]) -> None:
    match = _NOTE.fullmatch(note.strip())
    if not match:
        return
    kind, text = match.groups()
    if len(text) > 64:
        raise ValueError(f"Keep inline Trace notes short. Use a module translation at {site['source']}")
    if kind == "trace" and text.startswith("$"):
        key = text[1:]
        if key not in groups or not groups[key]:
            raise ValueError(f"Missing business translation {key}")
        used.add(key)
        for test, label in groups[key].items():
            _rule(site, names, test, label)
    else:
        _rule(site, names, "*", text if kind == "trace" else f"@{kind} {text}")


def _native_sites(sources: dict[str, str], groups: dict[str, dict[str, str]], artifacts: list[Path]) -> dict[int, Site]:
    layouts = _signatures(artifacts)
    sites = {}
    used: set[str] = set()
    for name, text in sources.items():
        lines = text.splitlines()
        notes = {i for i, line in enumerate(lines, 1) if _NOTE.fullmatch(line.strip())}
        for call in _SITE.finditer(text):
            line = text.count("\n", 0, call.start()) + 1
            prefix = text[text.rfind("\n", 0, call.start()) + 1 : call.start()]
            if "//" in prefix or prefix.endswith("$crate::") or prefix.lstrip().startswith("#define"):
                continue
            cpp = call[1] == "AX_TRACE"
            col = 0 if cpp else len(prefix) + 1
            key = _native_id(name, line, col)
            fields, raw = _fields(text[call.end() :])
            names = _names(fields, cpp)
            location = f"{name}:{line}:{col}"
            if _SECRET.search(raw) or re.search(r"\b(?:headers|config|body|url|stack|traceback)\b|\.to_string\(", raw):
                raise ValueError(f"{location} unsafe Trace argument")
            if not key or key in sites:
                raise ValueError(f"{location} conflicts with Trace site {key} {sites.get(key)}")
            types = layouts.get(key, "*" * len(names))
            if len(types) != len(names):
                raise ValueError(f"{location} native Trace signature mismatch")
            site = {"types": types, "source": f"{location} trace({', '.join(names)})"}
            if line > 1 and line - 1 in notes:
                notes.remove(line - 1)
                _annotate(site, names, lines[line - 2], groups, used)
            sites[key] = site
        if notes:
            raise ValueError(f"{name}: annotations without adjacent sites {sorted(notes)}")
    if set(groups) != used:
        raise ValueError(f"Unused business translation {set(groups) - used}")
    if artifacts and set(sites) != set(layouts):
        missing = [site["source"] for key, site in sites.items() if key not in layouts]
        raise ValueError(f"Missing signatures {missing}, unexpected {set(layouts) - set(sites)}")
    return sites


def _trace_names(tree: ast.Module, name: str) -> set[str]:
    """Use the actual imported/bound names. A new alias must not silently drop a module."""
    binds: set[str] = set()
    calls: set[str] = set()
    modules = {"axile.trace"}
    for node in ast.walk(tree):
        if isinstance(node, ast.Import):
            modules.update(item.asname for item in node.names if item.name == "axile.trace" and item.asname)
        elif isinstance(node, ast.ImportFrom) and node.module == "axile":
            modules.update(item.asname or item.name for item in node.names if item.name == "trace")
        elif isinstance(node, ast.ImportFrom) and node.module == "axile.trace":
            for item in node.names:
                if item.name == "bind":
                    binds.add(item.asname or item.name)
                elif item.name == "trace":
                    calls.add(item.asname or item.name)
                elif item.name == "*":
                    raise ValueError(f"{name}: import Trace explicitly")
    factory = binds | {f"{module}.bind" for module in modules}
    parents = {stmt.value: stmt for stmt in tree.body if isinstance(stmt, ast.Assign)}
    for rhs in ast.walk(tree):
        if not isinstance(rhs, ast.Call) or not isinstance(rhs.func, (ast.Name, ast.Attribute)):
            continue
        if ast.unparse(rhs.func) not in factory:
            continue
        statement = parents.get(rhs)
        if (
            statement is None
            or len(statement.targets) != 1
            or not isinstance(statement.targets[0], ast.Name)
            or len(rhs.args) != 1
            or not isinstance(rhs.args[0], ast.Name)
            or rhs.args[0].id != "__file__"
            or rhs.keywords
        ):
            raise ValueError(f"{name}:{rhs.lineno} bind the current file once at module scope")
        calls.add(statement.targets[0].id)
    if binds and not calls:
        raise ValueError(f"{name}: missing module Trace binding")
    return calls | {f"{module}.trace" for module in modules}


def _python_field(arg: ast.expr) -> str:
    if isinstance(arg, ast.Attribute):
        return arg.attr
    if isinstance(arg, ast.Subscript) and isinstance(arg.slice, ast.Constant) and isinstance(arg.slice.value, str):
        return arg.slice.value
    if (
        isinstance(arg, ast.Call)
        and isinstance(arg.func, ast.Attribute)
        and arg.func.attr == "get"
        and arg.args
        and isinstance(arg.args[0], ast.Constant)
        and isinstance(arg.args[0].value, str)
    ):
        return arg.args[0].value
    return ast.unparse(arg)


@cache
def _python_api() -> dict[str, Any]:
    # Share the position encoding and build identity with the Python writer.
    return runpy.run_path(str(Path(__file__).parents[1] / "trace.py"))


def _python_fact(arg: ast.expr) -> bool:
    """Keep scalar observations and optional values. No position, coercion or invented result."""
    if isinstance(arg, (ast.Constant, ast.JoinedStr, ast.Dict, ast.List, ast.Tuple)):
        return False
    for part in ast.walk(arg):
        if isinstance(part, ast.Constant) and isinstance(part.value, (int, float)):
            return False
        if isinstance(part, (ast.IfExp, ast.BoolOp)):
            branches = (part.body, part.orelse) if isinstance(part, ast.IfExp) else part.values
            if any(
                isinstance(value, ast.JoinedStr) or (isinstance(value, ast.Constant) and value.value is not None)
                for value in branches
            ):
                return False
        if (
            isinstance(part, ast.Call)
            and isinstance(part.func, ast.Name)
            and part.func.id in {"bool", "float", "int", "native_number", "native_text"}
        ):
            return False
    return True


def _python_sites(path: Path, name: str) -> dict[int, Site]:
    source = path.read_text(encoding="utf-8")
    lines = source.splitlines()
    translations = path.with_suffix(".trace.json")
    groups = _groups(translations) if translations.exists() else {}
    used: set[str] = set()
    notes = {i for i, line in enumerate(lines, 1) if _NOTE.fullmatch(line.strip())}
    sites = {}
    tree = ast.parse(source, str(path))
    calls = _trace_names(tree, name)
    for node in ast.walk(tree):
        if (
            not isinstance(node, ast.Call)
            or not isinstance(node.func, (ast.Name, ast.Attribute))
            or ast.unparse(node.func) not in calls
        ):
            continue
        if node.keywords or len(node.args) > 31 or any(isinstance(arg, ast.Starred) for arg in node.args):
            raise ValueError(f"{name}:{node.lineno} unsupported dynamic Trace arguments")
        key = _python_api()["_site"](node.lineno, node.col_offset)
        if key in sites:
            raise ValueError(f"{name}:{node.lineno} invalid Trace position")
        args = ", ".join(ast.unparse(arg) for arg in node.args)
        if not all(_python_fact(arg) for arg in node.args):
            raise ValueError(f"{name}:{node.lineno} record actual scalar facts, not labels, codes or objects")
        fields = [_python_field(arg) for arg in node.args]
        if len(set(fields)) != len(fields):
            raise ValueError(f"{name}:{node.lineno} duplicate Trace field")
        if _SECRET.search(args) or re.search(
            r"sys\.exception\(|\b(?:str|repr|format)\(|\b(?:headers|config|body|url|stack|traceback)\b", args
        ):
            raise ValueError(f"{name}:{node.lineno} unsafe Trace argument")
        site = {"types": "*" * len(node.args), "source": f"{name}:{node.lineno}:{node.col_offset} trace({args})"}
        comment = lines[node.lineno - 2].strip() if node.lineno > 1 else ""
        if comment == "# @traceback":
            if fields != ["exception_id", "index", "total", "fragment"]:
                raise ValueError(f"{name}:{node.lineno} invalid Python traceback layout")
            site.update(types="3336", python_exception=True)
        if node.lineno - 1 in notes:
            notes.remove(node.lineno - 1)
            _annotate(site, fields, comment, groups, used)
        sites[key] = site
    if notes:
        raise ValueError(f"{name}: annotations without adjacent sites {sorted(notes)}")
    if set(groups) != used:
        raise ValueError(f"{name}: unused business translation {set(groups) - used}")
    return sites


class Maps:
    """每个构建仅一份映射。开发者映射不能被生产端加载。"""

    def __init__(self, directory: Path, *, source: bool = False, only: set[str] | None = None) -> None:
        self.directory = directory
        self.source = source
        self.only = only
        self.files: dict[str, str] = {}

    def _put(self, build: str, sites: dict[int, Site]) -> None:
        if self.only is not None and build not in self.only:
            return
        if not self.source:
            sites = {
                key: {k: v for k, v in site.items() if k in {"types", "rules", "python_exception"}}
                for key, site in sites.items()
            }
        data = {"version": 1, "build": build, "sites": sites}
        self.directory.mkdir(parents=True, exist_ok=True)
        path = self.directory / f"{build}.json"
        encoded = json.dumps(data, ensure_ascii=False, separators=(",", ":"), sort_keys=True).encode()
        if path.exists() and path.read_bytes() != encoded:
            raise ValueError(f"Conflicting Trace map {build}. Use separate production and source directories.")
        path.write_bytes(encoded)
        self.files[str(path)] = f"share/axile/trace/{path.name}"

    def native(
        self,
        root: Path,
        *,
        prefix: str = "",
        inputs: Path | None = None,
        identity: str | None = None,
        library: Path | None = None,
        artifacts: tuple[Path, ...] = (),
    ) -> str:
        """检查原生站点的声明、产物版本和二进制布局。"""
        names = (inputs or root / "trace-inputs.txt").read_text(encoding="utf-8").splitlines()
        build = fingerprint(root, names)
        if identity is not None and build != identity:
            raise ValueError(f"Binary {identity} does not match {build}")
        if self.only is not None and build not in self.only:
            return build
        sources = {
            prefix + n: (root / n).read_text(encoding="utf-8") for n in names if n.endswith((".rs", ".cpp", ".hpp"))
        }
        groups = _groups(root / "trace-business.json") if "trace-business.json" in names else {}
        if library:
            if _installed(library) != build:
                raise ValueError(f"Trace build does not match {library}")
            artifacts = (*artifacts, library)
        if not artifacts and not self.source:
            raise ValueError(f"Missing native artifacts for Trace build {build}")
        sites = _native_sites(sources, groups, list(artifacts))
        self._put(build, sites)
        return build

    def python(self, root: Path) -> None:
        """仅收集使用 Trace 入口的 Python 模块。"""
        identity = _python_api()["_source_build"]
        for path in sorted(root.rglob("*.py")):
            raw = path.read_bytes()
            if b"trace" not in raw and not re.search(rb"^\s*# @(?:summary|recovered) ", raw, re.M):
                continue
            sites = _python_sites(path, path.relative_to(root.parent).as_posix())
            if sites:
                key, build = identity(path, raw)
                if self.only is not None and build not in self.only:
                    continue
                self._put(build, sites)
                # The authoring table is not packaged. A single build id is
                # enough to distinguish a translation-only revision at import.
                if not self.source and build != key:
                    stamp = self.directory / key
                    if stamp.exists() and stamp.read_text(encoding="ascii") != build:
                        raise ValueError(f"Conflicting translation versions for {path.name}")
                    stamp.write_text(build, encoding="ascii")
                    self.files[str(stamp)] = f"share/axile/builds/{key}"


def _installed(path: Path) -> str:
    """Verify the optional Trace link and the exact broker build."""

    class Slice(ctypes.Structure):
        _fields_ = [("data", ctypes.c_void_p), ("size", ctypes.c_size_t)]

    lib = ctypes.CDLL(str(path.resolve()))
    identity = lib.axile_broker_trace_build_v1
    identity.restype = Slice
    digest = identity()
    if digest.size != 32:
        raise ValueError("Invalid Trace module identity")
    if not getattr(lib, "axile_broker_trace_link_v1", None):
        raise ValueError("Missing broker trace hook")
    return ctypes.string_at(digest.data, 32).decode("ascii")
