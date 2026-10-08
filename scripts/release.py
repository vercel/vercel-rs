#!/usr/bin/env python3
"""Release controller. Run only from trusted main; all mutations are explicit.

GitHub stores controller state on automation/release-state. This script uses the
Git database API, never persists a token in git config and never executes PR code.
"""

import argparse
import base64
import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.parse
import urllib.request
import uuid

from release_policy import (ACK, CRATES, Version, choose_version, classify_existing,
                            closure_action, eligible, migration_note, parse_title,
                            rewrite_manifest)

STATE_BRANCH = "automation/release-state"
STATE_PATH = ".github/release-state.json"
CANDIDATE_PATH = ".github/release-candidate.json"
CONFIG_PATH = ".github/release.json"
REQUIRED_CHECKS = ("fmt / clippy / docs", "msrv", "musl static + scratch",
                   "lat.md knowledge graph", "workflow security (zizmor)",
                   "release policy", "release controller tests",
                   "test (ubuntu-latest)", "test (macos-latest)", "test (windows-latest)")


def command(*args, cwd=None):
    return subprocess.check_output(args, cwd=cwd, text=True).strip()


def json_text(value):
    return json.dumps(value, indent=2, sort_keys=True) + "\n"


def request_json(url, method="GET", data=None, token=None, missing=False):
    headers = {"User-Agent": "vercel-rs-release-controller", "Accept": "application/json"}
    if token:
        headers["Authorization"] = f"Bearer {token}"
        headers["X-GitHub-Api-Version"] = "2022-11-28"
    payload = json.dumps(data).encode() if data is not None else None
    if payload:
        headers["Content-Type"] = "application/json"
    for attempt in range(4):
        try:
            with urllib.request.urlopen(urllib.request.Request(url, payload, headers, method=method),
                                        timeout=30) as response:
                body = response.read()
                return json.loads(body) if body else None
        except urllib.error.HTTPError as error:
            if error.code == 404 and missing:
                return None
            # Only repeat safe reads; writes are reconciled on the next run.
            if method == "GET" and (error.code == 429 or error.code >= 500) and attempt < 3:
                time.sleep(2 ** attempt)
                continue
            raise RuntimeError(f"{method} {url}: HTTP {error.code}; retry the workflow after fixing access/service issues") from None
        except (urllib.error.URLError, TimeoutError):
            if method == "GET" and attempt < 3:
                time.sleep(2 ** attempt)
                continue
            raise RuntimeError(f"{method} {url}: network failure; retry the workflow") from None


class GitHub:
    def __init__(self, repo):
        if not re.fullmatch(r"[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+", repo):
            raise ValueError("Invalid repository")
        self.repo = repo
        self.token = os.environ["GH_TOKEN"]

    def api(self, path, method="GET", data=None, missing=False):
        return request_json(f"https://api.github.com/repos/{self.repo}/{path}", method,
                            data, self.token, missing)

    def pages(self, path):
        items = []
        separator = "&" if "?" in path else "?"
        for page in range(1, 1000):
            result = self.api(f"{path}{separator}per_page=100&page={page}")
            if not isinstance(result, list):
                raise ValueError("Expected paginated list")
            items.extend(result)
            if len(result) < 100:
                return items
        raise ValueError("Pagination exceeded safe limit")

    def file(self, path, ref, missing=False):
        result = self.api(f"contents/{path}?ref={urllib.parse.quote(ref, safe='')}", missing=missing)
        if result is None:
            return None
        return base64.b64decode(result["content"]).decode()

    def commit_files(self, parent, files, message):
        base = self.api(f"git/commits/{parent}")
        tree = self.api("git/trees", "POST", {"base_tree": base["tree"]["sha"], "tree": [
            {"path": path, "mode": "100644", "type": "blob", "content": content}
            for path, content in files.items()]})
        return self.api("git/commits", "POST", {
            "message": message, "tree": tree["sha"], "parents": [parent]})["sha"]

    def writable(self, login):
        permission = self.api(f"collaborators/{urllib.parse.quote(login, safe='')}/permission")
        return permission["permission"] in {"admin", "write", "maintain"}


