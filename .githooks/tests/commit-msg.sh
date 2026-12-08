#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0
# Copyright 2026 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
# See LICENSES for license details.

# Exercise the commit-msg intent kit hook through real commits in a scratch
# repository. Only local git is used; nothing touches the network.
set -euo pipefail
HOOK="$(cd "$(dirname "$0")/.." && pwd)/commit-msg"
read -r -a HOOK_SHELL <<<"${HOOK_SHELL:-sh}"   # e.g. HOOK_SHELL=dash
FIXTURE_ROOT=$(mktemp -d)
trap 'rm -rf "$FIXTURE_ROOT"' EXIT

# Keep the developer's global config (signing, templates, hooks) out.
unset GIT_DIR GIT_WORK_TREE GIT_INDEX_FILE SKIP_KIT SKIP_ALL
export HOME="$FIXTURE_ROOT/home" XDG_CONFIG_HOME="$FIXTURE_ROOT/home/.config"
export GIT_CONFIG_NOSYSTEM=1 GIT_AUTHOR_NAME=t GIT_AUTHOR_EMAIL=t@example.invalid
export GIT_COMMITTER_NAME=t GIT_COMMITTER_EMAIL=t@example.invalid
mkdir -p "$HOME" "$FIXTURE_ROOT/hooks"
ln -s "$HOOK" "$FIXTURE_ROOT/hooks/commit-msg"

# Reword must actually change the message. `GIT_EDITOR=true` leaves an
# empty-tree reword identical to the original commit, which modern Git
# refuses as an empty amend before commit-msg can add the Intent trailer.
cat > "$FIXTURE_ROOT/reword-editor" <<'EDITOR'
#!/bin/sh
printf '\nreword marker\n' >> "$1"
EDITOR
chmod +x "$FIXTURE_ROOT/reword-editor"

KIT=kit-7K2M9Q4X1Z
OTHER=kit-ABCDEFGH12
REPO="$FIXTURE_ROOT/repo"
git init -q -b main "$REPO"
cd "$REPO"
git config core.hooksPath "$FIXTURE_ROOT/hooks"
git commit -q --allow-empty -m init

fail() {
    printf 'FAIL: %s\n' "$1" >&2
    cat "$FIXTURE_ROOT/output" >&2 2>/dev/null || true
    exit 1
}

# commit_case NAME EXPECTED_STATUS EXPECTED_OUTPUT [git commit args...]
#
# Commits on the current branch with SKIP_KIT/SKIP_ALL from the caller's
# prefix assignments. An empty EXPECTED_OUTPUT asserts silent output.
commit_case() {
    local name=$1 expected_status=$2 expected_output=$3 status=0
    shift 3
    git commit -q --allow-empty "$@" > "$FIXTURE_ROOT/output" 2>&1 || status=$?
    [[ "$status" = "$expected_status" ]] || fail "$name exited $status, expected $expected_status"
    if [[ -n "$expected_output" ]]; then
        grep -qF -- "$expected_output" "$FIXTURE_ROOT/output" || fail "$name is missing '$expected_output'"
    elif [[ -s "$FIXTURE_ROOT/output" ]]; then
        fail "$name should have stayed silent"
    fi
    printf 'PASS: %s\n' "$name"
}

# The Intent trailer values of HEAD, one per line.
head_intents() {
    git log -1 --format='%(trailers:key=Intent,valueonly)' | sed '/^$/d'
}

expect_intents() {
    local name=$1 expected=$2 actual
    actual=$(head_intents)
    [[ "$actual" = "$expected" ]] || fail "$name left Intent '$actual', expected '$expected'"
    printf 'PASS: %s (trailers)\n' "$name"
}

