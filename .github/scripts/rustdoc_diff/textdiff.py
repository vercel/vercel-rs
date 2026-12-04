"""Text-level diffing applied directly to lxml trees.

The new element keeps its markup; changed character ranges are wrapped in
<ins>, and deleted text is spliced in as <del> built from the old markup.
"""

from __future__ import annotations

import re
from collections import defaultdict
from copy import deepcopy
from difflib import SequenceMatcher
from html import escape

TOKEN = re.compile(r"'?\w+|[^\w\s]")
BLOCK_TAGS = {
    "p", "div", "pre", "ul", "ol", "li", "table", "thead", "tbody", "tr", "td",
    "th", "blockquote", "h1", "h2", "h3", "h4", "h5", "h6", "details",
    "summary", "section", "dl", "dt", "dd",
}
CONTAINER_TAGS = {"ul", "ol", "table", "thead", "tbody", "tr", "blockquote", "dl"}
SKIP_CLASSES = {"anchor", "src", "doc-anchor", "test-arrow", "tooltip"}
PAIR_THRESHOLD = 0.5


def classes(el):
    return (el.get("class") or "").split()


def has_class(el, name: str) -> bool:
    return name in classes(el)


def add_class(el, name: str) -> None:
    cs = classes(el)
    if name not in cs:
        el.set("class", " ".join(cs + [name]))


def skip(el) -> bool:
    if el.tag in ("button", "script", "style"):
        return True
    return any(c in SKIP_CLASSES for c in classes(el))


def iter_text(el):
    """Yield (owner, 'text'|'tail', string) for the text nodes inside el."""
    if el.text:
        yield el, "text", el.text
    for c in el:
        if isinstance(c.tag, str) and not skip(c):
            yield from iter_text(c)
        if c.tail:
            yield c, "tail", c.tail


def flat_text(el) -> str:
    return "".join(t for _, _, t in iter_text(el))


def norm_text(el) -> str:
    """Whitespace-normalised text for matching; text nodes are kept apart so table cells don't fuse."""
    return " ".join(" ".join(t for _, _, t in iter_text(el)).split())


def is_container(el) -> bool:
    if el.tag in CONTAINER_TAGS:
        return True
    # rustdoc wraps markdown tables in a bare <div>.
    return el.tag == "div" and len(el) == 1 and el[0].tag == "table"


def _in_link(owner, kind: str, top) -> bool:
    el = owner if kind == "text" else owner.getparent()
    while el is not None and el is not top:
        if el.tag == "a":
            return True
        el = el.getparent()
    return False


def similarity(a: str, b: str) -> float:
    return SequenceMatcher(None, TOKEN.findall(a), TOKEN.findall(b), autojunk=False).ratio()


def _tokenize(s: str):
    toks, spans = [], []
    for m in TOKEN.finditer(s):
        toks.append(m.group())
        spans.append(m.span())
    return toks, spans


def _lines(s: str, spans):
    """Token index ranges, one per non-empty line of s."""
    out, start, line_end = [], 0, s.find("\n")
    for i, (pos, _) in enumerate(spans):
        if line_end != -1 and pos > line_end:
            if i > start:
                out.append((start, i))
            start = i
            while line_end != -1 and pos > line_end:
                line_end = s.find("\n", line_end + 1)
    if len(spans) > start:
        out.append((start, len(spans)))
    return out


def _opcodes(a, a_lines, b, b_lines):
    """Token opcodes; multi-line text is aligned by line first so edits stay within lines."""
    if len(a_lines) < 2 or len(b_lines) < 2:
        yield from SequenceMatcher(None, a, b, autojunk=False).get_opcodes()
        return
    la = [tuple(a[s:e]) for s, e in a_lines]
    lb = [tuple(b[s:e]) for s, e in b_lines]
    for tag, i1, i2, j1, j2 in SequenceMatcher(None, la, lb, autojunk=False).get_opcodes():
        if tag == "equal":
            continue
        ai = a_lines[i1][0] if i1 < len(a_lines) else len(a)
        aj = a_lines[i2 - 1][1] if i2 > i1 else ai
        bi = b_lines[j1][0] if j1 < len(b_lines) else len(b)
        bj = b_lines[j2 - 1][1] if j2 > j1 else bi
        for t, x1, x2, y1, y2 in SequenceMatcher(None, a[ai:aj], b[bi:bj], autojunk=False).get_opcodes():
            yield t, ai + x1, ai + x2, bi + y1, bi + y2


