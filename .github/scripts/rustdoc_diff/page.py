"""Diff one rustdoc page against its older version, annotating the new tree."""

from __future__ import annotations

import re
from collections import defaultdict
from copy import deepcopy
from dataclasses import dataclass, field

from lxml import html

from .textdiff import (
    add_class,
    diff_blocks,
    diff_inline,
    ghost,
    has_class,
    inline_html,
    norm_text,
    similarity,
)

ENTRY_ID = re.compile(r"^(impl-|[a-z]+\.)")
DOC_CLASSES = ("docblock", "item-info")
IMPL_FUZZY_THRESHOLD = 0.6
_PARSER = html.HTMLParser(encoding="utf-8")


def parse(data: bytes):
    return html.document_fromstring(data, parser=_PARSER)


def serialize(doc) -> bytes:
    return html.tostring(doc, doctype="<!DOCTYPE html>", encoding="utf-8", method="html")


def main_content(doc):
    found = doc.xpath('//*[@id="main-content"]')
    return found[0] if found else None


@dataclass(eq=False)
class Entry:
    el: object
    id: str
    kind: str
    key: str
    extent: list
    sig: object
    text: str
    children: list = field(default_factory=list)
    parent: "Entry | None" = None
    match: "Entry | None" = None


@dataclass
class Change:
    status: str  # added | removed | modified | context
    kind: str
    label: str  # html
    anchor: str
    flags: list = field(default_factory=list)
    children: list = field(default_factory=list)

    def to_json(self):
        return {
            "status": self.status,
            "kind": self.kind,
            "label": self.label,
            "anchor": self.anchor,
            "flags": self.flags,
            "children": [c.to_json() for c in self.children],
        }

    def walk(self):
        yield self
        for c in self.children:
            yield from c.walk()


def _doc_class(el):
    return next((c for c in DOC_CLASSES if has_class(el, c)), None)


def _impl_trait(key: str):
    """Trait name of an impl header, None for inherent impls."""
    m = re.match(r"impl(?:<.*?>)?\s+(.*?)\s+for\s", key)
    if not m:
        return None
    return re.split(r"[<\s]", m.group(1).lstrip("!"))[0]


def _split_top(s: str, sep: str) -> list[str]:
    """Split on sep outside any brackets."""
    out, depth, start = [], 0, 0
    for i, ch in enumerate(s):
        if ch in "<([":
            depth += 1
        elif ch in ")]" or (ch == ">" and s[i - 1 : i] != "-"):
            depth -= 1
        elif ch == sep and depth == 0:
            out.append(s[start:i])
            start = i + 1
    out.append(s[start:])
    return out


def _bound_param(pred: str):
    """The generic parameter a where-predicate constrains: `T`, `T::Item` or `<T as Trait>::Item`."""
    m = re.match(r"<\s*('?\w+)\s+as\s", pred) or re.match(r"('?\w+)\s*(?:::\s*\w+\s*)*:(?!:)", pred)
    return m.group(1) if m else None


def _auto_impl_text(sig) -> str:
    """Header of a synthesized auto-trait impl, without bounds on the type's private internals.

    Recent nightly rustdoc prints the bounds it derived from private fields
    (`*const ArcInner<Inner> is !null: Freeze`), so they change whenever a field
    does. Only bounds on the impl's own generic parameters, or on their
    associated types, say anything public.
    """
    where = sig.xpath('.//div[contains(concat(" ", @class, " "), " where ")]')
    if not where:
        return norm_text(sig)
    head = deepcopy(sig)
    for w in head.xpath('.//div[contains(concat(" ", @class, " "), " where ")]'):
        w.drop_tree()
    head_text = norm_text(head)
    m = re.match(r"impl\s*<", head_text)
    params = set()
    if m:
        depth = 0
        for i in range(m.end() - 1, len(head_text)):
            depth += head_text[i] == "<"
            depth -= head_text[i] == ">" and head_text[i - 1] != "-"
            if depth == 0:
                generics = head_text[m.end() : i]
                params = {re.split(r"[:=]", g.strip().removeprefix("const "))[0].strip() for g in _split_top(generics, ",")}
                break
    preds = [x.strip() for x in _split_top(norm_text(where[0]).removeprefix("where"), ",")]
    kept = [x for x in preds if x and _bound_param(x) in params]
    return head_text + (" where " + ", ".join(kept) if kept else "")


