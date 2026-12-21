"""Check test-only source in Axile. Run from the repository root."""

import argparse
import ast
import collections
import io
import json
import os
import re
import subprocess
import sys
import tempfile
import tokenize
import tomllib
from pathlib import Path

import tree_sitter_rust
import tree_sitter_typescript
from tree_sitter import Language, Parser

RULES = tomllib.loads(Path("pyproject.toml").read_text())["tool"]["test-quality"]
RUST = Parser(Language(tree_sitter_rust.language()))
PY_BRANCHES = (ast.If, ast.For, ast.AsyncFor, ast.While, ast.ExceptHandler, ast.Match, ast.IfExp)
RS_BRANCHES = {"if_expression", "for_expression", "loop_expression", "while_expression", "match_expression"}


def git(*args):
    """Read tracked source without switching branches."""
    return subprocess.check_output(["git", *args])


def depth(node, children, is_branch):
    """Count the deepest chain of control flow constructs."""
    return int(is_branch(node)) + max((depth(child, children, is_branch) for child in children(node)), default=0)


def effective(lines, first, last):
    """Count code lines in an inclusive range."""
    return sum(n in lines for n in range(first, last + 1))


def python_metrics(source, costs):
    """Combine token ranges and Ruff complexity with pytest-specific checks."""
    tree = ast.parse(source)
    lines = set()
    for token in tokenize.generate_tokens(io.StringIO(source).readline):
        if token.type != tokenize.COMMENT and token.string.strip():
            lines.update(range(token.start[0], token.end[0] + 1))
    statements = [
        n.lineno
        for n in ast.walk(tree)
        if isinstance(n, ast.stmt) and not isinstance(n, (ast.FunctionDef, ast.AsyncFunctionDef, ast.ClassDef))
    ]
    yield "<file>", 1, {"file-lines": len(lines), "packed-statements": len(statements) - len(set(statements))}
    aliases = {a.asname: a.name for a in ast.walk(tree) if isinstance(a, ast.alias) and a.asname}
    funcs = (ast.FunctionDef, ast.AsyncFunctionDef)
    for parent in ast.walk(tree):
        if not isinstance(parent, (ast.Module, ast.ClassDef, *funcs)):
            continue
        for f in parent.body:
            if not isinstance(f, funcs):
                continue
            name = f.name if parent is tree else f"{parent.name}.{f.name}"
            kind = "test" if f.name.startswith("test_") else "helper"
            start = min([f.lineno] + [d.lineno for d in f.decorator_list])
            args = f.args
            params = [*args.posonlyargs, *args.args, *args.kwonlyargs, args.vararg, args.kwarg]
            metrics = {
                kind + "-lines": effective(lines, start, f.end_lineno),
                "parameters": sum(a is not None and a.arg not in ("self", "cls") for a in params),
                "complexity": costs.get(f.lineno, 1),
                "nesting": depth(f, ast.iter_child_nodes, lambda n: isinstance(n, PY_BRANCHES)),
            }
            nodes = list(ast.walk(f))
            calls = [ast.unparse(n.func) for n in nodes if isinstance(n, ast.Call)]
            mock_calls = [aliases.get(c, c) for c in calls]
            metrics.update(
                mocks=sum(
                    c.split(".")[-1] in {"Mock", "MagicMock", "AsyncMock", "patch", "create_autospec"}
                    or c.endswith("patch.object")
                    for c in mock_calls
                ),
                patches=sum(
                    c.startswith("monkeypatch.")
                    and c.split(".")[-1] in {"setattr", "delattr", "setitem", "delitem", "setenv", "delenv"}
                    for c in calls
                ),
                assertions=sum(isinstance(n, ast.Assert) for n in nodes),
                calls=set(calls),
            )
            metrics["boolean-ops"] = max(
                (
                    sum(len(b.values) - 1 for b in ast.walk(n) if isinstance(b, ast.BoolOp))
                    for n in nodes
                    if isinstance(n, ast.BoolOp)
                ),
                default=0,
            )
            expressions = (ast.ListComp, ast.DictComp, ast.SetComp, ast.GeneratorExp, ast.IfExp)
            metrics["nested-expression"] = any(
                len(getattr(n, "generators", [])) > 1
                or any(child is not n and isinstance(child, expressions) for child in ast.walk(n))
                for n in nodes
                if isinstance(n, expressions)
            )
            if kind == "test":
                metrics["definitions"] = sum(n is not f and isinstance(n, (*funcs, ast.ClassDef)) for n in nodes)
                cases = 1
                for dec in f.decorator_list:
                    if not isinstance(dec, ast.Call) or not ast.unparse(dec.func).endswith("parametrize"):
                        continue
                    values = (
                        dec.args[1]
                        if len(dec.args) > 1
                        else next((kw.value for kw in dec.keywords if kw.arg == "argvalues"), None)
                    )
                    if isinstance(values, (ast.List, ast.Tuple)) and not any(
                        isinstance(x, ast.Starred) for x in values.elts
                    ):
                        cases *= len(values.elts)
                    else:
                        metrics["dynamic-cases"] = 1
                metrics["cases"] = cases
            yield name, f.lineno, metrics


