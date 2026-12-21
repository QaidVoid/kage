"""Offline fixture checks of release_hold.py and the rebuild precondition.

Run `python3 .github/scripts/release_hold_test.py`. It needs bash.
"""

import json
import os
import shutil
import subprocess
import sys
import tempfile
import textwrap
import tomllib
import unittest
from pathlib import Path

SCRIPT = Path(__file__).resolve().with_name("release_hold.py")
REPOSITORY = SCRIPT.parents[2]
RECORD = ".github/release-hold.toml"
RELEASE_BRANCH = "release-plz-2026-01-01T00-00-00Z"
IDENTITY = "example/kage"
OWNER_ID = 1
OTHER_ID = 2
ACTIONS_APP_ID = 15368
OTHER_APP_ID = 99


def run(workflow, **changes):
    """Returns a completed workflow run with the given changes."""
    return {
        "id": 9001,
        "run_number": 41,
        "run_attempt": 1,
        "status": "completed",
        "path": f".github/workflows/{workflow}.yml",
    } | changes


def pull(number, branch):
    """Returns an open PR from the given branch."""
    return {"number": number, "state": "open", "head": {"ref": branch}}


def release(number, tag, draft=False):
    """Returns a release of the given tag."""
    return {"id": number, "tag_name": tag, "draft": draft, "prerelease": False}


def totals(pulls=1, releases=3, tags=3):
    """Returns the GraphQL response with the independent totals."""
    return {
        "data": {
            "repository": {
                "nameWithOwner": IDENTITY,
                "pullRequests": {"totalCount": pulls},
                "releases": {"totalCount": releases},
                "refs": {"totalCount": tags},
            }
        }
    }


def ruleset(target, ref, rules):
    """Returns an active repository ruleset without bypass actors."""
    return {
        "id": 7,
        "name": "release hold",
        "target": target,
        "source_type": "Repository",
        "source": IDENTITY,
        "enforcement": "active",
        "bypass_actors": [],
        "conditions": {"ref_name": {"include": [ref], "exclude": []}},
        "rules": rules,
    }


def publisher():
    """Returns the attested publisher that every crate should have."""
    return {
        "repository": IDENTITY,
        "workflow": "release-plz.yml",
        "environment": "release",
    }


def complete_evidence():
    """Returns the evidence of a repository with every control in place.

    The environment has the documented fields of the REST response, which
    do not include the administrator bypass.
    """
    return {
        "repository.json": totals(),
        "release-plz-runs.json": [
            {"total_count": 1, "workflow_runs": [run("release-plz")]}
        ],
        "release-runs.json": [{"total_count": 1, "workflow_runs": [run("release")]}],
        "pulls.json": [[pull(12, "fix-resize")]],
        "tags.json": [[{"name": "nightly"}, {"name": "v0.1.0"}], [{"name": "v0.2.0+b.1"}]],
        "releases.json": [
            [release(1, "nightly"), release(2, "v0.1.0"), release(3, "v0.2.0+b.1")]
        ],
        "release-owner.json": {"id": OWNER_ID, "type": "User"},
        "environment.json": {
            "id": 5,
            "name": "release",
            "created_at": "2026-01-01T00:00:00Z",
            "updated_at": "2026-01-01T00:00:00Z",
            "protection_rules": [
                {
                    "id": 6,
                    "type": "required_reviewers",
                    "prevent_self_review": False,
                    "reviewers": [{"type": "User", "reviewer": {"id": OWNER_ID}}],
                }
            ],
            "deployment_branch_policy": None,
        },
        "tag-ruleset.json": ruleset(
            "tag",
            "refs/tags/v*",
            [{"type": "creation"}, {"type": "update"}, {"type": "deletion"}],
        ),
        "github-actions-app.json": {"id": ACTIONS_APP_ID, "slug": "github-actions"},
        "main-ruleset.json": ruleset(
            "branch",
            "refs/heads/main",
            [
                {
                    "type": "required_status_checks",
                    "parameters": {
                        "strict_required_status_checks_policy": False,
                        "required_status_checks": [
                            {
                                "context": "release hold",
                                "integration_id": ACTIONS_APP_ID,
                            }
                        ],
                    },
                }
            ],
        ),
        "attestations.json": {
            "release_owner_captured_evidence": True,
            "administrators_cannot_bypass_release_environment": True,
            "scratch_verification_passed": True,
            "crates_not_on_crates_io": [],
            "crates_io_publishers": {"alpha": [publisher()], "beta": [publisher()]},
        },
    }


