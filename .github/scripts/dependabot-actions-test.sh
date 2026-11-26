#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0
# Copyright (c) NVIDIA CORPORATION

# Runs dependabot-actions.sh against a fake `gh`.
# shellcheck disable=SC2329 # the loop at the end calls each test by name
set -euo pipefail

# A test sets these per call. A value from the caller's shell would change results.
unset POLICY_TOKEN PR_NUMBER BRANCH AUTHOR

script="$(dirname "$0")/dependabot-actions.sh"
work=$(mktemp -d)
trap 'rm -rf "${work}"' EXIT

# The fake reads the fixture files in ${FAKE} and takes its last argument as
# the jq filter. `pr list` applies --author and --limit, with gh's default of
# 30. The fake records the token and path of the policy read and each
# `gh pr merge` call.
mkdir "${work}/bin"
cat > "${work}/bin/gh" << 'EOF'
#!/usr/bin/env bash
set -euo pipefail
case "$1 $2" in
  "api "*)
    echo "${GH_TOKEN} $2" >> "${FAKE}/api.log"
    cat "${FAKE}/policy.json"
    ;;
  "pr list")
    author='' limit=30 query="${*: -1}"
    while (($# > 1)); do
      case "$1" in
        --author) author=$2 ;;
        --limit) limit=$2 ;;
      esac
      shift
    done
    jq -r --arg author "${author}" --argjson limit "${limit}" \
      "map(select(\$author == \"\" or .author == \$author)) | .[:\$limit] | ${query}" \
      "${FAKE}/prs.json"
    ;;
  "pr diff")
    cat "${FAKE}/$3.diff"
    # A push that lands after the diff was read.
    if [[ -e "${FAKE}/$3.push" ]]; then
      jq '.headRefOid = "ffffffffffffffffffffffffffffffffffffffff"' "${FAKE}/$3.json" > "${FAKE}/$3.json.new"
      mv "${FAKE}/$3.json.new" "${FAKE}/$3.json"
    fi
    ;;
  "pr view") jq -r "${@: -1}" "${FAKE}/$3.json" ;;
  "pr merge")
    echo "${*:3}" >> "${FAKE}/merge.log"
    [[ ! -e "${FAKE}/merge-fails" ]]
    ;;
  *) exit 2 ;;
esac
EOF
chmod +x "${work}/bin/gh"

checkout='        uses: actions/checkout@9c091bb21b7c1c1d1991bb908d89e4e9dddfe3e0 # v7.0.0'
login='      - uses: docker/login-action@650006c6eb7dba73a995cc03b0b2d7f5ca915bee # v3.7.0'
by_job='app/github-actions'
# Reasons for a manual merge, as written to the summary.
login_ref="\`docker/login-action@650006c6eb7dba73a995cc03b0b2d7f5ca915bee\`"
checkout_ref="\`actions/checkout@9c091bb21b7c1c1d1991bb908d89e4e9dddfe3e0\`"
other_change="a change other than a plain \`uses:\` line"
unpaired="a \`uses:\` line without its counterpart"

# The policy equals the script's assumed policy. No pull request is open.
setup() {
  FAKE=$(mktemp -d -p "${work}")
  export FAKE
  policy true
  echo '[]' > "${FAKE}/prs.json"
  : > "${FAKE}/merge.log"
}

# policy <github_owned_allowed> [list entry...]
policy() {
  jq -n --argjson owned "$1" \
    '{github_owned_allowed: $owned, patterns_allowed: $ARGS.positional}' \
    --args "${@:2}" > "${FAKE}/policy.json"
}

# update <number> <login of who enabled auto-merge, or ""> <added line>...
# BRANCH and AUTHOR override the head branch and the author.
update() {
  local pr=$1 by=$2 branch="${BRANCH:-dependabot/github_actions/actions/checkout-7.0.0}"
  local author="${AUTHOR:-app/dependabot}"
  {
    echo 'diff --git a/.github/workflows/ci.yaml b/.github/workflows/ci.yaml'
    echo '--- a/.github/workflows/ci.yaml'
    echo '+++ b/.github/workflows/ci.yaml'
    hunk "${@:3}"
  } > "${FAKE}/${pr}.diff"
  jq -n --arg by "${by}" --arg head "$(head_of "${pr}")" '{headRefOid: $head, autoMergeRequest:
    (if $by == "" then null else {enabledBy: {login: $by}} end)}' > "${FAKE}/${pr}.json"
  jq --argjson number "${pr}" --arg branch "${branch}" --arg author "${author}" \
    '. + [{number: $number, headRefName: $branch, author: $author}]' \
    "${FAKE}/prs.json" > "${FAKE}/prs.json.new"
  mv "${FAKE}/prs.json.new" "${FAKE}/prs.json"
}

