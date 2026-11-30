#!/usr/bin/env python3
"""文档机械检查：引用可解析、被引区间锚点、规格更新时间。

    tools/check-docs.py                检查全部跟踪的 Markdown
    tools/check-docs.py --staged       只检查暂存区改动过的 Markdown
    tools/check-docs.py --fix          写回缺失的区间锚点与过期的「最后更新」

路径引用判定：
- 路径声明 = 反引号内带扩展名的 token。含 `/` 时首段必须是仓库顶层已跟踪目录，
  这类可放宽到配置与数据文件；裸文件名无法与运行期产物区分，只认源码类扩展名。
- 不参与判定：以 `/` `~` `http` 开头、含 `<` `>`（占位符）、含 `=`、被删除线包裹、
  纯目录引用、扩展名本身。
- `reports/` 与 `docs/SPEC/archive/` 按各自最后一次提交的树校验存在性，不校验区间锚点。

区间锚点：`path:lo[-hi][,lo[-hi]]*@sha`
- `sha` 必须等于这些区间内容最新的提交（按 `git blame` 判定）。
  区间被后续提交改过时两者不等，说明文档描述的代码已经变了，提交被打回。
- 区间越界或非法直接失败。`--fix` 把 `sha` 写回为该区间的最新提交。

退出码：0 通过，1 有违规，2 用法错误。
"""

import collections
import fnmatch
import glob
import os
import re
import subprocess
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
STAMP_RE = re.compile(r"最后更新[：:]\s*(\d{4}-\d{2}-\d{2})")
TICK_RE = re.compile(r"`([^`\n]+)`")
ANCHOR_RE = re.compile(
    r"^(?P<path>[^:@]+?):(?P<ranges>\d+(?:-\d+)?(?:,\d+(?:-\d+)?)*)(?:@(?P<sha>[0-9a-f]{7,40}))?$"
)
BLAME_RE = re.compile(r"^([0-9a-f]{40}) \d+ \d+")

# 证据类文档记录的是当时的事实，按各自提交时点校验。
HISTORICAL = ("reports/", "docs/SPEC/archive/")
CODE_EXT = (".rs", ".cpp", ".hpp", ".cc", ".c", ".h", ".ts", ".tsx", ".vue", ".py", ".sh", ".md")
DATA_EXT = (".toml", ".json", ".yaml", ".yml", ".txt", ".csv", ".wav", ".png", ".onnx", ".engine")

_TREES = {}


def git(*args):
    return subprocess.run(("git",) + args, cwd=ROOT, capture_output=True, text=True).stdout


def tracked():
    return [p for p in git("ls-files").splitlines() if p]


def markdown_files(staged):
    if not staged:
        return [p for p in tracked() if p.endswith(".md")]
    return [
        p
        for p in git("diff", "--cached", "--name-only", "--diff-filter=AMR", "--", "*.md").splitlines()
        if p.endswith(".md")
    ]


def read(path):
    with open(os.path.join(ROOT, path), encoding="utf-8", errors="replace") as handle:
        return handle.read()


def write(path, text):
    with open(os.path.join(ROOT, path), "w", encoding="utf-8") as handle:
        handle.write(text)


def tree_for(doc):
    """证据类文档返回其最后一次提交时的路径集合；现行文档返回 None，表示读工作区。"""
    if not doc.startswith(HISTORICAL):
        return None
    if doc not in _TREES:
        sha = git("log", "-1", "--format=%H", "--", doc).strip()
        _TREES[doc] = set(git("ls-tree", "-r", "--name-only", sha).splitlines()) if sha else set()
    return _TREES[doc]


def expand(token):
    """展开 `dir/{a,b}.rs` 形式的紧凑引用。"""
    match = re.match(r"^(.*?)\{(.*)\}(.*)$", token)
    if not match:
        return [token]
    head, body, tail = match.groups()
    return [f"{head}{part}{tail}" for part in body.split(",")]


