"""Offline tests for the release state machine and its shipping boundary."""

import copy
import hashlib
import json
from pathlib import Path
import sys
import tempfile
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import release
from release_policy import (ACK, CRATES, Version, choose_version, classify_existing,
                            closure_action, eligible, migration_note, minimum_stable,
                            parse_title, rewrite_manifest)

CHANGE = {"kind": "fix", "scope": "blob", "breaking": False,
          "description": "fix upload", "title": "fix(blob): fix upload", "note": ""}
CONFIG = {"channel": "alpha", "alpha_base": "0.1.0"}


class MemoryStore:
    def __init__(self, candidates=None, publications=None):
        self.state = {"schema": 1, "candidates": candidates or [],
                      "publications": publications or [], "dismissed_source": None}
        self.saves = []

    def save(self):
        self.saves.append(copy.deepcopy(self.state))


class FakeGitHub:
    repo = "vercel/vercel-rs"

    def __init__(self, config=None):
        self.config = config or dict(CONFIG)
        self.main = "main-sha"
        self.refs = {}
        self.prs = {}
        self.writes = []
        self.metadata = {}
        self.counter = 0
        self.reviews = []
        self.maintainers = {"maintainer"}

    def api(self, path, method="GET", data=None, missing=False):
        if method != "GET":
            self.writes.append((path, method, data))
        if path == "git/ref/heads/main":
            return {"object": {"sha": self.main}}
        if path == f"git/ref/heads/{release.STATE_BRANCH}" and missing:
            return None
        if path.startswith("git/ref/heads/"):
            return {"object": {"sha": self.refs[path.removeprefix("git/ref/heads/")]}}
        if path == "git/refs" and method == "POST":
            self.refs[data["ref"].removeprefix("refs/heads/")] = data["sha"]
            return {}
        if path.startswith("git/refs/heads/") and method == "PATCH":
            self.refs[path.removeprefix("git/refs/heads/")] = data["sha"]
            return {}
        if path == "pulls" and method == "POST":
            number = len(self.prs) + 1
            self.prs[number] = {"number": number, "state": "open", "merged_at": None,
                                "head": {"ref": data["head"], "sha": self.refs[data["head"]]},
                                "body": data["body"], "title": data["title"]}
            return self.prs[number]
        if path.startswith("pulls/"):
            number = int(path.split("/")[1])
            if method == "PATCH":
                self.prs[number].update(data)
                branch = self.prs[number]["head"]["ref"]
                self.prs[number]["head"]["sha"] = self.refs[branch]
            return self.prs[number]
        if path.startswith("issues/") and method == "POST":
            return {}
        raise AssertionError((path, method, data))

    def pages(self, path):
        if path.endswith("/reviews"):
            return self.reviews
        if path.startswith("pulls?"):
            branch = path.split(":")[-1]
            return [pr for pr in self.prs.values() if pr["head"]["ref"] == branch]
        raise AssertionError(path)

    def file(self, path, ref, missing=False):
        if path == release.CONFIG_PATH:
            return json.dumps(self.config)
        if path == release.CANDIDATE_PATH:
            return json.dumps(self.metadata[ref])
        raise AssertionError((path, ref))

    def commit_files(self, parent, files, message):
        self.counter += 1
        return f"generated-{self.counter}"

    def writable(self, login):
        return login in self.maintainers


def fixture_candidate(github, store, promotion=True, closed=False):
    metadata = {"version": "0.1.0" if promotion else "0.1.0-alpha.1",
                "channel": "stable" if promotion else "alpha", "source": "source-sha",
                "changes": [dict(CHANGE)], "supersedes": None}
    candidate = {"branch": "automation/release-old", "head": "head-sha", "source": "source-sha",
                 "version": metadata["version"], "promotion": promotion,
                 "target": "0.1.0" if promotion else None, "metadata": metadata, "number": 1,
                 "body_head": "head-sha"}
    store.state["candidates"].append(candidate)
    github.refs[candidate["branch"]] = candidate["head"]
    github.prs[1] = {"number": 1, "state": "closed" if closed else "open", "merged_at": None,
                     "head": {"ref": candidate["branch"], "sha": candidate["head"]},
                     "body": release.candidate_body(metadata), "title": "chore: release " + metadata["version"]}
    return candidate