# hunk <added line>...
# Each added line with a reference replaces a line with the previous revision.
hunk() {
  local line
  echo '@@ -10,7 +10,7 @@ jobs:'
  echo '     steps:'
  for line in "$@"; do
    [[ "${line}" != *@* ]] || echo "-${line%%@*}@0000000000000000000000000000000000000000 # v0"
  done
  printf '+%s\n' "$@"
}

# The head commit of the fixture for a pull request.
head_of() { printf '%040d' "$1"; }

# second_file <number> <added line>...
second_file() {
  {
    echo 'diff --git a/.github/workflows/release.yaml b/.github/workflows/release.yaml'
    echo '--- a/.github/workflows/release.yaml'
    echo '+++ b/.github/workflows/release.yaml'
  } >> "${FAKE}/$1.diff"
  second_hunk "$@"
}

# second_hunk <number> <added line>...
second_hunk() {
  hunk "${@:2}" >> "${FAKE}/$1.diff"
}

# run [expected exit status]
# Executes the file the way the workflow does, so a lost mode bit fails the tests.
run() {
  local status=0
  PATH="${work}/bin:${PATH}" GH_REPO=owner/repo GH_TOKEN=job-token \
    POLICY_TOKEN="${POLICY_TOKEN-policy-token}" PR_NUMBER="${PR_NUMBER-}" \
    GITHUB_STEP_SUMMARY="${FAKE}/summary.md" "${script}" || status=$?
  expect "${status}" "${1:-0}"
}

# `exit` ends the test's subshell. `set -e` is off in an `if` condition.
expect() {
  [[ "$1" == "$2" ]] && return
  printf '  expected: %s\n  actual:   %s\n' "$2" "$1"
  exit 1
}
expect_merges() { expect "$(< "${FAKE}/merge.log")" "$1"; }
# expect_enabled <number>...
expect_enabled() {
  local pr calls=()
  for pr in "$@"; do
    calls+=("--auto --squash --match-head-commit $(head_of "${pr}") ${pr}")
  done
  expect_merges "$(printf '%s\n' "${calls[@]}")"
}
expect_summary() {
  grep -qF -- "$1" "${FAKE}/summary.md" && return
  printf '  no summary line contains: %s\n' "$1"
  sed 's/^/  /' "${FAKE}/summary.md"
  exit 1
}
# expect_manual <number> <reason>
# A run that checked nothing also leaves the merge log empty. The summary
# line is written only after the check.
expect_manual() {
  expect_merges ''
  grep -F -- "#$1: manual merge, blocked by: " "${FAKE}/summary.md" | grep -qF -- "$2" && return
  printf '  no manual merge of #%s with the reason: %s\n' "$1" "$2"
  sed 's/^/  /' "${FAKE}/summary.md"
  exit 1
}

test_github_owned_update_is_queued() {
  update 1 '' "${checkout}"
  run
  expect_enabled 1
  expect_summary '#1: auto-merge enabled'
}

test_listed_action_is_queued() {
  policy true 'docker/login-action@*'
  update 1 '' "${login}"
  run
  expect_enabled 1
}

test_unlisted_action_stays_manual() {
  policy true 'docker/build-push-action@*'
  update 1 '' "${login}"
  run
  expect_merges ''
  expect_summary "#1: manual merge, blocked by: \`docker/login-action@650006c6eb7dba73a995cc03b0b2d7f5ca915bee\`"
}

test_entry_pinned_to_another_revision_stays_manual() {
  policy true 'docker/login-action@c94ce9fb468520275223c153574b00df6fe4bcc9'
  update 1 '' "${login}"
  run
  expect_manual 1 "${login_ref}"
}

test_entry_pinned_to_the_new_revision_is_queued() {
  policy true 'docker/login-action@650006c6eb7dba73a995cc03b0b2d7f5ca915bee'
  update 1 '' "${login}"
  run
  expect_enabled 1
}

test_exclusion_overrides_wildcard() {
  policy true '*' '!docker/login-action@*'
  update 1 '' "${login}"
  run
  expect_manual 1 "${login_ref}"
}