def resolve(target, doc):
    """把引用解析到工作区里的真实文件，先相对文档目录、再相对仓库根。"""
    for base in (os.path.dirname(doc), ""):
        candidate = os.path.normpath(os.path.join(base, target))
        if os.path.isfile(os.path.join(ROOT, candidate)):
            return candidate
    return None


def exists_in(token, doc, tree, dirs, names):
    """token 是仓库路径声明时返回是否可解析；不是声明时返回 None。"""
    if "<" in token or ">" in token or "=" in token or token.startswith(("/", "~")):
        return None
    relative = token.startswith(("./", "../"))
    if "/" in token:
        if not relative and token.split("/", 1)[0] not in dirs:
            return None
        allowed = CODE_EXT if relative else CODE_EXT + DATA_EXT
        if not token.endswith(allowed) and "*" not in token:
            return None
        rels = [os.path.normpath(os.path.join(base, token)) for base in (os.path.dirname(doc), "")]
        if tree is None:
            return any(glob.glob(os.path.join(ROOT, rel)) for rel in rels)
        return any(fnmatch.fnmatch(candidate, rel) for rel in rels for candidate in tree)
    if token.startswith(".") or not token.endswith(CODE_EXT):
        return None
    return token in names


def blame_pins(requests):
    """按文件批量取区间内最新的提交：{(path, ranges): sha}。"""
    pins = {}
    grouped = collections.defaultdict(set)
    for path, ranges in requests:
        grouped[path].add(ranges)
    for path, groups in grouped.items():
        for ranges in groups:
            args = ["blame", "--porcelain"]
            for low, high in ranges:
                args += ["-L", f"{low},{high}"]
            args += ["--", path]
            out = subprocess.run(("git",) + tuple(args), cwd=ROOT, capture_output=True, text=True).stdout
            stamps, sha = {}, None
            for line in out.splitlines():
                head = BLAME_RE.match(line)
                if head:
                    sha = head.group(1)
                elif sha and line.startswith("committer-time "):
                    stamps[sha] = int(line.split()[1])
            if stamps:
                newest = max(stamps, key=stamps.get)
                # 全零表示该行还在工作区里没提交，无法作为锚点。
                pins[(path, ranges)] = "" if set(newest) == {"0"} else newest
    return pins


def parse_ranges(text):
    ranges = []
    for part in text.split(","):
        low, _, high = part.partition("-")
        ranges.append((int(low), int(high or low)))
    return tuple(ranges)


def check_refs(docs, fix):
    dirs = {p.split("/", 1)[0] for p in tracked() if "/" in p}
    names = {p.rsplit("/", 1)[-1] for p in tracked()}
    bad, anchors = [], []

    for doc in docs:
        tree = tree_for(doc)
        for lineno, line in enumerate(read(doc).splitlines(), 1):
            for raw in TICK_RE.findall(line):
                token = raw.strip().split()[0] if raw.strip().split() else ""
                if not token or re.search(r"~~`?" + re.escape(raw.strip()) + r"`?~~", line):
                    continue
                if token.startswith(("~~", "http")):
                    continue
                head = re.sub(r"::.*$", "", token).rstrip("/")
                parsed = ANCHOR_RE.match(head)
                path = parsed.group("path") if parsed else head
                for part in expand(path):
                    resolved = exists_in(part, doc, tree, dirs, names)
                    if resolved is False:
                        bad.append(f"{doc}:{lineno}: 引用不存在的路径 `{part}`")
                    elif resolved and parsed and tree is None:
                        anchors.append((doc, lineno, part, parse_ranges(parsed.group("ranges")), parsed.group("sha")))

    requests = []
    for doc, _, path, ranges, _ in anchors:
        target = resolve(path, doc)
        if target:
            requests.append((target, ranges))
    pins = blame_pins(requests)

    edits = collections.defaultdict(list)
    for doc, lineno, path, ranges, sha in anchors:
        target = resolve(path, doc)
        if target is None:
            continue
        total = len(read(target).splitlines())
        for low, high in ranges:
            if low < 1 or high < low:
                bad.append(f"{doc}:{lineno}: 行号锚点区间非法 `{path}:{low}-{high}`")
            elif high > total:
                bad.append(f"{doc}:{lineno}: 行号锚点越界 `{path}:{low}-{high}`，该文件共 {total} 行")
        if (target, ranges) not in pins:
            continue
        want = pins[(target, ranges)]
        if not want:
            bad.append(f"{doc}:{lineno}: 被引区间 `{path}` 有未提交改动，先提交或还原再锚定")
            continue
        want = want[:7]
        if sha == want:
            continue
        span = path + ":" + ",".join(str(low) if low == high else f"{low}-{high}" for low, high in ranges)
        if not fix:
            bad.append(
                f"{doc}:{lineno}: 被引区间已变更 `{span}`，锚点写 `{sha or '无'}`，"
                f"该区间最新提交 {want}"
            )
            continue
        edits[doc].append((lineno, span + (f"@{sha}" if sha else ""), f"{span}@{want}"))

    for doc, items in edits.items():
        lines = read(doc).splitlines(True)
        for lineno, old, new in items:
            lines[lineno - 1] = lines[lineno - 1].replace(old, new, 1)
            print(f"锚定 {doc}:{lineno} {new}", file=sys.stderr)
        write(doc, "".join(lines))
    return bad


