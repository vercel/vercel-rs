from __future__ import annotations

import argparse
from collections import Counter
import hashlib
import os
import shutil
import subprocess
import sys
import webbrowser
from pathlib import Path

from .tree import INDEX, run


def _report(pages, out: Path, open_browser: bool) -> None:
    counts = sum((p.tally() for p in pages), Counter())
    print(f"{sum(counts.values())} changes on {len(pages)} pages "
          f"({counts['added']} added, {counts['removed']} removed, {counts['modified']} modified)")
    index = out / INDEX
    print(f"wrote {index}")
    if open_browser:
        webbrowser.open(index.resolve().as_uri())


def cmd_dirs(args) -> None:
    pages = run(args.old, args.new, args.out, args.old_label, args.new_label, args.force)
    _report(pages, args.out, args.open)


def _git(*argv, cwd=None) -> str:
    return subprocess.run(["git", *argv], cwd=cwd, check=True, capture_output=True, text=True).stdout.strip()


def _cargo_doc(cwd: Path, target: Path, extra: list[str]) -> Path:
    shutil.rmtree(target / "doc", ignore_errors=True)
    cmd = ["cargo", "doc", "--no-deps", "--target-dir", str(target), *extra]
    print(f"+ (in {cwd}) {' '.join(cmd)}", file=sys.stderr)
    subprocess.run(cmd, cwd=cwd, check=True)
    return target / "doc"


def cmd_git(args) -> None:
    top = Path(_git("rev-parse", "--show-toplevel"))
    sub = Path.cwd().resolve().relative_to(top.resolve())
    cache_home = Path(os.environ.get("XDG_CACHE_HOME") or Path.home() / ".cache")
    work = cache_home / "rustdoc-diff" / hashlib.sha256(str(top).encode()).hexdigest()[:16]
    work.mkdir(parents=True, exist_ok=True)
    out = args.out
    extra = args.cargo_args

    worktrees = []

    def checkout(rev: str, name: str) -> Path:
        wt = work / name
        if wt.exists():
            subprocess.run(["git", "worktree", "remove", "--force", str(wt)], cwd=top, capture_output=True)
            shutil.rmtree(wt, ignore_errors=True)
        _git("worktree", "add", "--detach", str(wt), rev, cwd=top)
        worktrees.append(wt)
        return wt / sub

    try:
        old_doc = _cargo_doc(checkout(args.base, "wt-old"), work / "target-old", extra)
        new_src = checkout(args.head, "wt-new") if args.head else Path.cwd()
        new_doc = _cargo_doc(new_src, work / "target-new", extra)
    finally:
        for wt in worktrees:
            subprocess.run(["git", "worktree", "remove", "--force", str(wt)], cwd=top, capture_output=True)

    old_label = _git("rev-parse", "--short", args.base, cwd=top)
    new_label = _git("rev-parse", "--short", args.head, cwd=top) if args.head else "working tree"
    pages = run(old_doc, new_doc, out, args.old_label or old_label, args.new_label or new_label, args.force)
    _report(pages, out, args.open)


def main(argv=None) -> None:
    ap = argparse.ArgumentParser(prog="rustdoc-diff", description=__doc__)
    sub = ap.add_subparsers(dest="cmd", required=True)

    common = argparse.ArgumentParser(add_help=False)
    common.add_argument("--old-label", help="name for the old side (default: crate version or git rev)")
    common.add_argument("--new-label", help="name for the new side")
    common.add_argument("--force", action="store_true", help="replace OUT even if it is not a previous rustdoc-diff output")
    common.add_argument("--open", action="store_true", help="open the change index in a browser")

    d = sub.add_parser("dirs", parents=[common], help="diff two rustdoc output directories (e.g. two target/doc trees)")
    d.add_argument("old", type=Path)
    d.add_argument("new", type=Path)
    d.add_argument("-o", "--out", type=Path, required=True)
    d.set_defaults(func=cmd_dirs)

    g = sub.add_parser(
        "git", parents=[common],
        help="build docs for a base rev and the working tree (or --head), then diff",
        epilog="Arguments after -- are passed to cargo doc, e.g. `rustdoc-diff git main -o out -- -p mycrate --all-features`.",
    )
    g.add_argument("base", help="git revision to compare against")
    g.add_argument("--head", help="revision for the new side (default: the working tree)")
    g.add_argument("-o", "--out", type=Path, required=True)
    g.set_defaults(func=cmd_git)

    argv = sys.argv[1:] if argv is None else list(argv)
    cargo_args = []
    if "--" in argv:
        split = argv.index("--")
        argv, cargo_args = argv[:split], argv[split + 1 :]
    args = ap.parse_args(argv)
    args.cargo_args = cargo_args
    try:
        args.func(args)
    except subprocess.CalledProcessError as e:
        sys.exit(f"error: {' '.join(map(str, e.cmd))} failed with status {e.returncode}" + (f"\n{e.stderr}" if e.stderr else ""))


if __name__ == "__main__":
    main()