test_exclusion_overrides_later_entry() {
  policy true '!docker/login-action@*' 'docker/*'
  update 1 '' "${login}"
  run
  expect_manual 1 "${login_ref}"
}

test_exclusion_overrides_github_owned_flag() {
  policy true '!actions/checkout@*'
  update 1 '' "${checkout}"
  run
  expect_manual 1 "${checkout_ref}"
}

test_exclusion_of_the_repository_blocks_a_nested_action() {
  policy true '!github/codeql-action@*'
  update 1 '' '        uses: github/codeql-action/init@4e828ff8d448a8a6e532957b1811f387a63867e8 # v3.29.4'
  run
  expect_manual 1 "\`github/codeql-action/init@4e828ff8d448a8a6e532957b1811f387a63867e8\`"
}

test_entry_for_the_repository_does_not_allow_a_nested_action() {
  policy true 'anchore/sbom-action@*'
  update 1 '' '        uses: anchore/sbom-action/download-syft@e22c389904149dbc22b58101806040fa8d37a610 # v0.24.0'
  run
  expect_manual 1 "\`anchore/sbom-action/download-syft@e22c389904149dbc22b58101806040fa8d37a610\`"
}

test_github_owned_flag_off_blocks_actions_org() {
  policy false
  update 1 '' "${checkout}"
  run
  expect_manual 1 "${checkout_ref}"
}

test_action_name_case_is_ignored() {
  policy true 'davidanson/markdownlint-cli2-action@*'
  update 1 '' '        uses: DavidAnson/markdownlint-cli2-action@21c1be1b93ad9ed58fa840aacc3f279cde2a72ff # v24.2.0'
  run
  expect_enabled 1
}

test_entry_with_another_pattern_character_is_dropped() {
  policy true 'docker/[a-z]*@*'
  update 1 '' "${login}"
  run
  expect_manual 1 "${login_ref}"
}

test_extra_added_line_stays_manual() {
  update 1 '' "${checkout}" '        run: make install'
  run
  expect_merges ''
  expect_summary "#1: manual merge, blocked by: a change other than a plain \`uses:\` line"
}

test_text_after_the_reference_stays_manual() {
  update 1 '' "${checkout%% #*} && true"
  run
  expect_manual 1 "${other_change}"
}

test_one_blocked_reference_blocks_the_update() {
  update 1 '' "${checkout}" "${login}"
  run
  expect_manual 1 "${login_ref}"
}

test_tightened_policy_withdraws_job_request() {
  policy false
  update 1 "${by_job}" "${checkout}"
  run
  expect_merges '--disable-auto 1'
}

test_person_request_is_kept() {
  policy false
  update 1 octocat "${checkout}"
  run
  expect_manual 1 "${checkout_ref}"
}

test_queued_update_is_not_queued_again() {
  update 1 "${by_job}" "${checkout}"
  run
  expect_merges ''
  expect_summary '#1: auto-merge enabled'
}

test_failed_read_does_not_skip_remaining_updates() {
  update 1 '' "${checkout}"
  update 2 '' "${checkout}"
  rm "${FAKE}/1.diff"
  run 1
  expect_enabled 2
  expect_summary '#1: reading the pull request failed'
}

test_failed_enable_fails_the_run() {
  update 1 '' "${checkout}"
  touch "${FAKE}/merge-fails"
  run 1
  expect_summary '#1: enabling auto-merge failed'
}

test_failed_withdrawal_fails_the_run() {
  policy false
  update 1 "${by_job}" "${checkout}"
  touch "${FAKE}/merge-fails"
  run 1
  expect_merges '--disable-auto 1'
}

test_missing_token_queues_only_github_owned() {
  policy true 'docker/login-action@*'
  update 1 '' "${checkout}"
  update 2 '' "${login}"
  POLICY_TOKEN='' run
  expect_enabled 1
  expect_summary 'Policy: assumed, no policy token in this run'
}

test_summary_names_the_read_policy() {
  run
  expect_summary 'Policy: read from the repository settings'
}

test_sweep_skips_cargo_updates() {
  update 1 '' "${checkout}"
  BRANCH=dependabot/cargo/nix-0.32.0 update 2 '' "${checkout}"
  run
  expect_enabled 1
}

test_event_run_checks_only_its_pull_request() {
  update 1 '' "${checkout}"
  update 2 '' "${checkout}"
  PR_NUMBER=2 run
  expect_enabled 2
}