class Store:
    def __init__(self, github):
        self.github = github
        ref = github.api(f"git/ref/heads/{STATE_BRANCH}", missing=True)
        self.revision = ref["object"]["sha"] if ref else None
        content = github.file(STATE_PATH, self.revision, missing=True) if ref else None
        self.state = json.loads(content) if content else {
            "schema": 1, "candidates": [], "publications": [], "dismissed_source": None}
        if self.state["schema"] != 1:
            raise ValueError("Unknown release state schema")

    def save(self):
        parent = self.revision or self.github.api("git/ref/heads/main")["object"]["sha"]
        commit = self.github.commit_files(parent, {STATE_PATH: json_text(self.state)}, "chore: record release state")
        if self.revision:
            self.github.api(f"git/refs/heads/{STATE_BRANCH}", "PATCH", {"sha": commit, "force": False})
        else:
            self.github.api("git/refs", "POST", {"ref": f"refs/heads/{STATE_BRANCH}", "sha": commit})
        self.revision = commit


def registry_versions(repo, require_names=True):
    """Fail closed on a foreign name; hyphens and underscores collide on crates.io."""
    versions = {}
    expected = f"https://github.com/{repo}".lower()
    for crate in CRATES:
        result = request_json(f"https://crates.io/api/v1/crates/{crate}", missing=True)
        if result is None:
            versions[crate] = []
            continue
        repository = (result["crate"].get("repository") or "").rstrip("/").removesuffix(".git").lower()
        if repository != expected:
            if not require_names:
                print(f"{crate}: foreign registry name; no valid API baseline. Publication requires transfer or rename.")
                versions[crate] = []
                continue
            raise ValueError(f"crates.io name {crate!r} is occupied by {repository or 'an unknown project'}. "
                             "Hyphens and underscores are equivalent. Arrange a transfer/update its repository metadata "
                             "or rename the crate before preparing releases.")
        versions[crate] = result["versions"]
    return versions


def changes_since(github, baseline, source):
    if baseline:
        comparison = github.api(f"compare/{baseline}...{source}")
        if comparison["status"] not in {"ahead", "identical"}:
            raise ValueError("Release baseline is not an ancestor of main")
        commits = []
        for page in range(1, 1000):
            batch = github.api(f"compare/{baseline}...{source}?per_page=100&page={page}")["commits"]
            commits.extend(batch)
            if len(batch) < 100:
                break
        else:
            raise ValueError("Unreleased history exceeded safe pagination limit")
        if len(commits) != comparison["total_commits"]:
            raise ValueError("Incomplete commit comparison; retry preparation")
    else:
        # First release is explicit bootstrapping; no imaginary registry baseline.
        return [{"kind": "feat", "scope": "blob", "breaking": False,
                 "description": "Initial Vercel Rust SDK release", "title": "feat(blob): initial SDK", "note": ""}]
    changes = []
    for commit in commits:
        title = commit["commit"]["message"].splitlines()[0]
        if title.startswith("chore: release "):
            continue
        files = []
        for page in range(1, 31):
            batch = github.api(f"commits/{commit['sha']}?per_page=100&page={page}").get("files", [])
            files.extend(batch)
            if len(batch) < 100:
                break
        else:
            raise ValueError("Commit exceeds GitHub's 3000-file limit; review eligibility manually")
        if not eligible([file["filename"] for file in files]):
            continue
        change = parse_title(re.sub(r" \(#\d+\)$", "", title))
        # Merge commits themselves do not carry conventional titles; require squash merging eligible PRs.
        change["title"] = title
        associated = github.pages(f"commits/{commit['sha']}/pulls")
        merged = [pr for pr in associated if pr.get("merged_at") and pr["base"]["ref"] == "main"]
        if change["breaking"]:
            if not merged:
                raise ValueError(f"Breaking commit {commit['sha']} needs a merged PR with migration notes")
            change["note"] = migration_note(merged[0]["body"])
        else:
            change["note"] = ""
        changes.append(change)
    return changes


