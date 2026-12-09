#!/usr/bin/env bash
# Run the workspace's host `#[test]` suites (Cargo lib + integration tests for
# each member, plus nested test sub-crates under `*/tests/*/Cargo.toml`).
#
# Why: `make check_host_tests` only COMPILES crates that carry a top-level
# `tests/*.rs`; it never runs them and never builds inline `#[cfg(test)]` suites
# or nested test sub-crates (kcompletion/tests/host, kxarray/tests/models). Host
# tests were silently rotting on main. This executes every host-runnable test so
# regressions surface in CI.
#
# Method:
#   * `make gen-const` emits `target/kbuild/<platform>/config.rs`, which
#     `kbuild_config` needs to resolve consts such as NR_CPUS; without it the
#     kernel-coupled crates fail to build.
#   * Non-error lints are capped to `warn`: the gate runs tests, while production
#     lint portability under the host cfg is the kernel-target `make clippy`/
#     `dylint` job. Capping lets crates that only lint-diff on host compile so
#     their tests still run; runtime assertion failures still fail the gate.
#   * Doc tests are excluded (`--lib --tests`); they belong to the docs job.
#   * Feature-gated host suites must actually run: a crate's `[[test]]
#     required-features` are enabled automatically, and `FEATURES` adds extra
#     features that gate `#[cfg(test)]` modules rather than a `[[test]]` target
#     (e.g. tee_crypto pkix-internal-tests, klockstat stats, alloc-engine full).
#   * Discovery uses pure-Python source scanning, NOT ripgrep, so it behaves
#     identically in builder images that do not install `rg`. An empty member
#     discovery is a hard error, never a silent pass.
#   * `SKIP` lists crates that cannot yet build/link for host, each with a
#     remediation note; they are logged, not failed, so the gate is green while
#     they are tracked (CG-051 placement / CG-052 assertion).
set -uo pipefail

command -v cargo >/dev/null 2>&1 || export PATH="$HOME/.cargo/bin:$PATH"
cd "$(git rev-parse --show-toplevel)" || exit 1
command -v python3 >/dev/null 2>&1 || { echo "python3 is required for host-test discovery" >&2; exit 1; }

# Host tests that do not yet build/link for host. Removing a row here IS the PR
# that fixes that crate; the reason names the remediation.
declare -A SKIP=(
    [kcpu]="host-link fails: inline cfg(test) needs kernel symbols; CG-051 migrate-to-guest or stub"
    [ktask]="host-link fails: scheduler test needs kernel symbols; CG-051 migrate-to-guest"
    [kvfs]="host-link fails: VFS test needs kernel symbols; CG-051 migrate-to-guest"
)
# Extra features (beyond a crate's [[test]] required-features) that gate inline
# #[cfg(test)] modules. A crate whose required-features already cover its gated
# targets needs no entry here.
declare -A FEATURES=(
    [alloc-engine]="full"
    [klockstat]="stats"
    [tee_crypto]="pkix-internal-tests"
)

PLATFORM="$(cargo xkmake config platform 2>/dev/null || echo kplat-x86_64)"
[ -f "target/kbuild/${PLATFORM}/config.rs" ] || make gen-const

fail=0
declare -a RESULTS SKIPPED

# run <label> <cargo-target-flags...>
run() {
    local label="$1"; shift
    echo "==== $label ===="
    if CARGO_ENCODED_RUSTFLAGS="$(printf '%s' '--cap-lints=warn')" RUSTFLAGS='' \
        cargo test "$@" --no-fail-fast; then
        RESULTS+=("PASS  $label")
    else
        RESULTS+=("FAIL  $label"); fail=1
    fi
}

# 1. Workspace members whose source contains a host #[test], with the union of
#    their [[test]] required-features. Pure-Python scan: no external tool so it
#    works identically on images without ripgrep.
mapfile -t PKGS < <(cargo metadata --no-deps --format-version 1 2>/dev/null | python3 -c '
import json,sys,os,re
def has_host_test(d):
    for base in ("src","tests"):
        for root,_dirs,files in os.walk(os.path.join(d,base)):
            for fn in files:
                if fn.endswith(".rs"):
                    try:
                        if "#[test]" in open(os.path.join(root,fn),encoding="utf-8",errors="ignore").read():
                            return True
                    except OSError:
                        pass
    return False
for p in json.load(sys.stdin)["packages"]:
    d=os.path.dirname(p["manifest_path"])
    if not has_host_test(d):
        continue
    feats=set()
    try:
        toml=open(os.path.join(d,"Cargo.toml"),encoding="utf-8",errors="ignore").read()
    except OSError:
        toml=""
    for blk in re.findall(r"(?ms)^\[\[test\]\].*?(?=^\[|\Z)", toml):
        for rf in re.findall(r"required-features\s*=\s*\[([^\]]*)\]", blk):
            feats.update(re.findall(r"\"([^\"]+)\"", rf))
    print("%s\t%s" % (p["name"], ",".join(sorted(feats))))
')

if [ "${#PKGS[@]}" -eq 0 ]; then
    echo "ERROR: host-test discovery found 0 workspace members with #[test];" >&2
    echo "       refusing to report success vacuously (check cargo/python3)." >&2
    exit 1
fi

for row in "${PKGS[@]}"; do
    name="${row%%$'\t'*}"; auto="${row#*$'\t'}"
    [ -n "${SKIP[$name]:-}" ] && { SKIPPED+=("$name — ${SKIP[$name]}"); continue; }
    # Merge the auto-detected required-features with the per-crate extras.
    extra="$(printf '%s\n' "${auto//,/$'\n'}" "${FEATURES[$name]:-}" | tr ',' '\n' | sed '/^$/d' | sort -u | paste -sd, -)"
    if [ -n "$extra" ]; then
        run "cargo test -p $name --features $extra" -p "$name" --features "$extra" --lib --tests
    else
        run "cargo test -p $name" -p "$name" --lib --tests
    fi
done

# 2. Nested host test sub-crates (their own Cargo.toml under a tests/ tree).
#    These may be bin- or integration-only (no lib target), so do not pass
#    --lib; --tests runs whatever test targets they declare.
found_sub=0
while IFS= read -r sub_manifest; do
    found_sub=1
    run "cargo test --manifest-path $sub_manifest" --manifest-path "$sub_manifest" --tests
done < <(find . -type f -path '*/tests/*/Cargo.toml' -not -path './target/*' -not -path './vendor/*' | sort)

echo "=================================================="
for r in "${RESULTS[@]}"; do echo "  $r"; done
for s in "${SKIPPED[@]}"; do echo "  SKIP  $s"; done
echo "host-tests: $(( ${#RESULTS[@]} )) run, ${#SKIPPED[@]} skipped"
if [ "$fail" -eq 0 ]; then echo "ALL HOST TESTS PASSED (or skipped-with-reason)"; else echo "HOST TEST FAILURES present"; fi
exit "$fail"