class ReleaseHoldTest(unittest.TestCase):
    """Runs the script from a scratch repository with two published crates."""

    def setUp(self):
        scratch = tempfile.TemporaryDirectory()
        self.addCleanup(scratch.cleanup)
        self.root = Path(scratch.name)
        self.script = self.root / ".github/scripts/release_hold.py"
        self.script.parent.mkdir(parents=True)
        shutil.copy(SCRIPT, self.script)
        for name, extra in (("alpha", ""), ("beta", ""), ("tool", "publish = false\n")):
            crate = self.root / "crates" / name
            crate.mkdir(parents=True)
            (crate / "Cargo.toml").write_text(f'[package]\nname = "{name}"\n{extra}')

    def hold(self):
        (self.root / RECORD).write_text('reason = "fixture"\n')

    def run_script(self, *arguments):
        return subprocess.run(
            [sys.executable, "-I", self.script, *arguments],
            capture_output=True,
            text=True,
            check=False,
        )

    def pull_request(self, branch, action="opened"):
        event = self.root / "event.json"
        event.write_text(
            json.dumps(
                {
                    "action": action,
                    "pull_request": pull(12, branch) | {"title": "chore: release v1.2.3"},
                }
            )
        )
        return self.run_script("pull-request", event)

    def preflight(self, evidence):
        directory = Path(tempfile.mkdtemp(dir=self.root))
        for name, content in evidence.items():
            (directory / name).write_text(json.dumps(content))
        return self.run_script("preflight", directory)

    def assert_accepted(self, evidence):
        result = self.preflight(evidence)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn(f"ACCEPTED for {IDENTITY}", result.stdout)

    def assert_refused(self, evidence, *expected):
        result = self.preflight(evidence)
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertNotIn("ACCEPTED", result.stdout)
        self.assertIn("REFUSED", result.stdout)
        for text in expected:
            self.assertIn(text, result.stdout)
        return result.stdout

    def test_check_fails_and_names_the_record_while_held(self):
        self.hold()
        result = self.run_script("check")
        self.assertEqual(result.returncode, 1)
        self.assertIn(RECORD, result.stdout)

    def test_check_passes_without_a_record(self):
        self.assertEqual(self.run_script("check").returncode, 0)

    def test_release_pr_fails_while_held_when_opened_or_updated(self):
        self.hold()
        for action in ("opened", "synchronize", "reopened"):
            with self.subTest(action):
                result = self.pull_request(RELEASE_BRANCH, action)
                self.assertEqual(result.returncode, 1)
                self.assertIn(RECORD, result.stdout)

    def test_ordinary_pr_passes_while_held(self):
        self.hold()
        for branch in ("cutover", "fix-release-plz-config"):
            with self.subTest(branch):
                self.assertEqual(self.pull_request(branch).returncode, 0)

    def test_every_pr_passes_without_a_record(self):
        for branch in (RELEASE_BRANCH, "cutover"):
            with self.subTest(branch):
                self.assertEqual(self.pull_request(branch).returncode, 0)

    def test_preflight_accepts_every_control_in_place(self):
        self.assert_accepted(complete_evidence())

    def test_preflight_names_a_queued_rerun_on_a_later_page(self):
        evidence = complete_evidence()
        rerun = run("release-plz", id=77, run_number=7, run_attempt=2, status="queued")
        evidence["release-plz-runs.json"] = [
            {"total_count": 2, "workflow_runs": [run("release-plz")]},
            {"total_count": 2, "workflow_runs": [rerun]},
        ]
        self.assert_refused(evidence, "release-plz run #7 (id 77) is queued")

    def test_preflight_names_every_unfinished_release_run(self):
        for status in ("in_progress", "waiting", "pending", "requested"):
            with self.subTest(status):
                evidence = complete_evidence()
                evidence["release-runs.json"][0]["workflow_runs"][0]["status"] = status
                self.assert_refused(evidence, f"release run #41 (id 9001) is {status}")

    def test_preflight_refuses_runs_that_are_incomplete_or_misfiled(self):
        evidence = complete_evidence()
        evidence["release-plz-runs.json"][0]["total_count"] = 2
        evidence["release-runs.json"][0]["workflow_runs"] = [run("nightly")]
        self.assert_refused(evidence, "GitHub counts 2", "another workflow")

    def test_preflight_names_only_the_open_release_pr(self):
        evidence = complete_evidence()
        evidence["repository.json"] = totals(pulls=2)
        evidence["pulls.json"].append([pull(34, RELEASE_BRANCH)])
        output = self.assert_refused(evidence, "release PR #34")
        self.assertNotIn("#12", output)

    def test_preflight_accepts_a_repository_without_open_prs(self):
        evidence = complete_evidence()
        evidence["repository.json"] = totals(pulls=0)
        evidence["pulls.json"] = [[]]
        self.assert_accepted(evidence)

    def test_preflight_refuses_an_omitted_final_page_of_prs(self):
        evidence = complete_evidence()
        evidence["repository.json"] = totals(pulls=101)
        evidence["pulls.json"] = [[pull(n, f"fix-{n}") for n in range(1, 101)]]
        self.assert_refused(evidence, "holds 100 items, but GitHub counts 101")
        evidence["pulls.json"].append([pull(101, RELEASE_BRANCH)])
        self.assert_refused(evidence, "release PR #101")

    def test_preflight_refuses_malformed_pages(self):
        no_runs = {"total_count": 0, "workflow_runs": {}}
        for name, content in (
            ("pulls.json", []),
            ("pulls.json", {}),
            ("pulls.json", [{}]),
            ("pulls.json", [[{}]]),
            ("pulls.json", [None]),
            ("tags.json", [{}]),
            ("releases.json", [{}]),
            ("release-runs.json", []),
            ("release-runs.json", [{}]),
            ("release-runs.json", [no_runs]),
        ):
            with self.subTest(name=name, content=content):
                evidence = complete_evidence()
                evidence["repository.json"] = totals(0, 0, 0)
                evidence |= {"pulls.json": [[]], "tags.json": [[]], "releases.json": [[]]}
                evidence[name] = content
                self.assert_refused(evidence, "unusable evidence")

    def test_preflight_names_a_version_tag_without_a_release(self):
        evidence = complete_evidence()
        evidence["repository.json"] = totals(tags=5)
        evidence["tags.json"].append([{"name": "v1.2.3"}, {"name": "kage-desktop-v0.1.0"}])
        output = self.assert_refused(evidence, "v1.2.3 has no published release")
        self.assertNotIn("kage-desktop", output)

    def test_preflight_does_not_count_a_draft_as_a_release(self):
        evidence = complete_evidence()
        evidence["releases.json"][0][1]["draft"] = True
        self.assert_refused(evidence, "v0.1.0 has no published release")

    def test_preflight_refuses_an_omitted_page_of_tags_or_releases(self):
        for changes, name in (({"tags": 4}, "tags.json"), ({"releases": 4}, "releases.json")):
            with self.subTest(name):
                evidence = complete_evidence()
                evidence["repository.json"] = totals(**changes)
                self.assert_refused(evidence, f"{name}: holds 3 items")

    def test_preflight_names_a_crate_with_an_unbound_publisher(self):
        evidence = complete_evidence()
        publishers = evidence["attestations.json"]["crates_io_publishers"]
        publishers["beta"][0]["environment"] = None
        output = self.assert_refused(evidence, "publisher of beta is not bound")
        self.assertNotIn("alpha", output)

    def test_preflight_names_a_crate_that_trusts_another_repository(self):
        evidence = complete_evidence()
        publishers = evidence["attestations.json"]["crates_io_publishers"]
        publishers["beta"].append(publisher() | {"repository": "example/other"})
        output = self.assert_refused(evidence, "beta trusts a repository other than")
        self.assertNotIn("alpha", output)

    def test_preflight_names_a_crate_missing_from_the_attestation(self):
        evidence = complete_evidence()
        del evidence["attestations.json"]["crates_io_publishers"]["beta"]
        self.assert_refused(evidence, "beta has no trusted publisher")

    def test_preflight_accepts_a_crate_attested_as_not_on_crates_io(self):
        evidence = complete_evidence()
        del evidence["attestations.json"]["crates_io_publishers"]["beta"]
        evidence["attestations.json"]["crates_not_on_crates_io"] = ["beta"]
        self.assert_accepted(evidence)

    def test_preflight_refuses_each_missing_confirmation(self):
        for name in (
            "release_owner_captured_evidence",
            "administrators_cannot_bypass_release_environment",
            "scratch_verification_passed",
        ):
            for value in (False, None, "yes"):
                with self.subTest(name=name, value=value):
                    evidence = complete_evidence()
                    evidence["attestations.json"][name] = value
                    self.assert_refused(evidence, f"{name} is not confirmed")
            with self.subTest(name=name, value="omitted"):
                evidence = complete_evidence()
                del evidence["attestations.json"][name]
                self.assert_refused(evidence, f"{name} is not confirmed")

    def test_preflight_refuses_an_environment_without_a_review(self):
        evidence = complete_evidence()
        evidence["environment.json"]["protection_rules"] = []
        self.assert_refused(evidence, "no review is required")

    def test_preflight_refuses_approval_by_anyone_but_the_owner(self):
        for kind, reviewer in (("User", OTHER_ID), ("Team", OWNER_ID)):
            with self.subTest(kind):
                evidence = complete_evidence()
                rule = evidence["environment.json"]["protection_rules"][0]
                rule["reviewers"].append({"type": kind, "reviewer": {"id": reviewer}})
                self.assert_refused(evidence, "not the release owner")

    def test_preflight_refuses_owner_evidence_without_an_id(self):
        evidence = complete_evidence()
        evidence["release-owner.json"]["id"] = None
        rule = evidence["environment.json"]["protection_rules"][0]
        rule["reviewers"][0]["reviewer"]["id"] = None
        self.assert_refused(evidence, "does not identify a user account")

    def test_preflight_refuses_an_administrator_bypass_shown_by_the_api(self):
        evidence = complete_evidence()
        evidence["environment.json"]["can_admins_bypass"] = False
        self.assert_accepted(evidence)
        for value in (True, None):
            with self.subTest(value):
                evidence["environment.json"]["can_admins_bypass"] = value
                self.assert_refused(evidence, "administrators can bypass")

    def test_preflight_names_each_missing_tag_restriction(self):
        for restriction in ("creation", "update", "deletion"):
            with self.subTest(restriction):
                evidence = complete_evidence()
                tags = evidence["tag-ruleset.json"]
                tags["rules"] = [r for r in tags["rules"] if r["type"] != restriction]
                self.assert_refused(evidence, f"the {restriction} of v* tags")

    def test_preflight_refuses_a_ruleset_that_does_not_apply(self):
        everything = {"ref_name": {"include": ["~ALL"], "exclude": []}}
        for name in ("tag-ruleset.json", "main-ruleset.json"):
            for key, value, expected in (
                ("enforcement", "evaluate", "is not active"),
                ("bypass_actors", [{"actor_type": "RepositoryRole"}], "bypass actors"),
                ("conditions", everything, "does not target exactly"),
                ("target", "push", "is not a "),
                ("source", "example/other", f"does not belong to {IDENTITY}"),
                ("source_type", "Organization", f"does not belong to {IDENTITY}"),
            ):
                with self.subTest(name=name, key=key):
                    evidence = complete_evidence()
                    evidence[name][key] = value
                    self.assert_refused(evidence, f"{name}: ", expected)

    def test_preflight_refuses_a_missing_required_check(self):
        evidence = complete_evidence()
        evidence["main-ruleset.json"]["rules"] = [{"type": "deletion"}]
        self.assert_refused(evidence, "does not require the 'release hold' check")

    def test_preflight_refuses_a_check_from_another_source(self):
        wrong = {"context": "release hold", "integration_id": OTHER_APP_ID}
        right = {"context": "release hold", "integration_id": ACTIONS_APP_ID}
        for checks in ([wrong], [{"context": "release hold"}], [right, wrong]):
            with self.subTest(checks=checks):
                evidence = complete_evidence()
                rule = evidence["main-ruleset.json"]["rules"][0]
                rule["parameters"]["required_status_checks"] = checks
                self.assert_refused(evidence, "from GitHub Actions alone")

    def test_preflight_refuses_a_snapshot_of_another_app(self):
        evidence = complete_evidence()
        evidence["github-actions-app.json"] = {"id": OTHER_APP_ID, "slug": "other"}
        self.assert_refused(evidence, "does not identify GitHub Actions")

    def test_preflight_refuses_omitted_evidence(self):
        for name in complete_evidence():
            with self.subTest(name):
                evidence = complete_evidence()
                del evidence[name]
                self.assert_refused(evidence, name)

    def test_preflight_refuses_an_omitted_or_malformed_field(self):
        for name, field in (
            ("tag-ruleset.json", "bypass_actors"),
            ("main-ruleset.json", "bypass_actors"),
            ("attestations.json", "crates_not_on_crates_io"),
        ):
            with self.subTest(name=name, field=field):
                evidence = complete_evidence()
                del evidence[name][field]
                self.assert_refused(evidence, field)
                evidence[name][field] = {}
                self.assert_refused(evidence, name)

    def test_repository_uses_the_names_the_script_expects(self):
        workflow = REPOSITORY / ".github/workflows/release-hold.yml"
        self.assertIn("\n    name: release hold\n", workflow.read_text(encoding="utf-8"))
        config = tomllib.loads(
            (REPOSITORY / ".release-plz.toml").read_text(encoding="utf-8")
        )
        prefix = config["workspace"].get("pr_branch_prefix", "release-plz-")
        self.assertEqual(prefix, "release-plz-")


