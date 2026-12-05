"""Diff two rustdoc output directories into an annotated copy of the new one."""

from __future__ import annotations

import json
import re
import shutil
import sys
from collections import Counter
from dataclasses import dataclass, field
from html import escape
from importlib import resources
from pathlib import Path

from .page import Change, diff_page

MARKER = "rdd-data.js"
INDEX = "rdd-index.html"
MAIN_RE = re.compile(rb'<section id="main-content"[^>]*>')
VERSION_RE = re.compile(rb'<span class="version">([^<]*)</span>')
RUSTDOC_RE = re.compile(rb'data-rustdoc-version="([^"]*)"')
BADGE = {"added": "+", "removed": "−", "modified": "~", "context": ""}


@dataclass
class Page:
    path: str
    status: str  # added | removed | modified
    changes: list = field(default_factory=list)
    also: list = field(default_factory=list)

    @property
    def kind(self) -> str:
        parts = self.path.split("/")
        stem = parts[-1].removesuffix(".html")
        if stem == "index":
            return "crate" if len(parts) == 2 else "mod"
        return stem.split(".", 1)[0]

    @property
    def name(self) -> str:
        parts = self.path.split("/")
        stem = parts[-1].removesuffix(".html")
        if stem == "index":
            return "::".join(parts[:-1])
        return "::".join(parts[:-1] + [stem.split(".", 1)[-1]])

    def tally(self) -> Counter:
        """Changes on this page by status. A whole page added or removed is one change."""
        if self.status != "modified":
            return Counter({self.status: 1})
        out = Counter()
        for c in self.changes:
            for x in c.walk():
                # A module-table row for an item with its own page is counted on that page.
                if x.status != "context" and not x.anchor.removeprefix("removed.").startswith("item."):
                    out[x.status] += 1
        return out

    def count(self) -> int:
        return sum(self.tally().values())


def docs_only(c: Change) -> bool:
    if c.status == "context":
        return all(docs_only(x) for x in c.children)
    return c.status == "modified" and set(c.flags) <= {"docs"} and all(docs_only(x) for x in c.children)


def crate_dirs(root: Path) -> list[str]:
    return sorted(p.name for p in root.iterdir() if p.is_dir() and (p / "all.html").exists())


def list_pages(root: Path) -> dict[str, Path]:
    out = {}
    for crate in crate_dirs(root):
        for p in (root / crate).rglob("*.html"):
            out[p.relative_to(root).as_posix()] = p
    return out


def _first_match(root: Path, regex) -> str | None:
    for crate in crate_dirs(root):
        m = regex.search((root / crate / "index.html").read_bytes())
        if m:
            return m.group(1).decode()
    return None


def _inject(data: bytes, rel: str, banner: str | None = None) -> bytes:
    up = "../" * rel.count("/")
    head = (
        f'<link rel="stylesheet" href="{up}rdd.css">'
        f'<script defer src="{up}{MARKER}"></script>'
        f'<script defer src="{up}rdd.js"></script></head>'
    ).encode()
    data = data.replace(b"</head>", head, 1)
    if banner:
        data = MAIN_RE.sub(lambda m: m.group(0) + banner.encode(), data, count=1)
    return data


def _banner(status: str, label: str) -> str:
    text = "New in" if status == "added" else "Removed in"
    return f'<div class="rdd-banner rdd-{status}" data-rdd="{status}">{text} {escape(label)}</div>'


def prepare_out(new_root: Path, out: Path, force: bool) -> None:
    if out.exists() and any(out.iterdir()):
        if not (out / MARKER).exists() and not force:
            sys.exit(f"error: {out} exists and is not a rustdoc-diff output; pass --force to replace it")
        shutil.rmtree(out)
    shutil.copytree(new_root, out)


def run(old_root: Path, new_root: Path, out: Path, old_label=None, new_label=None, force=False):
    for r in (old_root, new_root):
        if not crate_dirs(r):
            sys.exit(f"error: {r} does not look like a rustdoc output directory (expected e.g. target/doc)")
    old_rd, new_rd = _first_match(old_root, RUSTDOC_RE), _first_match(new_root, RUSTDOC_RE)
    if old_rd != new_rd:
        print(f"warning: trees were built by different rustdoc versions ({old_rd} vs {new_rd}); expect noise", file=sys.stderr)
    single = len(set(crate_dirs(old_root)) | set(crate_dirs(new_root))) == 1
    old_label = old_label or (single and _first_match(old_root, VERSION_RE)) or "old"
    new_label = new_label or (single and _first_match(new_root, VERSION_RE)) or "new"

    prepare_out(new_root, out, force)
    old_pages, new_pages = list_pages(old_root), list_pages(new_root)
    pages = []
    for rel in sorted(set(old_pages) | set(new_pages)):
        dest = out / rel
        if rel not in old_pages:
            data = new_pages[rel].read_bytes()
            if MAIN_RE.search(data):
                pages.append(Page(rel, "added"))
                data = _inject(data, rel, _banner("added", new_label))
            dest.write_bytes(data)
        elif rel not in new_pages:
            data = old_pages[rel].read_bytes()
            if MAIN_RE.search(data):
                pages.append(Page(rel, "removed"))
                data = _inject(data, rel, _banner("removed", new_label))
            dest.parent.mkdir(parents=True, exist_ok=True)
            dest.write_bytes(data)
        else:
            old_data, new_data = old_pages[rel].read_bytes(), new_pages[rel].read_bytes()
            changes = []
            if old_data != new_data:
                result, changes = diff_page(old_data, new_data)
                if changes:
                    new_data = result
                    pages.append(Page(rel, "modified", changes))
            dest.write_bytes(_inject(new_data, rel))

    # rustdoc's --enable-index-page crate list sits above the crate directories.
    top = out / "index.html"
    if top.exists():
        top.write_bytes(_inject(top.read_bytes(), "index.html"))

    assets = resources.files("rustdoc_diff") / "assets"
    for name in ("rdd.css", "rdd.js"):
        (out / name).write_bytes((assets / name).read_bytes())
    data = {
        "old": old_label,
        "new": new_label,
        "index": INDEX,
        "pages": [{"path": p.path, "name": p.name, "status": p.status, "n": p.count()} for p in pages],
    }
    (out / MARKER).write_text("window.RDD = " + json.dumps(data) + ";\n")
    report = dict(data, pages=[
        {"path": p.path, "name": p.name, "kind": p.kind, "status": p.status, "changes": [c.to_json() for c in p.changes]}
        for p in pages
    ])
    (out / "rdd-report.json").write_text(json.dumps(report, indent=1))
    (out / INDEX).write_text(render_index(out, pages, old_label, new_label))
    return pages