class RulesTests(unittest.TestCase):
    # @lat: [[release-tests#Release Tests#Versions And Dependencies]]
    def test_versions_and_manifest_requirements(self):
        self.assertLess(Version.parse("0.1.0-alpha.2"), Version.parse("0.1.0-alpha.10"))
        self.assertLess(Version.parse("0.1.0-alpha.10"), Version.parse("0.1.0"))
        for invalid in ("v0.1.0", "01.1.0", "0.1.0-alpha.01", "0.1.0+build", "0.1.0-rc.1", "a"):
            with self.subTest(invalid=invalid), self.assertRaises(ValueError):
                Version.parse(invalid)
        manifest = rewrite_manifest((Path(__file__).resolve().parents[2] / "Cargo.toml").read_text(), "0.1.0")
        alpha = rewrite_manifest(manifest, "0.1.0-alpha.1")
        self.assertIn('version = "0.1.0-alpha.1"\n', alpha)
        self.assertEqual(alpha.count('version = "=0.1.0-alpha.1"'), 2)
        stable = rewrite_manifest(alpha, "0.1.0")
        self.assertEqual(stable, manifest)
        self.assertEqual(choose_version(CONFIG, [], [], [CHANGE]), "0.1.0-alpha.1")
        self.assertEqual(choose_version(CONFIG, ["0.1.0-alpha.9"],
                                       [{"version": "0.1.0-alpha.10"}], [CHANGE]), "0.1.0-alpha.11")

    def test_stable_bumps_and_invalid_targets(self):
        breaking = dict(CHANGE, breaking=True)
        feature = dict(CHANGE, kind="feat")
        for previous, change, expected in (("0.1.2", CHANGE, "0.1.3"), ("0.1.2", feature, "0.1.3"),
                                           ("0.1.2", breaking, "0.2.0"), ("1.1.2", feature, "1.2.0"),
                                           ("1.1.2", breaking, "2.0.0")):
            self.assertEqual(str(minimum_stable(previous, [change])), expected)
        self.assertEqual(choose_version(CONFIG, ["0.1.0-alpha.4"], [], [CHANGE], "0.1.0"), "0.1.0")
        for target in ("0.1.0-alpha.5", "0.1.0", "0.0.9"):
            with self.assertRaises(ValueError):
                choose_version(CONFIG, ["0.1.0"], [], [breaking], target)
        self.assertEqual(choose_version({"channel": "stable"}, ["0.1.0"], [], [breaking]), "0.2.0")

    # @lat: [[release-tests#Release Tests#Breaking Change Disclosure]]
    def test_breaking_title_and_migration_note(self):
        self.assertTrue(parse_title("feat(core)!: change retry configuration")["breaking"])
        self.assertFalse(parse_title("fix(blob): fix upload")["breaking"])
        with self.assertRaises(ValueError):
            parse_title("Fix stuff")
        template = "## Breaking changes & migration\n<!-- describe old/new usage -->\n\n## Checklist\n"
        for body in (template, template.replace("<!-- describe old/new usage -->", "None"), "notes outside section"):
            with self.assertRaises(ValueError):
                migration_note(body)
        self.assertEqual(migration_note(template.replace("<!-- describe old/new usage -->", "Use RetryPolicy instead of RetryConfig.")),
                         "Use RetryPolicy instead of RetryConfig.")
        self.assertFalse(eligible(["lat.md/releases.md", ".github/workflows/ci.yml"]))
        self.assertTrue(eligible(["crates/vercel-blob/src/client.rs"]))
        self.assertFalse(eligible(["crates/vercel/src/lib.rs"]))

    def test_closure_and_checksum_rules(self):
        self.assertEqual(closure_action({"promotion": True}, "alpha", True), "restore-alpha")
        self.assertEqual(closure_action({"promotion": True}, "alpha", False), "dismiss")
        self.assertEqual(closure_action({"promotion": True}, "stable", True), "dismiss")
        self.assertEqual(closure_action({"merged": True}, "alpha", True), "publish")
        self.assertEqual(classify_existing("expected", None), "upload")
        self.assertEqual(classify_existing("expected", "expected"), "skip")
        for expected in (None, "different"):
            with self.assertRaises(ValueError):
                classify_existing(expected, "expected")