def tree_checks(nodes):
    """Collect direct calls, assertions and mocks from Rust or TypeScript."""
    calls = [n.child_by_field_name("function").text.decode() for n in nodes if n.type == "call_expression"]
    statements = [
        n.start_point.row
        for n in nodes
        if n.type in {"expression_statement", "let_declaration", "lexical_declaration", "return_statement"}
    ]
    return {
        "packed-statements": len(statements) - len(set(statements)),
        "calls": set(calls),
        "assertions": calls.count("expect")
        + sum(n.type == "macro_invocation" and n.text.startswith(b"assert") for n in nodes),
        "mocks": sum(c in {"mock", "spyOn", "vi.fn", "jest.fn", "vi.spyOn", "jest.spyOn"} for c in calls),
    }


def walk(node):
    """Visit named syntax nodes in source order."""
    yield node
    for child in node.named_children:
        yield from walk(child)


def test_context(node):
    """Return the attribute start, test-only scope and test entry flag."""
    attrs = []
    prev = node.prev_named_sibling
    while prev and prev.type in ("attribute_item", "line_comment", "block_comment"):
        if prev.type == "attribute_item":
            attrs.append(re.sub(rb"\s+", b"", prev.text))
        prev = prev.prev_named_sibling
    start = prev.next_named_sibling if prev else node.parent.named_children[0]
    test = any(re.fullmatch(rb"#\[(?:\w+::)*test(?:\(.*\))?\]", a) for a in attrs)
    guarded = any(
        a == b"#[cfg(test)]" or (a.startswith(b"#[cfg(all(") and re.search(rb"[(,]test[,)]", a)) for a in attrs
    )
    return start.start_point.row + 1 if attrs else node.start_point.row + 1, bool(test or guarded), test


def rust_files(files):
    """Resolve external test modules and their descendants."""
    files = list(files)
    trees = {}
    external = {p for p in files if "tests" in p.parts}
    modules = []
    for path in files:
        root = RUST.parse(path.read_bytes()).root_node
        if root.has_error:
            raise ValueError(f"{path}: Rust syntax error")
        trees[path] = root
        for n in walk(root):
            if n.type != "mod_item" or n.child_by_field_name("body"):
                continue
            name = n.child_by_field_name("name").text.decode()
            base = path.parent if path.stem in ("lib", "main", "mod") else path.with_suffix("")
            start, guarded, _ = test_context(n)
            parent = n.parent
            while parent:
                if parent.type == "mod_item":
                    guarded |= test_context(parent)[1]
                    base = base / parent.child_by_field_name("name").text.decode()
                parent = parent.parent
            attrs = b"\n".join(root.text.splitlines()[start - 1 : n.start_point.row + 1])
            alt = re.search(rb'#\[path\s*=\s*"([^"]+)"', attrs)
            targets = {path.parent / alt[1].decode()} if alt else {base / (name + ".rs"), base / name / "mod.rs"}
            modules.append((path, guarded, targets))
    previous = -1
    while len(external) != previous:
        previous = len(external)
        for path, guarded, targets in modules:
            if guarded or path in external:
                external.update(targets)
    for path, root in trees.items():
        yield path, root, path in external