def _extract_range(old_el, s: int, e: int, plain: str):
    """Build a <del> holding old_el's content for chars [s, e)."""
    cp = deepcopy(old_el)
    cp.tail = None
    pos = 0
    for owner, kind, txt in list(iter_text(cp)):
        a, b = pos, pos + len(txt)
        pos = b
        keep = txt[max(s, a) - a : min(e, b) - a] if (s < b and e > a) else ""
        if kind == "text":
            owner.text = keep
        else:
            owner.tail = keep
    for el in reversed(list(cp.iterdescendants())):
        if not isinstance(el.tag, str) or skip(el) or not flat_text(el):
            el.drop_tree()
    while (
        len(cp) == 1
        and not (cp.text or "").strip()
        and not (cp[0].tail or "").strip()
        and (cp[0].tag in BLOCK_TAGS or (cp.tag == "pre" and cp[0].tag == "code"))
    ):
        cp = cp[0]
    d = old_el.makeelement("del", {"class": "rdd"})
    if any(x.tag in BLOCK_TAGS for x in cp.iterdescendants()):
        d.text = plain
    else:
        d.text = cp.text
        for c in list(cp):
            d.append(c)
    return d


def _splice(owner, kind: str, start: int, end: int, x) -> None:
    """Put x at [start, end) of a text slot; text after it becomes x.tail."""
    text = owner.text if kind == "text" else owner.tail
    x.tail = text[end:] or None
    if kind == "text":
        owner.text = text[:start]
        owner.insert(0, x)
    else:
        owner.tail = text[:start]
        parent = owner.getparent()
        parent.insert(parent.index(owner) + 1, x)


def diff_inline(old_el, new_el) -> bool:
    """Token-diff old_el against new_el, marking up new_el. True if changed."""
    old_text = flat_text(old_el)
    new_nodes = list(iter_text(new_el))
    new_text = "".join(t for _, _, t in new_nodes)
    a, a_span = _tokenize(old_text)
    b, b_span = _tokenize(new_text)
    if a == b:
        return False

    spans, pos = [], 0
    for _, _, txt in new_nodes:
        spans.append((pos, pos + len(txt)))
        pos += len(txt)

    def node_at(p: int):
        cands = [i for i, (s, e) in enumerate(spans) if s <= p <= e]
        if not cands:
            return None
        solid = [i for i in cands if new_nodes[i][2].strip()] or cands
        solid = [i for i in solid if not _in_link(*new_nodes[i][:2], new_el)] or solid
        inside = [i for i in solid if p < spans[i][1]]
        return (inside or solid)[0]

    ops = defaultdict(list)
    for tag, i1, i2, j1, j2 in _opcodes(a, _lines(old_text, a_span), b, _lines(new_text, b_span)):
        if tag == "equal":
            continue
        if j2 > j1:
            ns, ne = b_span[j1][0], b_span[j2 - 1][1]
        else:
            ns = ne = b_span[j1][0] if j1 < len(b_span) else len(new_text)
        if ne > ns:
            for i, (s, e) in enumerate(spans):
                lo, hi = max(ns, s), min(ne, e)
                if lo < hi and new_nodes[i][2][lo - s : hi - s].strip():
                    ops[i].append((lo - s, hi - s, None))
        if i2 > i1:
            os_, oe = a_span[i1][0], a_span[i2 - 1][1]
            if j2 == j1 and i2 < len(a_span):
                oe = a_span[i2][0]
            d = _extract_range(old_el, os_, oe, old_text[os_:oe])
            i = node_at(ns)
            if i is None:
                new_el.append(d)
            else:
                if _in_link(*new_nodes[i][:2], new_el):
                    for x in d.xpath(".//a"):
                        x.drop_tag()
                ops[i].append((ns - spans[i][0], ns - spans[i][0], d))

    for i, lst in ops.items():
        owner, kind, _ = new_nodes[i]
        lst.sort(key=lambda t: (t[0], t[1]), reverse=True)
        for start, end, d in lst:
            if d is None:
                d = new_el.makeelement("ins", {"class": "rdd"})
                d.text = (owner.text if kind == "text" else owner.tail)[start:end]
            _splice(owner, kind, start, end, d)
    return True


def ghost(el):
    """Copy of an old-tree element, marked removed and safe to drop into the new tree."""
    g = deepcopy(el)
    g.tail = "\n"
    add_class(g, "rdd-removed")
    for x in list(g.iter()):
        if not isinstance(x.tag, str):
            continue
        if x.tag == "a" and has_class(x, "src"):
            x.drop_tree()
            continue
        if x.get("id"):
            x.set("id", "removed." + x.get("id"))
        if x.tag == "a" and (x.get("href") or "").startswith("#"):
            x.set("href", "#removed." + x.get("href")[1:])
    return g