def all_consumed(versions):
    return [version["num"] for entries in versions.values() for version in entries]


def check_approval(github, pr, breaking):
    if breaking and ACK not in (pr.get("body") or ""):
        raise ValueError("Release PR requires the maintainer breaking-change acknowledgment checkbox")
    latest = {}
    for review in github.pages(f"pulls/{pr['number']}/reviews"):
        if review["state"] in {"APPROVED", "CHANGES_REQUESTED", "DISMISSED"}:
            latest[review["user"]["login"]] = review
    if not any(review["state"] == "APPROVED" and review["commit_id"] == pr["head"]["sha"]
               and github.writable(login) for login, review in latest.items()):
        raise ValueError("A maintainer must approve the current release PR head")


def successful_ci(github, sha):
    # Only the expected CI workflow can authorize shipping, not a similarly named external check.
    result = github.api(f"actions/workflows/ci.yml/runs?head_sha={sha}&per_page=100")
    runs = result["workflow_runs"]
    completed = [run for run in runs if run["status"] == "completed"]
    if not completed:
        return False
    latest = max(completed, key=lambda run: run["id"])
    if latest["conclusion"] != "success":
        return False
    jobs = github.api(f"actions/runs/{latest['id']}/jobs?per_page=100")["jobs"]
    return all(any(job["name"] == name and job["conclusion"] == "success" for job in jobs)
               for name in REQUIRED_CHECKS)


def candidate_body(metadata):
    notes = "\n".join(f"- {change['title']}\n{change['note']}" for change in metadata["changes"])
    breaking = any(change["breaking"] for change in metadata["changes"])
    return (f"## Release {metadata['version']}\n\n"
            f"Generated from `{metadata['source']}`. Channel: **{metadata['channel']}**.\n\n"
            f"## Changes and migration notes\n\n{notes}\n\n"
            "## Release approval\n\n"
            "A maintainer must approve the current head; refreshed contents need a new approval.\n"
            + (ACK.replace("[x]", "[ ]") + "\n" if breaking else "No listed breaking changes.\n")
            + "\nClosing an initial promotion restores alpha; closing an ordinary candidate dismisses it "
            "until the next eligible change or manual request. See CONTRIBUTING.md#releases.\n")


def worktree(sha):
    directory = tempfile.mkdtemp(prefix="vercel-release-")
    subprocess.run(["git", "worktree", "add", "--detach", directory, sha], check=True, stdout=subprocess.DEVNULL)
    return Path(directory)


def remove_worktree(directory):
    subprocess.run(["git", "worktree", "remove", "--force", str(directory)], check=True)


def prepare_files(source, metadata, config):
    directory = worktree(source)
    try:
        manifest = directory / "Cargo.toml"
        manifest.write_text(rewrite_manifest(manifest.read_text(), metadata["version"]))
        config = dict(config)
        if metadata["channel"] == "stable":
            config["channel"] = "stable"
        (directory / CONFIG_PATH).write_text(json_text(config))
        (directory / CANDIDATE_PATH).write_text(json_text(metadata))
        notes = "\n".join(f"- {change['title']}\n{change['note']}" for change in metadata["changes"])
        for crate in CRATES:
            path = directory / f"crates/{crate}/CHANGELOG.md"
            old = path.read_text() if path.exists() else f"# {crate} changelog\n\n"
            path.write_text(f"# {crate} changelog\n\n## {metadata['version']}\n\n{notes}\n\n" +
                            old.split("\n", 1)[1].lstrip())
        subprocess.run(["cargo", "update", "--workspace"], cwd=directory, check=True)
        paths = ["Cargo.toml", "Cargo.lock", CONFIG_PATH, CANDIDATE_PATH,
                 *(f"crates/{crate}/CHANGELOG.md" for crate in CRATES)]
        return {path: (directory / path).read_text() for path in paths}
    finally:
        remove_worktree(directory)