class ReconciliationTests(unittest.TestCase):
    def setUp(self):
        self.github = FakeGitHub()
        self.store = MemoryStore()
        self.patches = [patch.object(release, "changes_since", return_value=[dict(CHANGE)]),
                        patch.object(release, "registry_versions", return_value={crate: [] for crate in CRATES}),
                        patch.object(release, "prepare_files", return_value={"Cargo.toml": "generated"})]
        self.changes = self.patches[0].start()
        self.registry = self.patches[1].start()
        self.files = self.patches[2].start()
        self.addCleanup(patch.stopall)

    # @lat: [[release-tests#Release Tests#Candidate Cancellation And Reconciliation]]
    def test_closed_promotion_restores_one_alpha_and_links_it(self):
        candidate = fixture_candidate(self.github, self.store, closed=True)
        release.reconcile(self.github, self.store)
        self.assertEqual(candidate["terminal"], "canceled")
        new = self.store.state["candidates"][-1]
        self.assertEqual(new["version"], "0.1.0-alpha.1")
        self.assertIsNone(new["target"])
        self.assertTrue(any(path == "issues/1/comments" for path, _, _ in self.github.writes))
        release.reconcile(self.github, self.store)
        self.assertEqual(len(self.github.prs), 2)

    def test_close_replacement_does_not_reopen_until_new_change_or_manual_request(self):
        fixture_candidate(self.github, self.store, promotion=False, closed=True)
        self.changes.side_effect = lambda github, baseline, source: [] if baseline == "source-sha" else [CHANGE]
        release.reconcile(self.github, self.store)
        release.reconcile(self.github, self.store)
        self.assertEqual(len(self.github.prs), 1)
        release.reconcile(self.github, self.store, manual=True)
        self.assertEqual(len(self.github.prs), 2)

    def test_close_empty_promotion_does_not_create_empty_alpha(self):
        fixture_candidate(self.github, self.store, closed=True)
        self.changes.return_value = []
        release.reconcile(self.github, self.store)
        self.assertEqual(len(self.github.prs), 1)

    def test_repeated_preparation_and_changed_target_update_one_pr(self):
        release.reconcile(self.github, self.store, "0.1.0", manual=True)
        release.reconcile(self.github, self.store, "0.1.0", manual=True)
        self.assertEqual(len(self.github.prs), 1)
        release.reconcile(self.github, self.store, "0.2.0", manual=True)
        self.assertEqual(len(self.github.prs), 1)
        self.assertEqual(self.store.state["candidates"][0]["version"], "0.2.0")
        before = copy.deepcopy(self.store.state)
        with self.assertRaises(ValueError):
            release.reconcile(self.github, self.store, "invalid", manual=True)
        self.assertEqual(before, self.store.state)

    def test_updates_preserve_stable_target_and_reset_acknowledgment(self):
        candidate = fixture_candidate(self.github, self.store)
        self.github.prs[1]["body"] += "\n" + ACK
        release.reconcile(self.github, self.store)
        self.assertEqual(candidate["version"], "0.1.0")
        self.assertNotIn(ACK, self.github.prs[1]["body"])
        self.assertNotEqual(candidate["head"], "head-sha")

    def test_reopened_canceled_candidate_is_closed_not_promoted(self):
        candidate = fixture_candidate(self.github, self.store)
        candidate["terminal"] = "canceled"
        release.reconcile(self.github, self.store)
        self.assertEqual(self.github.prs[1]["state"], "closed")
        self.assertEqual(self.store.state["candidates"][-1]["version"], "0.1.0-alpha.1")

    def test_after_promotion_closure_remains_stable(self):
        self.github.config = {"channel": "stable", "alpha_base": "0.1.0"}
        candidate = fixture_candidate(self.github, self.store, closed=True)
        candidate["promotion"] = False
        self.registry.return_value = {crate: [{"num": "0.1.0"}] for crate in CRATES}
        self.changes.side_effect = lambda github, baseline, source: [] if baseline == "source-sha" else [CHANGE]
        release.reconcile(self.github, self.store)
        self.assertEqual(len(self.github.prs), 1)
        release.reconcile(self.github, self.store, manual=True)
        self.assertEqual(self.store.state["candidates"][-1]["version"], "0.1.1")

    def test_pending_publication_blocks_version_selection_not_code_changes(self):
        self.store.state["publications"] = [{"version": "0.1.0-alpha.1", "status": "pending"}]
        release.reconcile(self.github, self.store)
        self.files.assert_not_called()
        self.registry.assert_not_called()
        with self.assertRaises(ValueError):
            release.reconcile(self.github, self.store, supersede="wrong", manual=True)
        release.reconcile(self.github, self.store, supersede="0.1.0-alpha.1", manual=True)
        self.assertEqual(self.store.state["candidates"][-1]["version"], "0.1.0-alpha.2")
        self.assertEqual(self.store.state["publications"][0]["status"], "pending")

    def test_pr_creation_response_failure_is_reconciled(self):
        release.reconcile(self.github, self.store)
        self.store.state["candidates"][0].pop("number")
        release.reconcile(self.github, self.store)
        self.assertEqual(len(self.github.prs), 1)
        self.assertEqual(self.store.state["candidates"][0]["number"], 1)

    def test_interrupted_branch_update_is_recovered_on_either_side_of_write(self):
        for already_written in (False, True):
            with self.subTest(already_written=already_written):
                github = FakeGitHub()
                store = MemoryStore()
                candidate = fixture_candidate(github, store)
                update = {"head": "next-head", "source": github.main, "version": "0.1.0", "target": "0.1.0",
                          "promotion": True, "metadata": dict(candidate["metadata"], source=github.main)}
                candidate["pending_update"] = update
                if already_written:
                    github.refs[candidate["branch"]] = "next-head"
                release.reconcile(github, store)
                self.assertNotIn("pending_update", candidate)
                self.assertEqual(candidate["head"], "next-head")
                self.assertEqual(candidate["body_head"], "next-head")
                self.assertEqual(len(github.prs), 1)

    def test_manual_release_branch_edits_fail_closed(self):
        candidate = fixture_candidate(self.github, self.store)
        self.github.refs[candidate["branch"]] = "unexpected-edit"
        with self.assertRaisesRegex(ValueError, "edited outside automation"):
            release.reconcile(self.github, self.store)

    def test_merged_recovery_supersedes_old_record_only_after_approval(self):
        old = {"version": "0.1.0-alpha.1", "status": "pending"}
        self.store.state["publications"].append(old)
        candidate = fixture_candidate(self.github, self.store, promotion=False)
        candidate["version"] = "0.1.0-alpha.2"
        candidate["metadata"]["version"] = candidate["version"]
        candidate["metadata"]["supersedes"] = old["version"]
        self.github.prs[1].update({"merged_at": "now", "merge_commit_sha": "approved-commit"})
        self.github.metadata["approved-commit"] = candidate["metadata"]
        with patch.object(release, "check_approval") as approval:
            release.reconcile(self.github, self.store, discover_only=True)
            approval.assert_called_once()
        self.assertEqual(old["status"], "superseded")
        self.assertEqual(self.store.state["publications"][-1]["commit"], "approved-commit")