# --- Branch without a kit: nothing is added, only malformed trailers block.
git checkout -q -b plain
# The first commit on a branch without a kit hints once; it never blocks. This
# covers a worktree whose post-checkout ran from an older checkout.
commit_case unbound_first_commit_hints 0 "hint: agents record the task's intent before writing code: make intent" -m 'docs: plain'
expect_intents unbound_first_commit_hints ''
[[ "$(git config --get branch.plain.xreviewKitHinted)" = true ]] || fail 'unbound_first_commit_hints left no marker'
commit_case unbound_plain_message_passes 0 '' -m 'docs: plain again'
expect_intents unbound_plain_message_passes ''
commit_case unbound_valid_trailer_passes 0 '' -m "docs: x" -m "Intent: $OTHER"
expect_intents unbound_valid_trailer_passes "$OTHER"
commit_case unbound_malformed_trailer_blocks 1 'malformed trailer' -m 'docs: x' -m 'Intent: kit-123'
commit_case unbound_empty_trailer_blocks 1 'malformed trailer' -m 'docs: x' -m 'Intent:'
commit_case unbound_ambiguous_letter_blocks 1 'malformed trailer' -m 'docs: x' -m 'Intent: kit-ILOU000000'
commit_case unbound_trailer_text_in_body_is_ignored 0 '' \
    -m 'docs: x' -m 'Intent: not a trailer here' -m 'Closing paragraph.'
expect_intents unbound_trailer_text_in_body_is_ignored ''

# --- Branch bound to a kit.
git checkout -q -b bound
git config branch.bound.xreviewKit "$KIT"
commit_case bound_adds_trailer 0 '' -m 'feat: x'
expect_intents bound_adds_trailer "$KIT"
commit_case bound_joins_signoff_block 0 '' -s -m 'feat: x'
expect_intents bound_joins_signoff_block "$KIT"
[[ "$(git log -1 --format='%(trailers:only,unfold)' | sed '/^$/d' | wc -l)" = 2 ]] \
    || fail 'bound_joins_signoff_block split the trailer block'
commit_case bound_matching_trailer_kept 0 '' -m 'feat: x' -m "Intent: $KIT"
expect_intents bound_matching_trailer_kept "$KIT"
commit_case bound_matching_trailer_any_case 0 '' -m 'feat: x' -m 'Intent: kit-7k2m9q4x1z'
expect_intents bound_matching_trailer_any_case 'kit-7k2m9q4x1z'
commit_case bound_none_opts_out 0 '' -m 'feat: x' -m 'Intent: none'
expect_intents bound_none_opts_out 'none'
commit_case bound_mismatch_blocks 1 "use: Intent: $KIT" -m 'feat: x' -m "Intent: $OTHER"
commit_case bound_malformed_blocks 1 'malformed trailer' -m 'feat: x' -m 'Intent: kit-12'
SKIP_KIT=1 commit_case skip_kit_allows_mismatch 0 '' -m 'feat: x' -m "Intent: $OTHER"
SKIP_ALL=1 commit_case skip_all_allows_mismatch 0 '' -m 'feat: x' -m "Intent: $OTHER"
SKIP_KIT=1 commit_case skip_kit_adds_nothing 0 '' -m 'feat: x'
expect_intents skip_kit_adds_nothing ''

# An empty message must still abort the commit rather than become one that
# holds only the trailer.
before=$(git rev-parse HEAD)
commit_case bound_empty_message_still_aborts 1 'empty commit message' -m ''
[[ "$(git rev-parse HEAD)" = "$before" ]] || fail 'bound_empty_message_still_aborts created a commit'

# Amending adds a missing trailer once and never duplicates it.
git commit -q --allow-empty -m 'feat: before the trailer' --no-verify
commit_case bound_amend_adds_missing_trailer 0 '' --amend --no-edit
expect_intents bound_amend_adds_missing_trailer "$KIT"
commit_case bound_amend_keeps_one_trailer 0 '' --amend --no-edit
expect_intents bound_amend_keeps_one_trailer "$KIT"

# A message of only comment lines is left alone whatever cleanup git applies
# later (--cleanup is invisible to the hook): no trailer, so a message git
# strips to nothing still aborts instead of becoming a trailer-only commit.
before=$(git rev-parse HEAD)
commit_case bound_cleanup_strip_comment_only_aborts 1 'empty commit message' --cleanup=strip -m '#IJS123: fix x'
[[ "$(git rev-parse HEAD)" = "$before" ]] || fail 'bound_cleanup_strip_comment_only_aborts created a commit'
GIT_EDITOR=true commit_case bound_editor_comment_only_aborts 1 'empty commit message' -e -m '# nothing'
[[ "$(git rev-parse HEAD)" = "$before" ]] || fail 'bound_editor_comment_only_aborts created a commit'
commit_case bound_comment_only_message_warns 0 'was not added' -m '#IJS123: fix x'
expect_intents bound_comment_only_message_warns ''
[[ "$(git log -1 --format=%s)" = '#IJS123: fix x' ]] || fail 'bound_comment_only_message_warns lost the subject'