def reconcile(github, store, requested_target=None, manual=False, supersede=None, discover_only=False):
    state = store.state
    source = github.api("git/ref/heads/main")["object"]["sha"]
    config = json.loads(github.file(CONFIG_PATH, source))
    restore_alpha = False
    active = None
    # Recover PR creation after a write succeeded but its response/state save failed.
    for candidate in state["candidates"]:
        if candidate.get("terminal"):
            if candidate.get("number"):
                old = github.api(f"pulls/{candidate['number']}")
                if old["state"] == "open":
                    github.api(f"pulls/{old['number']}", "PATCH", {"state": "closed"})
            continue
        if not candidate.get("number"):
            prs = github.pages(f"pulls?state=all&head={github.repo.split('/')[0]}:{candidate['branch']}")
            if prs:
                candidate["number"] = prs[0]["number"]
            else:
                candidate["number"] = github.api("pulls", "POST", {
                    "head": candidate["branch"], "base": "main", "title": f"chore: release {candidate['version']}",
                    "body": candidate_body(candidate["metadata"])})["number"]
            store.save()
        pr = github.api(f"pulls/{candidate['number']}")
        if pr["state"] == "open" and candidate.get("pending_update"):
            update = candidate["pending_update"]
            current = github.api(f"git/ref/heads/{candidate['branch']}")["object"]["sha"]
            if current == candidate["head"]:
                github.api(f"git/refs/heads/{candidate['branch']}", "PATCH", {"sha": update["head"], "force": True})
            elif current != update["head"]:
                raise ValueError("Release branch changed during an interrupted update; close it and prepare again")
            candidate.update(candidate.pop("pending_update"))
            candidate["body_head"] = None
            store.save()
        if pr["state"] == "open" and candidate.get("body_head") != candidate["head"]:
            github.api(f"pulls/{candidate['number']}", "PATCH", {
                "title": f"chore: release {candidate['version']}", "body": candidate_body(candidate["metadata"])})
            candidate["body_head"] = candidate["head"]
            store.save()
            pr = github.api(f"pulls/{candidate['number']}")
        if pr.get("merged_at"):
            if pr["head"]["sha"] != candidate["head"]:
                raise ValueError("Merged release head differs from the recorded generated candidate")
            check_approval(github, pr, any(change["breaking"] for change in candidate["metadata"]["changes"]))
            sha = pr["merge_commit_sha"]
            actual = json.loads(github.file(CANDIDATE_PATH, sha))
            if actual != candidate["metadata"]:
                raise ValueError("Merged candidate metadata differs from approved release")
            superseded = actual.get("supersedes")
            if superseded:
                old_record = next((item for item in state["publications"]
                                   if item["version"] == superseded and item["status"] == "pending"), None)
                if old_record is None:
                    raise ValueError("Reviewed recovery does not identify a pending release")
                old_record["status"] = "superseded"
            state["publications"].append({"version": candidate["version"], "commit": sha,
                "source": candidate["source"], "pr": candidate["number"], "status": "pending",
                "checksums": {}, "completed": [], "metadata": actual})
            candidate["terminal"] = "merged"
            store.save()
        elif pr["state"] == "closed":
            action = closure_action(candidate, config["channel"], True)
            restore_alpha |= action == "restore-alpha"
            if action == "dismiss":
                state["dismissed_source"] = candidate["source"]
            candidate["terminal"] = "canceled" if action == "restore-alpha" else "dismissed"
            store.save()
        else:
            if active:
                raise ValueError("Multiple active candidates; reconcile state before preparing")
            active = candidate
    if discover_only:
        return
    pending = [record for record in state["publications"] if record["status"] == "pending"]
    if pending and not supersede:
        print(f"Publication {pending[0]['version']} is pending; rerun Publish release. Code changes remain queued.")
        return
    if supersede and (len(pending) != 1 or pending[0]["version"] != supersede):
        raise ValueError("supersedes must identify the one pending publication")
    baseline = next((record["commit"] for record in reversed(state["publications"])
                     if record["status"] == "complete"), None)
    changes = changes_since(github, baseline, source)
    if not changes and not requested_target and not supersede:
        print("No eligible changes to release.")
        return
    if not manual and not restore_alpha and not active and state["dismissed_source"]:
        newer = changes_since(github, state["dismissed_source"], source)
        if not newer:
            print("Candidate dismissed; waiting for an eligible change or manual preparation.")
            return
    target = requested_target or (active.get("target") if active else None)
    versions = registry_versions(github.repo)
    version = choose_version(config, all_consumed(versions), state["publications"], changes, target)
    if active and active["source"] == source and active["version"] == version and not supersede:
        print(f"Release PR #{active['number']} is already current.")
        return
    metadata = {"version": version, "channel": "stable" if Version.parse(version).stable else "alpha",
                "source": source, "changes": changes, "supersedes": supersede}
    files = prepare_files(source, metadata, config)
    head = github.commit_files(source, files, f"chore: release {version}")
    if active:
        branch = active["branch"]
        # Own generated branch only; the head must still match our last write.
        current = github.api(f"git/ref/heads/{branch}")["object"]["sha"]
        if current != active["head"]:
            raise ValueError("Release branch was edited outside automation; close it and request preparation again")
        active["pending_update"] = {"head": head, "source": source, "version": version, "target": target,
                                    "promotion": bool(target and config["channel"] == "alpha"), "metadata": metadata}
        if supersede:
            pending[0]["paused_for_recovery"] = True
        store.save()  # Journal before the branch write; either side of an interrupted write is recoverable.
        github.api(f"git/refs/heads/{branch}", "PATCH", {"sha": head, "force": True})
        active.update(active.pop("pending_update"))
        active["body_head"] = None
        store.save()
        github.api(f"pulls/{active['number']}", "PATCH", {
            "title": f"chore: release {version}", "body": candidate_body(metadata)})
        active["body_head"] = head
        store.save()
    else:
        branch = f"automation/release-{uuid.uuid4().hex[:12]}"
        candidate = {"branch": branch, "head": head, "source": source, "version": version, "target": target,
                     "promotion": bool(target and config["channel"] == "alpha"), "metadata": metadata}
        github.api("git/refs", "POST", {"ref": f"refs/heads/{branch}", "sha": head})
        state["candidates"].append(candidate)
        if supersede:
            pending[0]["paused_for_recovery"] = True
        state["dismissed_source"] = None
        store.save()
        candidate["number"] = github.api("pulls", "POST", {
            "head": branch, "base": "main", "title": f"chore: release {version}",
            "body": candidate_body(metadata)})["number"]
        candidate["body_head"] = head
        store.save()
        if restore_alpha:
            for old in reversed(state["candidates"][:-1]):
                if old.get("terminal") == "canceled":
                    github.api(f"issues/{old['number']}/comments", "POST", {
                        "body": f"Promotion canceled. Alpha release candidate: #{candidate['number']}. Nothing published."})
                    break
    print(f"Prepared {version}; review the release PR before publication.")


