"""Offline, read-only checks of the versioned release hold.

Usage:
  release_hold.py check
      Fails while the hold record exists.
  release_hold.py pull-request EVENT_JSON
      Fails for a release PR while the hold record exists.
  release_hold.py preflight EVIDENCE_DIR
      Fails unless the evidence shows every control the hold needs.

.github/release-hold-procedure.md describes the evidence files. Needs
Python 3.11 or newer and nothing outside its standard library.
"""

import json
import os
import sys
import tomllib
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
RECORD = ".github/release-hold.toml"
RELEASE_BRANCH_PREFIX = "release-plz-"
REQUIRED_CHECK = "release hold"
ENVIRONMENT = "release"
PUBLISHING_WORKFLOW = "release-plz.yml"
CONFIRMATIONS = (
    "release_owner_captured_evidence",
    "administrators_cannot_bypass_release_environment",
    "scratch_verification_passed",
)


def check():
    """Fails while the record exists, whatever it contains."""
    if os.path.lexists(ROOT / RECORD):
        print(
            f"::error::Versioned releases are held by {RECORD}, "
            "which states the reason and the removal condition."
        )
        return 1
    print("No release hold is in place.")
    return 0


def pull_request(event_path):
    """Applies the hold to release PRs, recognized by their head branch."""
    event = json.loads(Path(event_path).read_text(encoding="utf-8"))
    if event["pull_request"]["head"]["ref"].startswith(RELEASE_BRANCH_PREFIX):
        return check()
    print("Not a release PR.")
    return 0


def repository(load):
    """Returns the identity and the totals that other evidence must match."""
    found = load("repository.json")["data"]["repository"]
    if not found["nameWithOwner"]:
        raise ValueError("repository.json: names no repository")
    return found


def complete_items(name, pages, key, total):
    """Returns the unique items of all pages, or raises unless all are there."""
    if (
        not isinstance(pages, list)
        or not pages
        or not all(isinstance(page, list) for page in pages)
    ):
        raise ValueError(f"{name}: is not an array of pages")
    items = {item[key]: item for page in pages for item in page}
    if len(items) != total:
        raise ValueError(f"{name}: holds {len(items)} items, but GitHub counts {total}")
    return items.values()


def unfinished_runs(load, workflow):
    """Refuses every run that has not completed, reruns included."""
    name = f"{workflow}-runs.json"
    pages = load(name)
    total = max(page["total_count"] for page in pages)
    runs = complete_items(name, [page["workflow_runs"] for page in pages], "id", total)
    for run in runs:
        if run["path"].split("@")[0] != f".github/workflows/{workflow}.yml":
            yield f"{name}: run {run['id']} belongs to another workflow"
        if run["status"] != "completed":
            yield (
                f"{name}: {workflow} run #{run['run_number']} "
                f"(id {run['id']}) is {run['status']}"
            )


def open_release_prs(load):
    """Refuses every open release PR."""
    name = "pulls.json"
    total = repository(load)["pullRequests"]["totalCount"]
    for pull in complete_items(name, load(name), "number", total):
        if pull["head"]["ref"].startswith(RELEASE_BRANCH_PREFIX):
            yield f"{name}: release PR #{pull['number']} is open and must be closed"


def unreleased_tags(load):
    """Refuses v* tags for which an older uploader could create a release."""
    totals = repository(load)
    tags = complete_items(
        "tags.json", load("tags.json"), "name", totals["refs"]["totalCount"]
    )
    releases = complete_items(
        "releases.json", load("releases.json"), "id", totals["releases"]["totalCount"]
    )
    published = {
        release["tag_name"] for release in releases if release["draft"] is False
    }
    for tag in sorted({tag["name"] for tag in tags} - published):
        if tag.startswith("v"):
            yield f"tags.json: {tag} has no published release, which the owner must resolve"


def owner_review(load):
    """Requires a review that only the release owner can give.

    GitHub does not document `can_admins_bypass`, so the attestations
    always confirm that setting and a snapshot can only contradict them.
    """
    environment = load("environment.json")
    owner = load("release-owner.json")
    if environment["name"] != ENVIRONMENT:
        yield f"environment.json: is not the {ENVIRONMENT} environment"
    if environment.get("can_admins_bypass", False) is not False:
        yield "environment.json: administrators can bypass the review"
    if owner["type"] != "User" or not isinstance(owner["id"], int):
        yield "release-owner.json: does not identify a user account"
    reviewers = [
        reviewer
        for rule in environment["protection_rules"]
        if rule["type"] == "required_reviewers"
        for reviewer in rule["reviewers"]
    ]
    if not reviewers:
        yield "environment.json: no review is required"
    for reviewer in reviewers:
        if reviewer["type"] != "User" or reviewer["reviewer"]["id"] != owner["id"]:
            yield "environment.json: a reviewer is not the release owner"