def rust_metrics(root, external, rows):
    """Measure the union of test-only regions within one Rust file."""
    if external:
        rows.update(range(1, len(root.text.splitlines()) + 1))
    functions = []
    macros = []
    for n in walk(root):
        if (
            n.type not in ("attribute_item", "source_file", "line_comment", "block_comment")
            and n.prev_named_sibling
            and n.prev_named_sibling.type in ("attribute_item", "line_comment", "block_comment")
        ):
            start, guarded, _ = test_context(n)
            if guarded:
                rows.update(range(start, n.end_point.row + 2))
        if n.type == "function_item":
            functions.append(n)
        if (
            n.type == "macro_invocation"
            and n.parent.type in {"source_file", "declaration_list", "expression_statement"}
            and n.start_point.row + 1 in rows
            and (n.parent.type != "expression_statement" or n.parent.parent.type != "block")
        ):
            macros.append(n.start_point.row + 1)
    lines = rows & code_lines(root) if rows else set()
    yield "<file>", 1, {"file-lines": len(lines), "physical": len(rows)}
    for line in macros:
        yield f"macro@{line}", line, {"unexpanded": 1}
    for f in functions:
        if f.start_point.row + 1 not in rows:
            continue
        start, _, test = test_context(f)
        kind = "test" if test else "helper"
        nodes = list(walk(f))
        cost = 1
        for n in nodes:
            if n.type == "match_expression":
                cost += max(0, sum(c.type == "match_arm" for c in n.child_by_field_name("body").named_children) - 1)
            elif n.type in RS_BRANCHES:
                cost += 1
            elif n.type == "binary_expression":
                cost += n.child_by_field_name("operator").text in (b"&&", b"||")
            elif n.type == "match_pattern":
                cost += n.child_by_field_name("condition") is not None
        m = {
            **tree_checks(nodes),
            "macro-control": sum(
                c.type in {"if", "match", "while", "loop", "for", "fn", "struct", "enum"}
                for t in nodes
                if t.type == "token_tree"
                for c in t.children
            ),
            "boolean-ops": max(
                (
                    sum(c.type in ("&&", "||") for t in walk(n) if t.type == "token_tree" for c in t.children)
                    for n in nodes
                    if n.type == "macro_invocation"
                ),
                default=0,
            ),
            kind + "-lines": effective(lines, start, f.end_point.row + 1),
            "complexity": cost,
            "parameters": sum(c.type == "parameter" for c in f.child_by_field_name("parameters").named_children),
            "nesting": depth(f, lambda n: n.named_children, lambda n: n.type in RS_BRANCHES),
        }
        if test:
            m["definitions"] = sum(
                n != f and n.type in {"function_item", "struct_item", "enum_item", "type_item"} for n in nodes
            )
        parent = f.parent
        name = f.child_by_field_name("name").text.decode()
        while parent:
            if parent.type in {"mod_item", "impl_item"}:
                scope = parent.child_by_field_name("name") or parent.child_by_field_name("type")
                name = scope.text.decode() + "::" + name
            parent = parent.parent
        yield name, start, m


UI_FILE = re.compile(
    r"^ui/scripts/(verify-|.*-oracle\.)|(^|/)(__tests__|tests?|__mocks__|fixtures?|test-utils|test-support)/|"
    r"\.(test|spec|fixture|mock|e2e)\.|test(fixtures?|helpers?|utils?)\.",
    re.I,
)
UI_BRANCHES = {
    "if_statement",
    "for_statement",
    "for_in_statement",
    "while_statement",
    "do_statement",
    "switch_statement",
    "catch_clause",
    "ternary_expression",
}
UI_FUNCTIONS = {"function_declaration", "function_expression", "arrow_function", "method_definition"}
TS = Parser(Language(tree_sitter_typescript.language_typescript()))
TSX = Parser(Language(tree_sitter_typescript.language_tsx()))


