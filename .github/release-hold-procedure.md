# Release hold procedure

A hold stops versioned releases while `.github/release-hold.toml` is on `main`. The record states the reason and the removal condition. Nightly pre-releases continue.

**Every remote step needs the owner's fresh authorization at the time it is taken.** That covers scratch verification, settings, closing PRs, approving or rejecting deployments, pushes and merges. Approval of an earlier step or of this document does not carry over. The preflight only reads local files and changes nothing.

## What holds a release

| Control | Effect |
| --- | --- |
| Check step in both release-plz jobs | A run of a commit with the record fails before release-plz starts. |
| Required `release hold` check on `main` | A PR from a `release-plz-` branch cannot merge, whichever workflow revision opened or updated it. |
| `release` environment with the owner's review | The publishing job waits, and the owner rejects it. |
| crates.io publishers bound to `release` | An older workflow revision declares no environment, so it gets no publish token. |
| Ruleset on `v*` tags | No token can create, move or delete a versioned tag, or create a release that needs a new one. |
| Published release for every `v*` tag | The uploader of an older workflow revision finds the release and has none to create. |

An older workflow revision can still open or update a release PR. The PR cannot merge, so this is harmless.

## Verify the controls live

The offline checks do not prove that GitHub enforces a ruleset. This verification has not been performed. It must pass before the first entry, and it needs its own fresh owner approval.

In a scratch repository, publish a `v*` release with one asset and create a `nightly` tag. Then apply the tag ruleset described below and confirm each point with the owner's token.

1. Pushing a new `v*` tag is refused.
2. Creating a release for a new `v*` tag is refused.
3. Updating the `nightly` tag succeeds.
4. `gh release upload TAG FILE --clobber` replaces the asset of the existing `v*` release and leaves its tag at the same commit.

Also confirm that crates.io lets every trusted publisher be bound to an environment. If any point fails or cannot be confirmed, stop. The owner must decide how to continue before the hold is entered.

## Required settings

1. **Environment.** Create `release` with the release owner as its only required reviewer. Turn off the option that lets administrators bypass the protection rules. Leave the option that prevents self-review off, because the owner must be able to approve the cutover.
2. **crates.io.** In the Trusted Publishing settings of every published crate, bind each publisher to this repository, the workflow `release-plz.yml` and the environment `release`. Remove every other publisher.
3. **Tag ruleset.** Create an active tag ruleset in this repository with the single include pattern `v*`, no exclusions and an empty bypass list. Restrict creations, updates and deletions. The `nightly` tag stays outside it.
4. **Merge check.** Create an active branch ruleset in this repository with the single include pattern `main`, no exclusions and an empty bypass list. Require the status check `release hold` with GitHub Actions as its source. Changes then reach `main` only as commits that passed the check on a PR.

Use a separate ruleset for each of the last two. They work beside any existing protection.

## Enter the hold

The record lands last and in its own commit. GitHub can only report the required check once `release-hold.yml` is on `main`, so the workflows and scripts must land first.

1. Confirm that the live verification passed. Do not continue without it.
2. Land the workflows and scripts without the record.
3. Agree on a pause with everyone who has write access. Nobody merges or pushes to `main`, and nobody dispatches or reruns the release-plz or release workflow. The pause lasts until the hold is confirmed.
4. Drain release work. Wait for every release-plz and release run to finish. Do not cancel a publishing run, because it can leave some crates published and others not.
5. Open an ordinary PR that adds the record and leave it unmerged. Its check run lets GitHub offer GitHub Actions as the source of `release hold`.
6. Apply the required settings.
7. Close every open release PR with the comment `Closed by the release hold in .github/release-hold.toml. A new release PR follows when the hold ends.`
8. Capture the evidence and run the preflight. Resolve every refusal. A `v*` tag without a published release goes to the owner for a decision. The refusal does not authorize creating, moving or deleting any tag or release.
9. Directly before the merge, capture all evidence again and run the preflight again. If any release work started since the drain, return to step 4.
10. Merge the record's PR once that second preflight accepts and the owner authorizes the merge.

## Capture the evidence

The release owner runs these read-only requests in a checkout, signed in to `gh` 2.48 or newer with administrator access. Set `GH_REPO` when `gh` cannot detect the repository. Set `EVIDENCE_PARENT` to an existing private directory outside the checkout, because the files contain account names.