def ruleset_scope(load, name, target, ref):
    """Requires an active repository ruleset for one ref pattern, no bypass."""
    ruleset = load(name)
    identity = repository(load)["nameWithOwner"]
    if (
        ruleset["source_type"] != "Repository"
        or ruleset["source"].casefold() != identity.casefold()
    ):
        yield f"{name}: does not belong to {identity}"
    if ruleset["target"] != target:
        yield f"{name}: is not a {target} ruleset"
    if ruleset["enforcement"] != "active":
        yield f"{name}: is not active"
    if ruleset["bypass_actors"] != []:
        yield f"{name}: has bypass actors"
    if ruleset["conditions"]["ref_name"] != {"include": [ref], "exclude": []}:
        yield f"{name}: does not target exactly {ref}"


def tag_protection(load):
    """Requires a ruleset that freezes v* tags and leaves nightly alone."""
    name = "tag-ruleset.json"
    yield from ruleset_scope(load, name, "tag", "refs/tags/v*")
    present = {rule["type"] for rule in load(name)["rules"]}
    for missing in sorted({"creation", "update", "deletion"} - present):
        yield f"{name}: does not restrict the {missing} of v* tags"


def merge_check(load):
    """Requires the release hold check from GitHub Actions to merge into main."""
    name = "main-ruleset.json"
    yield from ruleset_scope(load, name, "branch", "refs/heads/main")
    app = load("github-actions-app.json")
    if app["slug"] != "github-actions" or not isinstance(app["id"], int):
        yield "github-actions-app.json: does not identify GitHub Actions"
    sources = {
        status.get("integration_id")
        for rule in load(name)["rules"]
        if rule["type"] == "required_status_checks"
        for status in rule["parameters"]["required_status_checks"]
        if status["context"] == REQUIRED_CHECK
    }
    if not sources:
        yield f"{name}: does not require the '{REQUIRED_CHECK}' check"
    elif sources != {app["id"]}:
        yield f"{name}: does not take '{REQUIRED_CHECK}' from GitHub Actions alone"


def workspace_crates():
    """Returns the names of the crates that release-plz can publish."""
    manifests = (ROOT / "crates").glob("*/Cargo.toml")
    packages = [
        tomllib.loads(manifest.read_text(encoding="utf-8"))["package"]
        for manifest in manifests
    ]
    return {
        package["name"] for package in packages if package.get("publish") is not False
    }


def attestations(load):
    """Checks what only a person can state, such as the crates.io settings."""
    name = "attestations.json"
    attested = load(name)
    for confirmation in CONFIRMATIONS:
        if attested.get(confirmation) is not True:
            yield f"{name}: {confirmation} is not confirmed"
    unpublished = attested["crates_not_on_crates_io"]
    if not isinstance(unpublished, list):
        raise ValueError(f"{name}: crates_not_on_crates_io is not a list")
    publishers = attested["crates_io_publishers"]
    if not publishers:
        yield f"{name}: lists no trusted publishers"
    identity = repository(load)["nameWithOwner"]
    for crate in sorted((workspace_crates() - set(unpublished)) | set(publishers)):
        entries = publishers.get(crate)
        if not entries:
            yield f"{name}: {crate} has no trusted publisher listed"
            continue
        for entry in entries:
            if entry["repository"].casefold() != identity.casefold():
                yield f"{name}: {crate} trusts a repository other than {identity}"
            if entry["workflow"] != PUBLISHING_WORKFLOW:
                yield f"{name}: {crate} trusts a workflow other than {PUBLISHING_WORKFLOW}"
            if entry["environment"] != ENVIRONMENT:
                yield (
                    f"{name}: a trusted publisher of {crate} is not bound "
                    f"to the {ENVIRONMENT} environment"
                )


CONTROLS = (
    (unfinished_runs, "release-plz"),
    (unfinished_runs, "release"),
    (open_release_prs,),
    (unreleased_tags,),
    (owner_review,),
    (tag_protection,),
    (merge_check,),
    (attestations,),
)


def preflight(directory):
    """Reports every refusal. Missing or malformed evidence is a refusal."""

    def load(name):
        try:
            return json.loads((Path(directory) / name).read_text(encoding="utf-8"))
        except (OSError, ValueError) as error:
            raise ValueError(f"{name}: cannot be read as JSON: {error}") from error

    refusals = []
    for control, *arguments in CONTROLS:
        try:
            for refusal in control(load, *arguments):
                refusals.append(refusal)
        except (ValueError, LookupError, TypeError, AttributeError) as error:
            label = " ".join([control.__name__, *arguments])
            refusals.append(f"{label}: unusable evidence: {error!r}")
    for refusal in refusals:
        print(f"REFUSED {refusal}")
    if refusals:
        return 1
    print("The GitHub API snapshots show runs, PRs, tags and settings in order.")
    print("The confirmations and crates.io publishers are attested by hand.")
    print(f"ACCEPTED for {repository(load)['nameWithOwner']} at the time of capture.")
    return 0


def main(arguments):
    """Runs one command and returns its exit code."""
    match arguments:
        case ["check"]:
            return check()
        case ["pull-request", event_path]:
            return pull_request(event_path)
        case ["preflight", directory]:
            return preflight(directory)
    print(__doc__, file=sys.stderr)
    return 2


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