def ui_metrics(path):
    """Measure test callbacks and their helpers using the TypeScript grammar."""
    source = path.read_bytes()
    tree = (TSX if path.suffix in (".tsx", ".jsx") else TS).parse(source).root_node
    if tree.has_error:
        raise ValueError(f"{path}: UI syntax error")
    lines = code_lines(tree)
    yield "<file>", 1, {"ui-file-lines": len(lines)}
    for f in walk(tree):
        if f.type not in UI_FUNCTIONS:
            continue
        parent = f.parent
        name = f.child_by_field_name("name") or parent.child_by_field_name("name")
        kind = "helper"
        cases = 1
        start = f.start_point.row + 1
        last = f.end_point.row + 1
        if parent.type == "arguments" and parent.parent.type == "call_expression":
            call = parent.parent
            if re.match(rb"^(?:test|it)\b", call.child_by_field_name("function").text):
                kind = "test"
                start, last = call.start_point.row + 1, call.end_point.row + 1
                name = parent.named_children[0]
                callee = call.child_by_field_name("function")
                if callee.type == "call_expression" and b".each" in callee.text:
                    values = callee.child_by_field_name("arguments").named_children[0]
                    cases = (
                        len(values.named_children)
                        if values.type == "array" and not any(n.type == "spread_element" for n in values.named_children)
                        else None
                    )
        elif parent.type == "variable_declarator":
            start = parent.start_point.row + 1
        cost = 1
        for n in walk(f):
            if n.type in UI_BRANCHES - {"switch_statement"} or n.type == "switch_case":
                cost += 1
            elif n.type == "binary_expression":
                cost += n.child_by_field_name("operator").text in (b"&&", b"||", b"??")
        yield (
            name.text.decode() if name else f"callback@{start}",
            start,
            {
                "cases": cases or 0,
                "dynamic-cases": cases is None,
                "ui-" + kind + "-lines": effective(lines, start, last),
                "ui-complexity": cost,
                "ui-parameters": len(f.child_by_field_name("parameters").named_children)
                if f.child_by_field_name("parameters")
                else 1,
                **tree_checks(list(walk(f))),
                "definitions": sum(
                    n != f and n.type in {"function_declaration", "class_declaration", "method_definition"}
                    for n in walk(f)
                )
                if kind == "test"
                else 0,
                "ui-nesting": depth(f, lambda n: n.named_children, lambda n: n.type in UI_BRANCHES),
            },
        )


def code_lines(root):
    """Include code sharing a line with comments."""
    lines = set()
    for node in walk(root):
        if node.type in {"line_comment", "block_comment", "comment"}:
            continue
        for token in node.children:
            if not token.is_named or not token.child_count and not token.type.endswith("comment"):
                lines.update(range(token.start_point.row + 1, token.end_point.row + 2))
    return lines


def is_source(path):
    """Select source for the temporary snapshot."""
    if "fixtures" in path.parts or "testdata" in path.parts:
        return path.suffix != ".md"
    if path.parts[0] == "ui":
        return path.suffix in {".js", ".ts", ".tsx", ".jsx", ".mjs", ".mts"}
    return path.suffix in {".py", ".rs"}