def _make_entry(el) -> Entry:
    eid = el.get("id")
    parent = el.getparent()
    if el.tag == "dt":
        link = el.find(".//a")
        eid = eid or "item." + (link.get("href") if link is not None else norm_text(el))
        extent = [el]
        nxt = el.getnext()
        if nxt is not None and nxt.tag == "dd":
            extent.append(nxt)
        sig = el
    else:
        if parent.tag == "summary" and parent.getparent().tag == "details":
            extent = [parent.getparent()]
        elif has_class(parent, "sub-variant-field"):
            extent = [parent]
        else:
            extent = [el]
            nxt = el.getnext()
            while nxt is not None and (_doc_class(nxt) or has_class(nxt, "sub-variant")):
                extent.append(nxt)
                nxt = nxt.getnext()
        hdr = el.xpath('.//*[contains(concat(" ", @class, " "), " code-header ")]')
        sig = hdr[0] if hdr else (el.find("code") if el.find("code") is not None else el)
    text = norm_text(sig)
    if eid.startswith("impl-"):
        if el.xpath('ancestor::*[@id="synthetic-implementations-list"]'):
            text = _auto_impl_text(sig)
        kind, key = "impl", "impl:" + text
    elif el.tag == "dt":
        kind, key = "item", eid
    else:
        kind, key = "field" if ".field." in eid else eid.split(".")[0], re.sub(r"-\d+$", "", eid)
    return Entry(el=el, id=eid, kind=kind, key=key, extent=extent, sig=sig, text=text)


def find_entries(main) -> list[Entry]:
    """Top-level entries of a page, with nested ones under .children."""
    nodes = main.xpath(
        './/*[(self::section or self::span) and @id and not(ancestor::div[contains(@class,"docblock")])]'
        ' | .//dl[contains(@class,"item-table")]/dt'
    )
    entries = [_make_entry(n) for n in nodes if n.tag == "dt" or ENTRY_ID.match(n.get("id"))]
    owner = {}
    for e in entries:
        for x in e.extent:
            owner[x] = e
    roots = []
    for e in entries:
        anc = e.extent[0].getparent()
        while anc is not None and anc is not main and anc not in owner:
            anc = anc.getparent()
        if anc is not None and anc in owner:
            e.parent = owner[anc]
            e.parent.children.append(e)
        else:
            roots.append(e)
    return roots


def _docs_of(e: Entry) -> dict:
    """Doc-ish elements belonging directly to an entry, keyed by category."""
    out = {}
    head = e.extent[0]
    cands = list(head) if head is not e.el else e.extent[1:]
    for x in cands:
        if not isinstance(x.tag, str):
            continue
        cat = "dd" if x.tag == "dd" else _doc_class(x)
        if cat and cat not in out:
            out[cat] = x
    return out


def _diff_doc_el(old, new) -> bool:
    return diff_blocks(old, new) if has_class(new, "docblock") else diff_inline(old, new)