class SemverTests(unittest.TestCase):
    def test_tool_errors_never_count_as_acknowledged_breaks(self):
        github = FakeGitHub()
        github.prs[1] = {"number": 1, "title": "feat(core)!: change retry configuration",
                         "body": "## Breaking changes & migration\nUse RetryPolicy instead of RetryConfig.",
                         "head": {"ref": "feature/retry", "sha": "head"}}
        versions = {"vercel-core": [{"num": "0.1.0-alpha.1", "checksum": "known"}], "vercel-blob": []}
        store = MemoryStore(publications=[{"version": "0.1.0-alpha.1", "checksums": {"vercel-core": "known"}}])
        with patch.object(release, "registry_versions", return_value=versions), \
             patch.object(release, "Store", return_value=store), \
             patch.object(release.subprocess, "run") as cargo:
            cargo.return_value.returncode = 100
            release.check_pr(github, 1, semver=True)
            self.assertIn("--default-features", cargo.call_args.args[0])
            self.assertIn("--release-type", cargo.call_args.args[0])
            cargo.return_value.returncode = 101
            with self.assertRaisesRegex(ValueError, "could not complete"):
                release.check_pr(github, 1, semver=True)
            cargo.return_value.returncode = 100
            github.prs[1]["title"] = "feat(core): change retry configuration"
            with self.assertRaisesRegex(ValueError, "mark PR title"):
                release.check_pr(github, 1, semver=True)

    def test_transferred_foreign_versions_are_not_api_baselines(self):
        github = FakeGitHub()
        github.prs[1] = {"number": 1, "title": "fix(blob): fix upload", "body": "",
                         "head": {"ref": "feature/upload", "sha": "head"}}
        versions = {"vercel-core": [], "vercel-blob": [{"num": "0.1.0", "checksum": "foreign"}]}
        with patch.object(release, "registry_versions", return_value=versions), \
             patch.object(release, "Store", return_value=MemoryStore()), \
             patch.object(release.subprocess, "run") as cargo:
            release.check_pr(github, 1, semver=True)
        cargo.assert_not_called()

    def test_exact_ci_requires_every_expected_job(self):
        github = FakeGitHub()
        run = {"id": 1, "status": "completed", "conclusion": "success"}
        jobs = [{"name": name, "conclusion": "success"} for name in release.REQUIRED_CHECKS]
        with patch.object(github, "api", side_effect=[{"workflow_runs": [run]}, {"jobs": jobs}]):
            self.assertTrue(release.successful_ci(github, "approved"))
        with patch.object(github, "api", side_effect=[{"workflow_runs": [run]}, {"jobs": jobs[:-1]}]):
            self.assertFalse(release.successful_ci(github, "approved"))