test_uses_text_inside_another_line_stays_manual() {
  update 1 '' '        run: echo uses: actions/checkout@9c091bb21b7c1c1d1991bb908d89e4e9dddfe3e0 # v7.0.0'
  run
  expect_manual 1 "${other_change}"
}

test_reference_without_comment_is_queued() {
  update 1 '' "${checkout%% #*}"
  run
  expect_enabled 1
}

test_trailing_blanks_are_accepted() {
  update 1 '' "${checkout%% #*}  "
  run
  expect_enabled 1
}

test_list_item_form_is_queued() {
  update 1 '' '      - uses: actions/checkout@9c091bb21b7c1c1d1991bb908d89e4e9dddfe3e0 # v7.0.0'
  run
  expect_enabled 1
}

test_update_of_two_files_is_queued() {
  update 1 '' "${checkout}"
  second_file 1 "${checkout}"
  run
  expect_enabled 1
}

test_blocked_reference_in_second_file_blocks_the_update() {
  update 1 '' "${checkout}"
  second_file 1 "${login}"
  run
  expect_manual 1 "${login_ref}"
}

test_blocked_reference_in_second_hunk_blocks_the_update() {
  update 1 '' "${checkout}"
  second_hunk 1 "${login}"
  run
  expect_manual 1 "${login_ref}"
}

test_blocked_reference_before_an_allowed_one_blocks_the_update() {
  update 1 '' "${login}" "${checkout}"
  run
  expect_manual 1 "${login_ref}"
}

test_failed_withdrawal_does_not_skip_remaining_updates() {
  policy false
  update 1 "${by_job}" "${checkout}"
  update 2 "${by_job}" "${checkout}"
  touch "${FAKE}/merge-fails"
  run 1
  expect_merges $'--disable-auto 1\n--disable-auto 2'
}

test_failed_enable_does_not_skip_remaining_updates() {
  update 1 '' "${checkout}"
  update 2 '' "${checkout}"
  touch "${FAKE}/merge-fails"
  run 1
  expect_enabled 1 2
}

test_failed_view_does_not_queue() {
  update 1 '' "${checkout}"
  rm "${FAKE}/1.json"
  run 1
  expect_merges ''
  expect_summary '#1: reading the pull request failed'
}

test_failed_policy_read_queues_nothing() {
  update 1 '' "${checkout}"
  rm "${FAKE}/policy.json"
  run 1
  expect_merges ''
}

test_policy_is_read_with_the_policy_token() {
  run
  expect "$(< "${FAKE}/api.log")" 'policy-token repos/owner/repo/actions/permissions/selected-actions'
}

test_person_queued_update_is_not_queued_again() {
  update 1 octocat "${checkout}"
  run
  expect_merges ''
  expect_summary '#1: auto-merge enabled'
}

test_request_without_a_login_is_kept() {
  policy false
  update 1 '' "${checkout}"
  echo '{"autoMergeRequest": {"enabledBy": null}}' > "${FAKE}/1.json"
  run
  expect_manual 1 "${checkout_ref}"
}

test_sweep_skips_other_authors() {
  update 1 '' "${checkout}"
  AUTHOR=octocat update 2 '' "${checkout}"
  run
  expect_enabled 1
}

test_github_org_update_is_queued() {
  update 1 '' '        uses: github/codeql-action/init@4e828ff8d448a8a6e532957b1811f387a63867e8 # v3.29.4'
  run
  expect_enabled 1
}

test_org_named_like_actions_is_not_github_owned() {
  update 1 '' '        uses: aws-actions/configure-aws-credentials@b47578312673ae6fa5b5096b330d9fbac3d116df # v4.2.1'
  update 2 '' '        uses: actions-rs/toolchain@16499b5e05bf2e26879000db0c1d13f7e13fa3af # v1.0.7'
  run
  expect_merges ''
  expect_summary "#1: manual merge, blocked by: \`aws-actions/"
  expect_summary "#2: manual merge, blocked by: \`actions-rs/"
}

test_entry_with_revision_prefix_stays_manual() {
  policy true 'docker/login-action@650006c6'
  update 1 '' "${login}"
  run
  expect_manual 1 "${login_ref}"
}

test_exclusion_ignores_case() {
  policy true '*' '!Docker/Login-Action@*'
  update 1 '' "${login}"
  run
  expect_manual 1 "${login_ref}"
}