class PageDiff:
    def __init__(self, old_doc, new_doc):
        self.old_main = main_content(old_doc)
        self.new_doc = new_doc
        self.new_main = main_content(new_doc)
        self.status_by_id = {}
        self.orphans = None

    # -- top level ---------------------------------------------------------

    def run(self) -> list[Change]:
        changes = []
        changes += self._diff_top()
        old_roots = find_entries(self.old_main)
        new_roots = find_entries(self.new_main)
        changes += self._diff_scope(old_roots, new_roots, None)
        self._mark_toc()
        return changes

    def _top_parts(self, main):
        parts = {}
        decl = main.xpath('./pre[contains(@class,"item-decl")]')
        if decl:
            parts["decl"] = decl[0]
        doc = main.xpath('./details[contains(@class,"top-doc")]/div[contains(@class,"docblock")]')
        if doc:
            parts["docs"] = doc[0]
        for c in main:
            if not isinstance(c.tag, str) or c.tag == "h2":
                break
            if has_class(c, "item-info"):
                parts["info"] = c
                break
        return parts

    def _diff_top(self) -> list[Change]:
        old, new = self._top_parts(self.old_main), self._top_parts(self.new_main)
        names = {"decl": "declaration", "docs": "item docs", "info": "item info"}
        out = []
        for part in ("decl", "info", "docs"):
            o, n = old.get(part), new.get(part)
            if o is None and n is None:
                continue
            if n is None:
                g = ghost(o)
                heading = self.new_main.xpath('./div[contains(@class,"main-heading")]')
                if heading:
                    heading[0].addnext(g)
                else:
                    self.new_main.insert(0, g)
                target, status = g, "removed"
            elif o is None:
                add_class(n, "rdd-added")
                target, status = n, "added"
            else:
                changed = diff_inline(o, n) if part == "decl" else _diff_doc_el(o, n)
                if not changed:
                    continue
                target, status = n, "modified"
            anchor = "rdd-" + part
            target.set("id", anchor)
            # A modified docblock is marked block by block from inside diff_blocks.
            if not (part == "docs" and status == "modified"):
                if status == "modified":
                    add_class(n, "rdd-modified")
                target.set("data-rdd", status)
            out.append(Change(status, "page", names[part], anchor, [part]))
        return out

    # -- entries -----------------------------------------------------------

    def _match(self, olds, news):
        by_key = defaultdict(list)
        for n in news:
            by_key[n.key].append(n)
        for o in olds:
            if by_key[o.key]:
                o.match = by_key[o.key].pop(0)
                o.match.match = o
        free = [n for n in news if n.match is None and n.kind == "impl"]
        for o in olds:
            if o.match is not None or o.kind != "impl":
                continue
            best, pick = IMPL_FUZZY_THRESHOLD, None
            for n in free:
                if _impl_trait(o.text) != _impl_trait(n.text):
                    continue
                s = similarity(o.text, n.text)
                if s > best:
                    best, pick = s, n
            if pick is not None:
                o.match, pick.match = pick, o
                free.remove(pick)

    def _diff_scope(self, olds, news, new_parent) -> list[Change]:
        self._match(olds, news)
        out = []
        for n in news:
            if n.match is None:
                for x in n.extent:
                    add_class(x, "rdd-added")
                n.extent[0].set("data-rdd", "added")
                self._record(n, "added")
                out.append(self._whole(n, "added", ""))
            else:
                c = self._diff_entry(n.match, n)
                if c is not None:
                    out.append(c)
        out += self._place_removed(olds, new_parent)
        return out

    def _whole(self, e: Entry, status: str, prefix: str) -> Change:
        """Change for an entry added or removed outright, listing what it contains."""
        kids = [self._whole(c, status, prefix) for c in e.children]
        return Change(status, e.kind, inline_html(e.sig), prefix + e.id, children=kids)

    def _record(self, e: Entry, status: str):
        self.status_by_id[e.id] = status
        for c in e.children:
            self._record(c, status)

    def _diff_entry(self, o: Entry, n: Entry):
        flags = []
        header = False
        if o.text != n.text and diff_inline(o.sig, n.sig):
            flags.append("sig")
            header = True
        od, nd = _docs_of(o), _docs_of(n)
        for cat in ("item-info", "docblock", "dd"):
            a, b = od.get(cat), nd.get(cat)
            flag = "info" if cat == "item-info" else "docs"
            if a is not None and b is not None:
                if (diff_inline(a, b) if cat == "dd" else _diff_doc_el(a, b)):
                    flags.append(flag)
                    if cat == "docblock":
                        continue
                    add_class(b, "rdd-changed")
                    header = True
            elif b is not None:
                add_class(b, "rdd-added")
                b.set("data-rdd", "added")
                flags.append(flag)
            elif a is not None:
                g = ghost(a)
                g.set("data-rdd", "removed")
                head = n.extent[0]
                if head.tag == "details":
                    head.insert(1, g)
                else:
                    n.extent[-1].addnext(g)
                    n.extent.append(g)
                flags.append(flag)
        children = self._diff_scope(o.children, n.children, n)
        if not flags and not children:
            return None
        if flags:
            self.status_by_id[n.id] = "modified"
        if header:
            add_class(n.el, "rdd-modified")
            n.el.set("data-rdd", "modified")
        return Change("modified" if flags else "context", n.kind, inline_html(n.sig), n.id, flags, children)

    # -- removed entries ---------------------------------------------------

    def _place_removed(self, olds, new_parent) -> list[Change]:
        out = []
        groups = defaultdict(list)
        for o in olds:
            groups[o.extent[0].getparent()].append(o)
        for old_dom_parent, group in groups.items():
            cursor, pending = None, []
            for o in group:
                if o.match is not None:
                    for g in pending:
                        o.match.extent[0].addprevious(g)
                    pending = []
                    cursor = o.match.extent[-1]
                    continue
                ghosts = [ghost(x) for x in o.extent]
                ghosts[0].set("data-rdd", "removed")
                out.append(self._whole(o, "removed", "removed."))
                if cursor is not None:
                    for g in ghosts:
                        cursor.addnext(g)
                        cursor = g
                else:
                    pending.extend(ghosts)
            if pending:
                self._place_orphans(old_dom_parent, pending, new_parent)
        return out

    def _place_orphans(self, old_dom_parent, ghosts, new_parent):
        target = None
        pid = old_dom_parent.get("id")
        if pid:
            found = self.new_main.xpath("self::*[@id=$i] | .//*[@id=$i]", i=pid)
            target = found[0] if found else None
        if target is None and new_parent is not None and has_class(old_dom_parent, "impl-items"):
            head = new_parent.extent[0]
            if head.tag == "details":
                items = [c for c in head if isinstance(c.tag, str) and has_class(c, "impl-items")]
                if items:
                    target = items[0]
                else:
                    target = head.makeelement("div", {"class": "impl-items"})
                    head.append(target)
        if target is None:
            h2 = old_dom_parent.getprevious()
            if h2 is not None and h2.tag == "h2" and h2.get("id"):
                found = self.new_main.xpath("./h2[@id=$i]", i=h2.get("id"))
                if found:
                    nxt = found[0].getnext()
                    if nxt is not None and nxt.tag == old_dom_parent.tag:
                        target = nxt
                else:
                    self._append_main(ghost(h2))
                    target = self.new_main.makeelement(old_dom_parent.tag, dict(old_dom_parent.attrib))
                    self._append_main(target)
        if target is None:
            if self.orphans is None:
                h2 = self.new_main.makeelement("h2", {"class": "section-header rdd-removed", "id": "rdd-removed-items"})
                h2.text = "Removed items"
                self._append_main(h2)
                self.orphans = self.new_main.makeelement("div", {"class": "rdd-orphans"})
                self._append_main(self.orphans)
            target = self.orphans
        for g in ghosts:
            target.append(g)

    def _append_main(self, el):
        last = self.new_main[-1] if len(self.new_main) else None
        if last is not None and last.tag == "script":
            last.addprevious(el)
        else:
            self.new_main.append(el)

    # -- sidebar -----------------------------------------------------------

    def _mark_toc(self):
        for a in self.new_doc.xpath('//nav[contains(@class,"sidebar")]//a[starts-with(@href,"#")]'):
            status = self.status_by_id.get(a.get("href")[1:])
            if status:
                add_class(a, "rdd-link")
                add_class(a, "rdd-link-" + status)
                a.set("data-rdd-badge", {"added": "new", "modified": "changed"}.get(status, status))


def diff_page(old_bytes: bytes, new_bytes: bytes):
    """Returns (annotated html bytes or None if unchanged, list[Change])."""
    old_doc, new_doc = parse(old_bytes), parse(new_bytes)
    if main_content(old_doc) is None or main_content(new_doc) is None:
        return None, []
    changes = PageDiff(old_doc, new_doc).run()
    if not changes:
        return None, []
    return serialize(new_doc), changes