def registry_checksum(crate, version):
    result = request_json(f"https://crates.io/api/v1/crates/{crate}/{version}", missing=True)
    return result["version"]["checksum"] if result else None


def sparse_visible(crate, version, checksum):
    normalized = crate.lower()
    url = f"https://index.crates.io/{normalized[:2]}/{normalized[2:4]}/{normalized}"
    try:
        with urllib.request.urlopen(urllib.request.Request(url, headers={
                "User-Agent": "vercel-rs-release-controller", "Cache-Control": "no-cache"}), timeout=30) as response:
            entries = [json.loads(line) for line in response.read().decode().splitlines()]
    except urllib.error.HTTPError as error:
        if error.code == 404:
            return False
        raise
    match = next((entry for entry in entries if entry["vers"] == version), None)
    if match is None:
        return False
    classify_existing(checksum, match["cksum"])
    return True


def wait_registry(crate, version, checksum):
    for attempt in range(12):
        existing = registry_checksum(crate, version)
        if existing:
            classify_existing(checksum, existing)
            if sparse_visible(crate, version, checksum):
                return
        time.sleep(min(2 ** attempt, 30))
    raise ValueError(f"{crate} {version} not visible yet; rerun publication")


def finalize(github, record):
    tag = f"v{record['version']}"
    existing = github.api(f"git/ref/tags/{tag}", missing=True)
    if existing:
        obj = existing["object"]
        if obj["type"] == "tag":
            obj = github.api(f"git/tags/{obj['sha']}")["object"]
        if obj["sha"] != record["commit"]:
            raise ValueError("Release tag points to a different commit; refusing overwrite")
    else:
        github.api("git/refs", "POST", {"ref": f"refs/tags/{tag}", "sha": record["commit"]})
    release = github.api(f"releases/tags/{tag}", missing=True)
    prerelease = not Version.parse(record["version"]).stable
    if release:
        if release["prerelease"] != prerelease or release["draft"]:
            raise ValueError("Existing GitHub release has conflicting channel/draft state")
    else:
        github.api("releases", "POST", {"tag_name": tag, "name": tag, "prerelease": prerelease,
                   "body": candidate_body(record["metadata"]), "generate_release_notes": False})