def check_stamp(docs, fix):
    """头部「最后更新」等于该文件最后一次提交日期；有未提交改动时等于当天。

    期望值一次算定（写回本身会把文件弄脏）。不写提交 sha：文件内的 sha 无法
    等于包含它的提交，必然滞后，规则无法自洽。逐次改动看 `git log --follow`。
    """
    today = subprocess.run(("date", "+%F"), capture_output=True, text=True).stdout.strip()
    expected = []
    for doc in docs:
        if not doc.startswith("docs/SPEC/") or doc.startswith(HISTORICAL):
            continue
        if git("status", "--porcelain", "--", doc).strip():
            want = today
        else:
            want = git("log", "-1", "--format=%cs", "--", doc).strip()
        if want:
            expected.append((doc, want))

    problems = []
    for doc, want in expected:
        lines = read(doc).splitlines(True)
        head = next((i for i, ln in enumerate(lines[:5]) if ln.startswith("状态")), None)
        if head is None:
            problems.append(f"{doc}: 前 5 行没有 `状态：` 行，无法定位头部")
            continue
        current = STAMP_RE.search(lines[head])
        committed = git("log", "-1", "--format=%cs", "--", doc).strip()
        # 有未提交改动时必须写当天，否则提交后立刻变成「早于最后一次提交」。
        dirty = bool(git("status", "--porcelain", "--", doc).strip())
        if dirty:
            if current and current.group(1) == want:
                continue
        elif current and committed and current.group(1) >= committed:
            continue
        if not fix:
            problems.append(
                f"{doc}: 头部写 `{current.group(0) if current else '无最后更新'}`，"
                f"早于该文件最后一次提交 {committed}，应为 `最后更新：{want}`"
            )
            continue
        if current:
            lines[head] = lines[head].replace(current.group(0), f"最后更新：{want}")
        else:
            bare = lines[head].rstrip()
            if not bare.endswith("。"):
                bare += "。"
            lines[head] = f"{bare}最后更新：{want}。\n"
        write(doc, "".join(lines))
        print(f"修正 {doc}: 最后更新：{want}", file=sys.stderr)
    return problems


def main(argv):
    staged = "--staged" in argv
    fix = "--fix" in argv
    unknown = [a for a in argv if a not in ("--staged", "--fix")]
    if unknown:
        print(f"未知参数：{' '.join(unknown)}", file=sys.stderr)
        return 2

    docs = markdown_files(staged)
    problems = check_refs(docs, fix) + check_stamp(docs, fix)
    if problems:
        print("\n".join(problems), file=sys.stderr)
        print(f"文档检查未通过：{len(problems)} 项。", file=sys.stderr)
        return 1
    print(f"文档检查：通过（{len(docs)} 个文件）", file=sys.stderr)
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