def _elems(el):
    return [c for c in el if isinstance(c.tag, str)]


def _align(olds, news):
    """Pair up blocks of a replaced region by similarity, keeping order."""
    plan, i = [], 0
    texts = [norm_text(o) for o in olds]
    for n in news:
        nt = norm_text(n)
        best, best_k = PAIR_THRESHOLD, None
        for k in range(i, len(olds)):
            s = similarity(texts[k], nt)
            # A list or table that changed a lot is still better diffed row by row.
            if k == i and is_container(n) and olds[k].tag == n.tag:
                s = max(s, PAIR_THRESHOLD + 0.01)
            if s > best:
                best, best_k = s, k
        if best_k is None:
            plan.append(("ins", None, n))
        else:
            plan.extend(("del", o, None) for o in olds[i:best_k])
            plan.append(("pair", olds[best_k], n))
            i = best_k + 1
    plan.extend(("del", o, None) for o in olds[i:])
    return plan


def diff_blocks(old_parent, new_parent) -> bool:
    """Align the block children of two containers, then diff inside paired blocks."""
    olds, news = _elems(old_parent), _elems(new_parent)
    if new_parent.tag == "tr":
        # Cells pair by column; adding or dropping one would shift the row.
        changed = len(olds) != len(news)
        for o, n in zip(olds, news):
            changed |= diff_inline(o, n)
        for n in news[len(olds):]:
            add_class(n, "rdd-added")
        for o in olds[len(news):]:
            new_parent.append(ghost(o))
        if changed:
            add_class(new_parent, "rdd-changed")
        return changed
    ka = [(o.tag, norm_text(o)) for o in olds]
    kb = [(n.tag, norm_text(n)) for n in news]
    plan = []
    for tag, i1, i2, j1, j2 in SequenceMatcher(None, ka, kb, autojunk=False).get_opcodes():
        if tag == "equal":
            continue
        plan.append(("region", None, None))
        if tag == "delete":
            plan.extend(("del", o, None) for o in olds[i1:i2])
            plan.append(("anchor", None, news[j1] if j1 < len(news) else None))
        elif tag == "insert":
            plan.extend(("ins", None, n) for n in news[j1:j2])
        else:
            plan.extend(_align(olds[i1:i2], news[j1:j2]))
            plan.append(("anchor", None, news[j2] if j2 < len(news) else None))

    # Each run of adjacent changed blocks gets one navigation stop, on its first block.
    changed = False
    need_stop = False

    def mark(el, status):
        nonlocal changed, need_stop
        changed = True
        if need_stop:
            el.set("data-rdd", status)
            need_stop = False

    for k, (op, o, n) in enumerate(plan):
        if op == "region":
            need_stop = True
        elif op == "ins":
            add_class(n, "rdd-added")
            mark(n, "added")
        elif op == "pair":
            if o.tag == n.tag and is_container(o) and is_container(n):
                if diff_blocks(o, n):
                    if n.tag == "tr":
                        mark(n, "modified")
                    else:
                        changed, need_stop = True, False
            elif diff_inline(o, n):
                add_class(n, "rdd-changed")
                mark(n, "modified")
        elif op == "del":
            nxt = next((p[2] for p in plan[k + 1 :] if p[2] is not None or p[0] == "anchor"), None)
            g = ghost(o)
            if nxt is not None:
                nxt.addprevious(g)
            else:
                new_parent.append(g)
            mark(g, "removed")
    return changed


def inline_html(el) -> str:
    """Escaped text of el, keeping only the <ins>/<del> diff markup."""
    out = []

    def walk(e):
        mark = e.tag in ("ins", "del") and has_class(e, "rdd")
        if mark:
            out.append(f"<{e.tag}>")
        if e.tag == "div":
            out.append(" ")
        out.append(escape(e.text or ""))
        for c in e:
            if isinstance(c.tag, str) and not skip(c):
                walk(c)
            out.append(escape(c.tail or ""))
        if mark:
            out.append(f"</{e.tag}>")

    walk(el)
    text = " ".join("".join(out).split())
    # rustdoc wraps long signatures one argument per line; undo the leftovers of that.
    return re.sub(r",\s*\)", ")", re.sub(r"\(\s+", "(", text))