def publish(github, store, manual=False):
    # Discover merged candidates without preparing a new candidate in the publisher.
    # Reconciliation blocks on pending publication and does not switch its version.
    reconcile(github, store, discover_only=True)
    state = store.state
    records = [record for record in state["publications"] if record["status"] == "pending"]
    if not records:
        print("No approved publication is pending.")
        return
    record = records[0]
    recovery = any(not item.get("terminal") and item["metadata"].get("supersedes") == record["version"]
                   for item in state["candidates"])
    if recovery:
        print("Publication paused while its recovery PR is open. Merge recovery, or close it before resuming the original.")
        return
    if record.get("paused_for_recovery"):
        if not manual:
            print("Recovery was canceled; explicitly run operation=publish to resume the original approved release.")
            return
        record.pop("paused_for_recovery")
        store.save()
    if not successful_ci(github, record["commit"]):
        print("Waiting for successful CI on the exact approved release commit; no publication attempted.")
        return
    registry_versions(github.repo)  # Name ownership/repository preflight before using publishing credentials.
    pr = github.api(f"pulls/{record['pr']}")
    check_approval(github, pr, any(change["breaking"] for change in record["metadata"]["changes"]))
    supersedes = record["metadata"].get("supersedes")
    if supersedes:
        old = next((item for item in state["publications"] if item["version"] == supersedes), None)
        if old is None or old["status"] not in {"pending", "superseded"}:
            raise ValueError("Recovery record does not identify an incomplete release")
        old["status"] = "superseded"
        store.save()
    directory = worktree(record["commit"])
    try:
        for crate in CRATES:
            checksum = record["checksums"].get(crate)
            existing = registry_checksum(crate, record["version"])
            if existing:
                classify_existing(checksum, existing)
                wait_registry(crate, record["version"], checksum)
            else:
                subprocess.run(["cargo", "package", "-p", crate, "--locked"], cwd=directory, check=True)
                archive = directory / f"target/package/{crate}-{record['version']}.crate"
                actual = hashlib.sha256(archive.read_bytes()).hexdigest()
                if checksum and checksum != actual:
                    raise ValueError("Rebuilt package differs from approved checksum; use reviewed recovery")
                record["checksums"][crate] = actual
                store.save()  # Identity must be durable BEFORE upload.
                subprocess.run(["cargo", "publish", "-p", crate, "--locked"], cwd=directory, check=True)
                wait_registry(crate, record["version"], actual)
            if crate not in record["completed"]:
                record["completed"].append(crate)
                store.save()
        finalize(github, record)
        record["status"] = "complete"
        store.save()
        print(f"Published {record['version']} and finalized its GitHub release.")
    finally:
        remove_worktree(directory)