class RebuildPreconditionTest(unittest.TestCase):
    """Runs the step of release.yml that requires a tag and a release.

    A stub `gh` answers only the exact lookups of the fixture tag and
    release, and logs every call.
    """

    STUB = textwrap.dedent(
        """\
        #!/bin/sh
        echo "$*" >> "$GH_LOG"
        case "$*" in
          "api --silent repos/$GITHUB_REPOSITORY/git/ref/tags/$FIXTURE_TAG") ;;
          "release view $FIXTURE_RELEASE --repo $GITHUB_REPOSITORY --json tagName") ;;
          *) exit 1 ;;
        esac
        """
    )

    def setUp(self):
        scratch = tempfile.TemporaryDirectory()
        self.addCleanup(scratch.cleanup)
        self.root = Path(scratch.name)
        stub = self.root / "gh"
        stub.write_text(self.STUB)
        stub.chmod(0o755)
        workflow = REPOSITORY / ".github/workflows/release.yml"
        step = workflow.read_text(encoding="utf-8").split(
            "- name: Require an existing tag and release\n"
        )[1]
        self.step = textwrap.dedent(step.split("run: |\n")[1].split("\n\n")[0])

    def require(self, tag, existing_tag, existing_release):
        """Returns whether the step passes and the `gh` calls it made."""
        log = self.root / "calls"
        log.write_text("")
        result = subprocess.run(
            ["bash", "--noprofile", "--norc", "-eo", "pipefail", "-c", self.step],
            env={
                "PATH": f"{self.root}{os.pathsep}{os.environ['PATH']}",
                "GH_LOG": str(log),
                "GITHUB_REPOSITORY": IDENTITY,
                "FIXTURE_TAG": existing_tag,
                "FIXTURE_RELEASE": existing_release,
                "TAG": tag,
            },
            capture_output=True,
            text=True,
            check=False,
        )
        return result.returncode == 0, log.read_text()

    def test_existing_versions_can_be_rebuilt(self):
        for tag in ("v0.7.0", "v0.7.0-rc.1", "v0.7.0+build.1", "v0.7.0-rc.1+build.1"):
            with self.subTest(tag):
                passed, calls = self.require(tag, tag, tag)
                self.assertTrue(passed)
                self.assertEqual(len(calls.splitlines()), 2)

    def test_a_missing_tag_or_release_stops_the_rebuild(self):
        tag = "v0.7.0+build.1"
        self.assertFalse(self.require(tag, "v0.6.0", tag)[0])
        self.assertFalse(self.require(tag, tag, "v0.6.0")[0])

    def test_input_that_is_not_a_version_reaches_no_lookup(self):
        for tag in ("vendor", "v1.2.3/../x", "v1.2.3;id", "v1.2.3\nv1.2.3", "v1.2.3+a+b"):
            with self.subTest(tag):
                self.assertEqual(self.require(tag, tag, tag), (False, ""))


if __name__ == "__main__":
    unittest.main()