class ShippingTests(unittest.TestCase):
    def setUp(self):
        self.github = FakeGitHub()
        self.record = {"version": "0.1.0-alpha.1", "commit": "approved-sha", "pr": 1,
                       "status": "pending", "checksums": {}, "completed": [],
                       "metadata": {"changes": [CHANGE], "supersedes": None}}
        self.store = MemoryStore(publications=[self.record])
        self.github.prs[1] = {"number": 1}
        self.directory = Path(tempfile.mkdtemp())
        self.addCleanup(lambda: __import__("shutil").rmtree(self.directory))

    # @lat: [[release-tests#Release Tests#Approved Publication And Recovery]]
    def test_publish_exact_commit_in_order_and_persist_checksum_before_upload(self):
        calls = []
        def cargo(args, cwd=None, check=None):
            calls.append(args)
            crate = args[args.index("-p") + 1]
            if args[1] == "package":
                path = self.directory / f"target/package/{crate}-{self.record['version']}.crate"
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_bytes(crate.encode())
            if args[1] == "publish":
                self.assertIn(crate, self.store.saves[-1]["publications"][0]["checksums"])
        with patch.object(release, "reconcile") as reconcile, \
             patch.object(release, "successful_ci", return_value=True), \
             patch.object(release, "registry_versions"), patch.object(release, "check_approval"), \
             patch.object(release, "worktree", return_value=self.directory) as checkout, \
             patch.object(release, "remove_worktree"), patch.object(release, "registry_checksum", return_value=None), \
             patch.object(release, "wait_registry"), patch.object(release, "finalize") as finalize, \
             patch.object(release.subprocess, "run", side_effect=cargo):
            release.publish(self.github, self.store)
        checkout.assert_called_once_with("approved-sha")
        reconcile.assert_called_once_with(self.github, self.store, discover_only=True)
        self.assertEqual([args[args.index("-p") + 1] for args in calls if args[1] == "publish"], list(CRATES))
        self.assertEqual(self.record["status"], "complete")
        finalize.assert_called_once()

    def test_partial_retry_skips_matching_core_and_rejects_foreign_checksum(self):
        self.record["checksums"]["vercel-core"] = "core-checksum"
        with patch.object(release, "reconcile"), patch.object(release, "successful_ci", return_value=True), \
             patch.object(release, "registry_versions"), patch.object(release, "check_approval"), \
             patch.object(release, "worktree", return_value=self.directory), patch.object(release, "remove_worktree"), \
             patch.object(release, "registry_checksum", side_effect=["core-checksum", "wrong-blob"]), \
             patch.object(release, "wait_registry") as wait, patch.object(release.subprocess, "run") as cargo:
            with self.assertRaisesRegex(ValueError, "conflicts"):
                release.publish(self.github, self.store)
        wait.assert_called_once_with("vercel-core", self.record["version"], "core-checksum")
        cargo.assert_not_called()
        self.assertEqual(self.record["status"], "pending")

    def test_metadata_failure_retries_without_uploading_again(self):
        self.record["checksums"] = {crate: crate + "-checksum" for crate in CRATES}
        with patch.object(release, "reconcile"), patch.object(release, "successful_ci", return_value=True), \
             patch.object(release, "registry_versions"), patch.object(release, "check_approval"), \
             patch.object(release, "worktree", return_value=self.directory), patch.object(release, "remove_worktree"), \
             patch.object(release, "registry_checksum", side_effect=lambda crate, version: crate + "-checksum"), \
             patch.object(release, "wait_registry"), patch.object(release.subprocess, "run") as cargo, \
             patch.object(release, "finalize", side_effect=[RuntimeError("service unavailable"), None]):
            with self.assertRaises(RuntimeError):
                release.publish(self.github, self.store)
            self.assertEqual(self.record["status"], "pending")
            release.publish(self.github, self.store)
        cargo.assert_not_called()
        self.assertEqual(self.record["status"], "complete")

    def test_recovery_pauses_original_until_explicit_resume_after_closure(self):
        self.store.state["candidates"] = [{"metadata": {"supersedes": self.record["version"]}}]
        self.record["paused_for_recovery"] = True
        with patch.object(release, "reconcile"), patch.object(release, "successful_ci", return_value=False) as ci:
            release.publish(self.github, self.store, manual=True)
            ci.assert_not_called()
            self.store.state["candidates"][0]["terminal"] = "dismissed"
            release.publish(self.github, self.store)
            ci.assert_not_called()
            self.assertTrue(self.record["paused_for_recovery"])
            release.publish(self.github, self.store, manual=True)
            ci.assert_called_once()
        self.assertNotIn("paused_for_recovery", self.record)

    def test_conflicting_tag_is_never_overwritten(self):
        with patch.object(self.github, "api", return_value={"object": {"type": "commit", "sha": "wrong"}}) as api:
            with self.assertRaisesRegex(ValueError, "different commit"):
                release.finalize(self.github, self.record)
        self.assertEqual(api.call_count, 1)

    def test_unsuccessful_ci_cannot_publish(self):
        with patch.object(release, "reconcile"), patch.object(release, "successful_ci", return_value=False), \
             patch.object(release, "registry_versions") as registry, patch.object(release, "worktree") as checkout:
            release.publish(self.github, self.store)
        registry.assert_not_called()
        checkout.assert_not_called()

    # @lat: [[release-tests#Release Tests#Registry And Approval Boundaries]]
    def test_foreign_name_and_stale_approval_fail_closed(self):
        foreign = {"crate": {"repository": "https://github.com/lancedb/lance"}, "versions": [{"num": "0.1.0"}]}
        with patch.object(release, "request_json", return_value=foreign):
            with self.assertRaisesRegex(ValueError, "occupied"):
                release.registry_versions(self.github.repo)
            self.assertEqual(release.registry_versions(self.github.repo, require_names=False),
                             {crate: [] for crate in CRATES})
        pr = {"number": 1, "body": ACK, "head": {"sha": "current"}}
        self.github.reviews = [{"state": "APPROVED", "commit_id": "old", "user": {"login": "maintainer"}}]
        with self.assertRaises(ValueError):
            release.check_approval(self.github, pr, True)
        self.github.reviews[0]["commit_id"] = "current"
        release.check_approval(self.github, pr, True)
        pr["body"] = ""
        with self.assertRaises(ValueError):
            release.check_approval(self.github, pr, True)
        pr["body"] = ACK
        self.github.reviews.append({"state": "CHANGES_REQUESTED", "commit_id": "current", "user": {"login": "maintainer"}})
        with self.assertRaises(ValueError):
            release.check_approval(self.github, pr, True)


if __name__ == "__main__":
    unittest.main()
