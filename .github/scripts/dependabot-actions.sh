#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0
# Copyright (c) NVIDIA CORPORATION

# Enables or withdraws auto-merge for Dependabot GitHub Actions updates
# per the allowed-actions policy. dependabot-auto-merge.yaml runs it.
# That file states the policy rules and the token.
#
# Environment:
#   GH_REPO               owner/name of the repository
#   GH_TOKEN              read by gh
#   GITHUB_STEP_SUMMARY   file the results are appended to
#   PR_NUMBER             the pull request to check, empty for all open updates
#   POLICY_TOKEN          policy API token, empty for the assumed policy
set -euo pipefail

# GitHub ignores case in action names.
shopt -s nocasematch

policy='{"github_owned_allowed": true, "patterns_allowed": []}'
policy_source='assumed, no policy token in this run'
if [[ -n "${POLICY_TOKEN:-}" ]]; then
  policy=$(GH_TOKEN="${POLICY_TOKEN}" gh api \
    "repos/${GH_REPO}/actions/permissions/selected-actions")
  policy_source='read from the repository settings'
fi
# The two sources can give different results for one update.
echo "Policy: ${policy_source}" >> "${GITHUB_STEP_SUMMARY}"
github_owned=$(jq -r '.github_owned_allowed' <<< "${policy}")
# `*` is the only wildcard. An entry with another pattern character
# is dropped. No reference can contain such a character.
patterns=$(jq -r '.patterns_allowed[]
  | select(test("^!?[A-Za-z0-9_./@*-]+$"))' <<< "${policy}")

allowed() {
  local pattern hit=1 owner repo
  # GitHub documents no rule for an action in a subdirectory. Here a `!` entry
  # for the repository also blocks it. An allow entry must name the full path.
  IFS=/ read -r owner repo _ <<< "${1%@*}"
  local short="${owner}/${repo}@${1##*@}"
  [[ "${github_owned}" == true && ("$1" == actions/* || "$1" == github/*) ]] && hit=0
  while read -r pattern; do
    # shellcheck disable=SC2053 # unquoted: `*` is the policy's wildcard
    if [[ "${pattern}" == '!'* ]]; then
      # A `!` entry blocks the action. No other entry and no flag overrides it.
      [[ "$1" == ${pattern#!} || "${short}" == ${pattern#!} ]] && return 1
    elif [[ -n "${pattern}" && "$1" == ${pattern} ]]; then
      hit=0
    fi
  done <<< "${patterns}"
  return "${hit}"
}

# A Dependabot update replaces lines of this form. Group 1 is the sign and
# group 3 the reference.
uses_line='^([+-])[[:blank:]]*(-[[:blank:]]+)?uses:[[:blank:]]+([A-Za-z0-9_./@-]+)([[:blank:]]+#[[:print:]]*)?[[:blank:]]*$'
# Prints the head commit and who enabled auto-merge. Only this job's own
# request is withdrawn. gh prints a bot login with the `app/` prefix.
state_of='[.headRefOid, (.autoMergeRequest | if . == null then "nobody"
  elif .enabledBy.login == "app/github-actions" then "job"
  else "person" end)] | @tsv'

# A scheduled or manual run has no pull request. Take all open
# updates. The policy may have changed for a queued one. The default
# limit of 30 would drop the oldest ones.
prs="${PR_NUMBER:-$(gh pr list --author app/dependabot --limit 1000 \
  --json number,headRefName --jq '.[]
    | select(.headRefName | startswith("dependabot/github_actions/"))
    | .number')}"

# A failed call must not end the loop. The script still exits 1 at the end.
failed=0
for pr in ${prs}; do
  # The head is read before the diff. After a push in between, the merge
  # call names an outdated head and GitHub rejects it.
  # awk prints the changed lines and `=` at the end of each block of them.
  # Outside a hunk it prints every line except the four regular headers, so
  # a rename, a mode change or a binary file fails the line check below.
  if ! state=$(gh pr view "${pr}" --json autoMergeRequest,headRefOid --jq "${state_of}") ||
    ! changed=$(gh pr diff "${pr}" \
      | awk '/^diff --git /{hunk=0} /^@@ /{hunk=1}
          (hunk ? /^[+-]/ : !/^(diff --git |index |--- |\+\+\+ )/) {print; next}
          {print "="} END{print "="}'); then
    echo "- #${pr}: reading the pull request failed" >> "${GITHUB_STEP_SUMMARY}"
    failed=1
    continue
  fi
  read -r head queued <<< "${state}"
  blocked=$({
    removed='' added=''
    while IFS= read -r line; do
      # The line without its sign and its revision.
      side="${line:1}" side="${side%%@*}"
      if [[ "${line}" == '=' ]]; then
        # An update changes only the revision. After a moved, removed or
        # added step the two sides differ at the end of a block.
        [[ "${removed}" == "${added}" ]] || echo "a \`uses:\` line without its counterpart"
      elif [[ ! "${line}" =~ ${uses_line} ]]; then
        echo "a change other than a plain \`uses:\` line"
      elif [[ "${BASH_REMATCH[1]}" == - ]]; then
        removed+="${side}"$'\n'
      else
        added+="${side}"$'\n'
        allowed "${BASH_REMATCH[3]}" || echo "\`${BASH_REMATCH[3]}\`"
      fi
    done <<< "${changed}"
    # An empty diff has no block to compare.
    [[ "${changed}" == *[+-]* ]] || echo "no changed line"
  } | sort -u | tr '\n' ' ')
  if [[ -n "${blocked}" ]]; then
    # The policy or the pull request changed after this job queued it.
    if [[ "${queued}" == job ]] && ! gh pr merge --disable-auto "${pr}"; then
      failed=1
    fi
    echo "- #${pr}: manual merge, blocked by: ${blocked}" >> "${GITHUB_STEP_SUMMARY}"
  elif [[ "${queued}" != nobody ]] ||
    gh pr merge --auto --squash --match-head-commit "${head}" "${pr}"; then
    echo "- #${pr}: auto-merge enabled" >> "${GITHUB_STEP_SUMMARY}"
  else
    echo "- #${pr}: enabling auto-merge failed" >> "${GITHUB_STEP_SUMMARY}"
    failed=1
  fi
done
exit "${failed}"