def scan(root, audit=None):
    """Measure both dedicated files and tests embedded in Rust sources."""
    metrics = {}
    totals = collections.Counter()

    def count(lines, kind):
        if audit is None:
            return
        code = [line.strip() for line in lines if line.strip()]
        audit[kind].update(code)
        if kind != "production":
            audit["blocks"].update(tuple(code[i : i + 15]) for i in range(len(code) - 14))

    for sample in root.rglob("*"):
        if (
            sample.is_file()
            and sample.suffix in {".json", ".sql", ".csv", ".bin"}
            and ("fixtures" in sample.parts or "testdata" in sample.parts)
        ):
            totals["data"] += sample.stat().st_size
    # PR 基线可能仍使用迁移前的双目录布局。
    source = root / "src/axile"
    python_root, rust_root = (source, source) if source.exists() else (root / "axile", root / "rust")
    if audit is not None:
        for p in python_root.rglob("*.py"):
            count(p.read_bytes().splitlines(), "production")

    def record(path, name, line, values, region=None):
        key = str(path.relative_to(root)), name
        if key in metrics:
            key = (key[0], f"{name}@{line}")
        if name == "<file>" and (region is None or region):
            values["long-lines"] = sum(
                len(s) > RULES["line-warning"] and (region is None or i in region)
                for i, s in enumerate(path.read_text().splitlines(), 1)
            )
        metrics[key] = (line, values)

    py = list((root / "tests").rglob("*.py"))
    costs = collections.defaultdict(dict)
    if py:
        r = subprocess.run(
            [
                str(Path(sys.executable).parent / "ruff"),
                "check",
                "--isolated",
                "--ignore-noqa",
                "--no-cache",
                "--select",
                "C901",
                "--config",
                "lint.mccabe.max-complexity=1",
                "--output-format",
                "json",
                str(root / "tests"),
            ],
            stdout=subprocess.PIPE,
            check=False,
        )
        if r.returncode > 1:
            r.check_returncode()
        for item in json.loads(r.stdout):
            costs[Path(item["filename"])][item["location"]["row"]] = int(item["message"].split("(")[-1].split()[0])
    for p in py:
        data = p.read_text()
        count(data.encode().splitlines(), "python")
        totals["python"] += len(data.splitlines())
        for name, line, m in python_metrics(data, costs[p]):
            record(p, name, line, m)
    for p, tree, ext in rust_files(rust_root.rglob("*.rs")):
        rows = set()
        for name, line, m in rust_metrics(tree, ext, rows):
            totals["rust"] += m.pop("physical", 0)
            record(p, name, line, m, rows)
        if audit is not None:
            lines = tree.text.splitlines()
            count([line for i, line in enumerate(lines, 1) if i in rows], "rust")
            count([line for i, line in enumerate(lines, 1) if i not in rows], "production")
    for p in (root / "ui").rglob("*"):
        if not p.is_file() or p.suffix not in {".js", ".ts", ".tsx", ".jsx", ".mjs", ".mts"}:
            continue
        if UI_FILE.search(str(p.relative_to(root))) or b"bun:test" in p.read_bytes():
            count(p.read_bytes().splitlines(), "ui")
            totals["ui"] += len(p.read_bytes().splitlines())
            for name, line, m in ui_metrics(p):
                record(p, name, line, m)
        else:
            count(p.read_bytes().splitlines(), "production")
    return totals, metrics


def snapshot(root, rev=None):
    """Use identical parsers on the base and local source."""
    paths = ["tests", "src", "ui", "axile", "rust"]
    if rev:
        entries = git("ls-tree", "-r", "-z", rev, "--", *paths).split(b"\0")
        blobs = {}
        for entry in entries:
            if not entry:
                continue
            meta, path = entry.split(b"\t", 1)
            if is_source(Path(path.decode())):
                blobs[path.decode()] = meta.split()[2]
        raw = subprocess.run(
            ["git", "cat-file", "--batch"], input=b"\n".join(blobs.values()) + b"\n", stdout=subprocess.PIPE, check=True
        )
        stream = io.BytesIO(raw.stdout)
        for filename in blobs:
            path = root / filename
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(stream.read(int(stream.readline().split()[-1])))
            stream.read(1)
    else:
        for entry in git("ls-files", "--cached", "--others", "--exclude-standard", "-z", "--", *paths).split(b"\0"):
            p = Path(entry.decode())
            if p.parts and is_source(p) and p.is_file():
                (root / p).parent.mkdir(parents=True, exist_ok=True)
                (root / p).write_bytes(p.read_bytes())
    audit = collections.defaultdict(collections.Counter)
    totals, metrics = scan(root, audit)
    return totals, metrics, audit


def main():
    """Select the common ancestor for incremental checks."""
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("--base")
    cli.add_argument("--report", action="store_true")
    args = cli.parse_args()
    before, old = {}, {}
    with tempfile.TemporaryDirectory() as folder:
        if args.base:
            rev = git("merge-base", args.base, "HEAD").decode().strip()
            before, old, previous = snapshot(Path(folder) / "base", rev)
        totals, current, latest = snapshot(Path(folder) / "head")
    if args.base:
        added = {k: (latest[k] - previous[k]).total() for k in ("python", "rust", "ui", "production")}
        production = added.pop("production")
        if production and sum(added.values()) > production / 2:
            print(f"::warning::Added test lines {sum(added.values())} exceed half of production additions {production}")
        if any(n > max(1, previous["blocks"][block]) for block, n in latest["blocks"].items()):
            print("::warning::New duplicate blocks of at least 15 test lines")
        if added["ui"]:
            print("::warning::Review frontend-only risk for added UI test lines")
        base_rules = (
            tomllib.loads(git("show", rev + ":pyproject.toml").decode()).get("tool", {}).get("test-quality", {})
        )
        if base_rules and any(k not in RULES or RULES[k] > v for k, v in base_rules.items()):
            cli.error("Test limits were relaxed or removed. Review policy changes separately.")
        if (
            git("diff", "--name-only", rev, "--", "scripts/check_test_quality.py", ".github/workflows/code-quality.yml")
            or base_rules != RULES
        ):
            print("::warning::Review Test Quality implementation and limits independently")
    return compare(args, before, old, totals, current)