def check_pr(github, number, semver=False):
    pr = github.api(f"pulls/{number}")
    title = parse_title(pr["title"])
    if title["breaking"]:
        migration_note(pr["body"])
    candidate_path = Path(CANDIDATE_PATH)
    candidate = json.loads(candidate_path.read_text()) if candidate_path.exists() else None
    # Metadata inherited from a previous release is not a new candidate.
    is_release = pr["head"]["ref"].startswith("automation/release-") and pr["title"].startswith("chore: release ")
    store = Store(github) if is_release or semver else None
    if is_release:
        if not candidate:
            raise ValueError("Missing release candidate metadata")
        recorded = next((item for item in store.state["candidates"]
                         if item.get("number") == number and not item.get("terminal")), None)
        if recorded is None or recorded["head"] != pr["head"]["sha"] or recorded["metadata"] != candidate:
            raise ValueError("Release PR is not the current recorded automation candidate")
        check_approval(github, pr, any(change["breaking"] for change in candidate["changes"]))
    if not semver:
        return
    versions = registry_versions(github.repo, require_names=False)
    for crate in CRATES:
        own_versions = []
        known = {record["version"]: record.get("checksums", {}).get(crate)
                 for record in store.state["publications"]}
        for version in versions[crate]:
            # A transferred crate can retain another project's immutable old
            # versions. Only packages matching our durable upload receipts are
            # SDK compatibility baselines; other versions still consume numbers.
            if not known.get(version["num"]) or known[version["num"]] != version.get("checksum"):
                continue
            try:
                own_versions.append(Version.parse(version["num"]))
            except ValueError:
                continue
        stable = [version for version in own_versions if version.stable]
        baseline = max(stable or own_versions, default=None)
        if baseline is None:
            print(f"{crate}: first release, no API baseline")
            continue
        feature_sets = [[], ["--features", "blocking"]] if crate == "vercel-blob" else [[]]
        for features in feature_sets:
            arguments = ["cargo", "semver-checks", "check-release", "-p", crate,
                         "--baseline-version", str(baseline), "--default-features", *features]
            # Allow compatible additions while detecting major API violations;
            # a major version in the manifest must not hide an undisclosed break.
            # Pinned v0.51.0 uses 100 for completed lint failures and 101 for
            # tool/build failures. Stable candidates also check the actual bump.
            result = subprocess.run([*arguments, "--release-type", "minor"])
            if result.returncode not in {0, 100}:
                raise ValueError(f"{crate}: semver analysis could not complete")
            if result.returncode == 100:
                if is_release:
                    if not any(change["breaking"] for change in candidate["changes"]):
                        raise ValueError("API break is not documented in release changes")
                    check_approval(github, pr, True)
                elif not title["breaking"]:
                    raise ValueError("Detected API break: mark PR title with ! and add migration notes")
            if is_release and Version.parse(candidate["version"]).stable:
                actual_bump = subprocess.run(arguments)
                if actual_bump.returncode:
                    raise ValueError(f"{crate}: stable release version is insufficient or analysis failed")


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("action", choices=["prepare", "publish", "check-pr"])
    parser.add_argument("--target")
    parser.add_argument("--manual", action="store_true")
    parser.add_argument("--supersedes")
    parser.add_argument("--pr", type=int)
    parser.add_argument("--semver", action="store_true")
    args = parser.parse_args()
    github = GitHub(os.environ["GITHUB_REPOSITORY"])
    if args.action == "check-pr":
        if not args.pr:
            parser.error("--pr is required")
        check_pr(github, args.pr, args.semver)
    else:
        store = Store(github)
        if args.action == "prepare":
            reconcile(github, store, args.target, args.manual, args.supersedes)
        else:
            publish(github, store, manual=args.manual)
            # Immediately prepare queued changes after successful shipping; pending
            # records still block selection, and this never authorizes an upload.
            reconcile(github, store)


if __name__ == "__main__":
    try:
        main()
    except (ValueError, RuntimeError, subprocess.CalledProcessError) as error:
        print(f"Release stopped: {error}", file=sys.stderr)
        sys.exit(1)