test_github_owned_org_case_is_ignored() {
  update 1 '' '        uses: Actions/Checkout@9c091bb21b7c1c1d1991bb908d89e4e9dddfe3e0 # v7.0.0'
  run
  expect_enabled 1
}

test_removed_line_stays_manual() {
  update 1 '' "${checkout}"
  echo "-        if: github.repository == 'NVIDIA/nvrc'" >> "${FAKE}/1.diff"
  run
  expect_manual 1 "${other_change}"
}

test_removed_step_stays_manual() {
  update 1 '' "${checkout}"
  echo '-      - uses: zizmorcore/zizmor-action@192e21d79ab29983730a13d1382995c2307fbcaa # v0.5.7' >> "${FAKE}/1.diff"
  run
  expect_manual 1 "${unpaired}"
}

test_added_step_stays_manual() {
  update 1 '' "${checkout}"
  echo '+      - uses: actions/upload-artifact@043fb46d1a93c77aae656e7c1c64a875d1fc6a0a # v7.0.1' >> "${FAKE}/1.diff"
  run
  expect_manual 1 "${unpaired}"
}

test_step_moved_to_another_file_stays_manual() {
  policy true '*'
  update 1 '' "${checkout}"
  echo '-      - uses: zizmorcore/zizmor-action@192e21d79ab29983730a13d1382995c2307fbcaa # v0.5.7' >> "${FAKE}/1.diff"
  {
    echo 'diff --git a/.github/workflows/release.yaml b/.github/workflows/release.yaml'
    echo '--- a/.github/workflows/release.yaml'
    echo '+++ b/.github/workflows/release.yaml'
    echo '@@ -40,6 +40,7 @@ jobs:'
    echo '+      - uses: zizmorcore/zizmor-action@192e21d79ab29983730a13d1382995c2307fbcaa # v0.5.7'
  } >> "${FAKE}/1.diff"
  run
  expect_manual 1 "${unpaired}"
}

test_step_moved_within_a_hunk_stays_manual() {
  policy true '*'
  update 1 '' "${checkout}"
  {
    echo '-      - uses: zizmorcore/zizmor-action@192e21d79ab29983730a13d1382995c2307fbcaa # v0.5.7'
    echo '       - run: make'
    echo '+      - uses: zizmorcore/zizmor-action@192e21d79ab29983730a13d1382995c2307fbcaa # v0.5.7'
  } >> "${FAKE}/1.diff"
  run
  expect_manual 1 "${unpaired}"
}

test_swapped_steps_stay_manual() {
  policy true 'docker/login-action@*'
  update 1 '' "${login}" "${checkout}"
  {
    echo '@@ -40,7 +40,7 @@ jobs:'
    echo "-${checkout}"
    echo "-${login}"
    echo "+${login}"
    echo "+${checkout}"
  } >> "${FAKE}/1.diff"
  run
  expect_manual 1 "${unpaired}"
}

test_comment_with_an_at_sign_is_queued() {
  update 1 '' "${checkout} by @octocat"
  run
  expect_enabled 1
}

test_update_without_a_changed_line_stays_manual() {
  update 1 '' "${checkout}"
  : > "${FAKE}/1.diff"
  run
  expect_manual 1 'no changed line'
}

test_renamed_file_stays_manual() {
  update 1 '' "${checkout}"
  {
    echo 'diff --git a/.github/workflows/zizmor.yaml b/zizmor.txt'
    echo 'similarity index 100%'
    echo 'rename from .github/workflows/zizmor.yaml'
    echo 'rename to zizmor.txt'
  } >> "${FAKE}/1.diff"
  run
  expect_manual 1 "${other_change}"
}

test_merge_call_names_the_head_read_before_the_diff() {
  update 1 '' "${checkout}"
  touch "${FAKE}/1.push"
  run
  expect_enabled 1
}

test_login_containing_the_bot_name_is_a_person() {
  policy false
  update 1 octocat-github-actions "${checkout}"
  run
  expect_manual 1 "${checkout_ref}"
}

test_sweep_checks_more_than_30_updates() {
  local pr
  for pr in {1..31}; do update "${pr}" '' "${checkout}"; done
  run
  expect "$(wc -l < "${FAKE}/merge.log")" 31
}

failed=0
for t in $(compgen -A function test_); do
  if (setup && "${t}"); then
    echo "ok      ${t}"
  else
    echo "FAILED  ${t}"
    failed=1
  fi
done
exit "${failed}"