def inventory(metrics, lang):
    """Report physical files, test definitions and effective code lines."""
    directory = {"rust": ("src/axile/", "rust/"), "python": "tests/", "ui": "ui/"}[lang]
    files = tests = effective_lines = 0
    for (file, name), (_, m) in metrics.items():
        if not file.startswith(directory):
            continue
        lines = m.get("file-lines", m.get("ui-file-lines", 0))
        files += name == "<file>" and (lang != "rust" or lines > 0)
        tests += "test-lines" in m or "ui-test-lines" in m
        effective_lines += lines
    return f"{files} files, {tests} tests, {effective_lines} effective lines"


def compare(args, before, old, totals, current):
    """Enforce all limits, including unchanged tests."""
    failures = []
    summary = [f"Static fixture bytes: {totals['data']} (delta {totals['data'] - before.get('data', 0):+})"]
    for lang in ("python", "rust", "ui"):
        value = totals[lang]
        limit = RULES[lang + "-limit"]
        previous = before.get(lang, 0)
        label = f"{lang}: {value} lines, limit {limit}"
        if lang + "-target" in RULES:
            label += f", target {RULES[lang + '-target']}"
        label += " " + inventory(current, lang)
        if args.base:
            label += f" (base {previous} lines, {inventory(old, lang)})"
            label += f", delta {value - previous:+}"
        summary.append(label)
        if value > limit:
            failures.append(label)
    if args.base:
        ui_growth = totals["ui"] - before["ui"]
        if ui_growth > RULES["ui-growth-limit"]:
            failures.append(f"UI growth {ui_growth} > {RULES['ui-growth-limit']}")
        growth = sum(max(0, totals[k] - before[k]) for k in ("python", "rust", "ui"))
        if growth > RULES["growth-limit"]:
            failures.append(f"PR growth {growth} > {RULES['growth-limit']}")
        if growth > RULES["growth-warning"]:
            summary.append(f"::warning::PR growth {growth}")
    helpers = collections.defaultdict(dict)
    for (file, name), (_, values) in current.items():
        if "helper-lines" in values or "ui-helper-lines" in values:
            helpers[file][name.split("::")[-1].split(".")[-1]] = values["calls"]
    for (file, name), (line, m) in sorted(current.items()):
        warnings = []
        if args.base and (file, name) not in old and ("test-lines" in m or "ui-test-lines" in m):
            warnings.append("new permanent test: justify the unique risk")
        if name == "<file>" and len(helpers[file]) > RULES["helper-warning"]:
            warnings.append(f"{len(helpers[file])} helpers")
        if "calls" in m:
            calls = m["calls"]
            for _ in range(RULES["chain-warning"]):
                calls = {c for h in calls for c in helpers[file].get(h, ())}
            if calls & helpers[file].keys():
                warnings.append(f"helper chain exceeds {RULES['chain-warning']} levels")
        for key, value in m.items():
            if key == "calls":
                continue
            if key in ("assertions", "long-lines"):
                if value > (RULES["assertion-warning"] if key == "assertions" else 0):
                    warnings.append(f"{key} {value}")
                continue
            limit = RULES.get(key, 0)
            if value > limit:
                failures.append(f"::error file={file},line={line}::{name} {key} {int(value)} > {limit}")
        if warnings:
            summary.append(f"::warning file={file},line={line}::{name} {', '.join(warnings)}")
    summary.append(f"Violations: {len(failures)}")
    print(*summary, sep="\n")
    if path := os.getenv("GITHUB_STEP_SUMMARY"):
        with open(path, "a") as out:
            print("### Test Quality", *summary, *failures, sep="\n\n", file=out)
    if failures:
        for failure in failures:
            print(failure if failure.startswith("::error") else f"::error::{failure}")
    return int(bool(failures) and not args.report)


if __name__ == "__main__":
    sys.exit(main())