```sh
evidence="$(mktemp -d "$EVIDENCE_PARENT/release-hold.XXXXXX")"
gh api --paginate --slurp 'repos/{owner}/{repo}/actions/workflows/release-plz.yml/runs?per_page=100' > "$evidence/release-plz-runs.json"
gh api --paginate --slurp 'repos/{owner}/{repo}/actions/workflows/release.yml/runs?per_page=100' > "$evidence/release-runs.json"
gh api --paginate --slurp 'repos/{owner}/{repo}/pulls?state=open&per_page=100' > "$evidence/pulls.json"
gh api --paginate --slurp 'repos/{owner}/{repo}/tags?per_page=100' > "$evidence/tags.json"
gh api --paginate --slurp 'repos/{owner}/{repo}/releases?per_page=100' > "$evidence/releases.json"
gh api graphql -F owner='{owner}' -F name='{repo}' -f query='
  query($owner: String!, $name: String!) {
    repository(owner: $owner, name: $name) {
      nameWithOwner
      pullRequests(first: 1, states: OPEN) { totalCount }
      releases(first: 1) { totalCount }
      refs(first: 1, refPrefix: "refs/tags/") { totalCount }
    }
  }' > "$evidence/repository.json"
gh api 'repos/{owner}/{repo}/environments/release' > "$evidence/environment.json"
gh api user --jq '{id, type}' > "$evidence/release-owner.json"
gh api apps/github-actions --jq '{id, slug}' > "$evidence/github-actions-app.json"
gh api --paginate 'repos/{owner}/{repo}/rulesets' --jq '.[] | "\(.id) \(.target) \(.name)"'
```

The last command prints the ruleset IDs. Put the two that belong to the hold into these requests.

```sh
gh api 'repos/{owner}/{repo}/rulesets/TAG_RULESET_ID' > "$evidence/tag-ruleset.json"
gh api 'repos/{owner}/{repo}/rulesets/MAIN_RULESET_ID' > "$evidence/main-ruleset.json"
```

The files above are GitHub API data. Save them unedited. The run, PR, tag and release files are arrays of pages. The preflight compares their unique entries with the totals that GitHub reports, so a missing page is refused. Run snapshots cover the whole history, because a rerun keeps its old place in the list.

`attestations.json` is the one file written by hand. The preflight can only check that it is complete and names the expected settings. Replace `OWNER/REPO` with the repository that each crates.io page shows.

```json
{
  "release_owner_captured_evidence": true,
  "administrators_cannot_bypass_release_environment": true,
  "scratch_verification_passed": true,
  "crates_not_on_crates_io": [],
  "crates_io_publishers": {
    "kage-cli": [
      { "repository": "OWNER/REPO", "workflow": "release-plz.yml", "environment": "release" }
    ]
  }
}
```

- `release_owner_captured_evidence` states that the designated release owner ran the requests, so `release-owner.json` identifies that person. The preflight compares its ID with the environment's reviewers.
- `administrators_cannot_bypass_release_environment` states that the owner looked at the environment's settings page and the bypass option is off. The documented API response does not report this setting. The preflight still refuses a response that shows the option turned on.
- `scratch_verification_passed` states that every point of the live verification was confirmed.
- `crates_io_publishers` lists every trusted publisher shown in the settings of every crate on crates.io, including crates that only older revisions publish. Write `null` for an empty environment. List only what the page shows.
- `crates_not_on_crates_io` lists workspace crates that were never published and so have no settings page.

Write `true` only for what was actually confirmed.

## Run the preflight

```sh
python3 -I .github/scripts/release_hold.py preflight "$evidence"
```

It prints one `REFUSED` line for each unfinished run, open release PR, unmatched version tag, missing control or unusable file, and exits with 1. It prints `ACCEPTED` with the repository name and exits with 0 only when every control is shown. The result describes the moment of capture.

## Confirm the hold

1. Landing the record starts a release-plz run that waits for the `release` environment. Reject it. The release PR job then fails and names the record.
2. Capture the evidence again and confirm that the preflight accepts. If it names a run of another commit, reject or drain that run, check that it published nothing and capture again.
3. End the pause. Land held work only after that.

Every later push to `main` starts another waiting run. Reject each one and never approve one during the hold. A manual run of `release.yml` can still rebuild an existing release. It requires the tag and the release to exist and only replaces assets.

## Remove the hold

The review requirement and the tag ruleset stay in force until no stale run is left. This command lists every unfinished release run with its commit.

```sh
for workflow in release-plz release; do
  gh api --paginate "repos/{owner}/{repo}/actions/workflows/$workflow.yml/runs?per_page=100" \
    --jq '.workflow_runs[] | select(.status != "completed") | "\(.path) \(.id) \(.status) \(.head_sha)"'
done
```

1. Agree on the same pause as for entry. The PRs named below are its only merges.
2. Merge the ordinary PR that meets the removal condition and deletes `.github/release-hold.toml`. Note the commit it creates on `main`. That commit identifies the cutover run.
3. Reject every waiting run of any other commit and wait for the rest to finish. Repeat until the command lists only the cutover run.
4. Approve the cutover run. The tag ruleset is still active, so the run cannot create a versioned tag. Its release PR job opens a release PR or updates one that an older revision left open. If the `release hold` check on that PR still shows a failure from the hold, rerun the check.
5. Merge the release PR and note its commit on `main`. That commit identifies the publishing run, which waits for review.
6. Run the command again. Continue only when it lists the publishing run alone.
7. Delete the tag ruleset, then approve the publishing run. It publishes the crates and creates the tag and the release, which starts the binary release run.
8. When the command lists nothing, remove the required reviewer from the environment and end the pause.

Keep the workflow checks, the required `release hold` check, the environment and the publisher bindings. They pass or have no effect without a record.