# -- index page ------------------------------------------------------------


def _dedupe(pages: list[Page]) -> list[Page]:
    """Fold pages that show the same item under another path (re-exports)."""
    seen, out = {}, []
    for p in pages:
        key = (p.path.rsplit("/", 1)[-1], p.status, json.dumps([c.to_json() for c in p.changes]))
        if p.status == "modified" and key in seen:
            seen[key].also.append(p)
        else:
            seen[key] = p
            out.append(p)
    return out


def _collapsible(row: str, kids: str) -> str:
    if not kids:
        return f'<div class="rdd-row">{row}</div>'
    return f'<details open><summary class="rdd-row">{row}</summary><ul>{kids}</ul></details>'


def _render_change(c: Change, path: str) -> str:
    cls = f"rdd-c rdd-c-{c.status}" + (" rdd-docs-only" if docs_only(c) else "")
    tags = "".join(f'<span class="rdd-tag">{escape(f)}</span>' for f in c.flags if f not in ("sig", "decl"))
    kids = "".join(_render_change(x, path) for x in c.children)
    row = (
        f'<span class="rdd-badge rdd-c-{c.status}">{BADGE[c.status]}</span>'
        f'<span class="rdd-kind">{escape(c.kind)}</span> '
        f'<a href="{escape(path)}#{escape(c.anchor)}"><code>{c.label}</code></a>{tags}'
    )
    return f'<li class="{cls}">{_collapsible(row, kids)}</li>'


def render_index(out: Path, pages: list[Page], old_label: str, new_label: str) -> str:
    def static(pattern):
        found = sorted((out / "static.files").glob(pattern))
        return "static.files/" + found[0].name if found else ""

    groups = _dedupe(pages)
    n = sum((p.tally() for p in groups), Counter())
    total = sum(n.values())
    body = []
    for p in sorted(groups, key=lambda p: p.name):
        cls = f"rdd-page rdd-c-{p.status}"
        if p.status == "modified" and all(docs_only(c) for c in p.changes):
            cls += " rdd-docs-only"
        also = ""
        if p.also:
            links = ", ".join(f'<a href="{escape(a.path)}">{escape(a.name)}</a>' for a in p.also)
            also = f' <span class="rdd-also">also at {links}</span>'
        kids = "".join(_render_change(c, p.path) for c in p.changes)
        row = (
            f'<span class="rdd-badge rdd-c-{p.status}">{BADGE[p.status]}</span>'
            f'<span class="rdd-kind">{escape(p.kind)}</span> '
            f'<a href="{escape(p.path)}">{escape(p.name)}</a>{also}'
        )
        body.append(f'<section class="{cls}">{_collapsible(row, kids)}</section>')
    if not body:
        body.append("<p>No differences found.</p>")
    return f"""<!DOCTYPE html>
<html lang="en"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width, initial-scale=1.0">
<title>Doc changes: {escape(old_label)} → {escape(new_label)}</title>
<link rel="stylesheet" href="{static('normalize-*.css')}"><link rel="stylesheet" href="{static('rustdoc-*.css')}">
<meta name="rustdoc-vars" data-root-path="./" data-static-root-path="./static.files/" data-current-crate="" data-themes="" data-resource-suffix="">
<script src="{static('storage-*.js')}"></script>
<link rel="stylesheet" href="rdd.css"></head>
<body class="rdd-index"><main>
<h1>Documentation changes <span class="rdd-range">{escape(old_label)} → {escape(new_label)}</span></h1>
<p class="rdd-summary">{total} change{'' if total == 1 else 's'} on {len(groups)} page{'' if len(groups) == 1 else 's'}:
<span class="rdd-c-added">{n['added']} added</span>,
<span class="rdd-c-removed">{n['removed']} removed</span>,
<span class="rdd-c-modified">{n['modified']} modified</span>.
<label><input type="checkbox" id="rdd-hide-docs"> Hide docs-only changes</label>
<button type="button" id="rdd-collapse">Collapse all</button></p>
{''.join(body)}
</main>
<script>
document.getElementById("rdd-hide-docs").addEventListener("change", e => document.body.classList.toggle("rdd-hide-docs", e.target.checked));
document.getElementById("rdd-collapse").addEventListener("click", e => {{
	const open = e.target.textContent !== "Collapse all";
	for (const d of document.querySelectorAll("main details")) d.open = open;
	e.target.textContent = open ? "Collapse all" : "Expand all";
}});
</script>
</body></html>
"""