# No hint on main, with xreview.kitHint=false, or for a commit that opts out.
git checkout -q main
commit_case main_is_not_hinted 0 '' -m 'docs: on main'
git checkout -q -b quiet
git config xreview.kitHint false
commit_case kit_hint_false_is_silent 0 '' -m 'docs: quiet'
git config --unset xreview.kitHint
git checkout -q -b optout
commit_case intent_none_is_silent 0 '' -m 'docs: x' -m 'Intent: none'

# A broken config value is the agent's own state: warn, never block.
git checkout -q -b broken
git config branch.broken.xreviewKit 'kit-?'
commit_case broken_config_warns_and_passes 0 'ignoring branch.broken.xreviewKit' -m 'feat: x'
expect_intents broken_config_warns_and_passes ''

# A reword during a rebase runs on a detached HEAD; the kit still comes
# from the branch being rebased.
git checkout -q -b reworded main
printf 'reword payload\n' > reworded.txt
git add reworded.txt
git commit -q -m 'feat: before the kit' --no-verify
git config branch.reworded.xreviewKit "$KIT"
GIT_SEQUENCE_EDITOR="sed -i.bak -e 's/^pick/reword/'" \
    GIT_EDITOR="$FIXTURE_ROOT/reword-editor" \
    git rebase -q -i --keep-empty HEAD~1 > "$FIXTURE_ROOT/output" 2>&1 \
    || fail 'rebase_reword_uses_branch_kit failed to rebase'
expect_intents rebase_reword_uses_branch_kit "$KIT"

# --- Direct calls through the POSIX shell.
direct_case() {
    local name=$1 expected_status=$2 status=0
    shift 2
    "${HOOK_SHELL[@]}" "$HOOK" "$@" > "$FIXTURE_ROOT/output" 2>&1 || status=$?
    [[ "$status" = "$expected_status" ]] || fail "$name exited $status, expected $expected_status"
    printf 'PASS: %s\n' "$name"
}
git checkout -q bound
MSG="$FIXTURE_ROOT/msg"

printf 'feat: x\n# a comment\n# ------------------------ >8 ------------------------\ndiff --git a/f b/f\n' > "$MSG"
direct_case verbose_message_gets_trailer_above_scissors 0 "$MSG"
[[ "$(sed -n 3p "$MSG")" = "Intent: $KIT" ]] || fail 'verbose_message_gets_trailer_above_scissors misplaced the trailer'

printf '# only a comment\n\n' > "$MSG"
cp "$MSG" "$MSG.orig"
GIT_EDITOR=true direct_case comment_only_message_untouched 0 "$MSG"
cmp -s "$MSG" "$MSG.orig" || fail 'comment_only_message_untouched changed the message'

printf '#IJS123: fix x\n' > "$MSG"
cp "$MSG" "$MSG.orig"
GIT_EDITOR=: direct_case comment_char_message_without_editor_untouched 0 "$MSG"
cmp -s "$MSG" "$MSG.orig" || fail 'comment_char_message_without_editor_untouched changed the message'
grep -qF 'was not added' "$FIXTURE_ROOT/output" || fail 'comment_char_message_without_editor_untouched did not warn'

direct_case missing_message_file_passes 0 "$FIXTURE_ROOT/no-such-file"
direct_case no_argument_passes 0

printf 'feat: x\n' > "$MSG"
(cd "$FIXTURE_ROOT" && GIT_CEILING_DIRECTORIES="$FIXTURE_ROOT" "${HOOK_SHELL[@]}" "$HOOK" "$MSG") \
    > "$FIXTURE_ROOT/output" 2>&1 || fail 'outside_repository_passes blocked'
printf 'PASS: outside_repository_passes\n'

# The hook must stay offline so that xreview being down never blocks a commit.
if grep -nE 'curl|wget|https?://|git (fetch|ls-remote|push)' "$HOOK"; then
    fail 'commit-msg must not touch the network'
fi
printf 'PASS: hook_is_offline\n'
