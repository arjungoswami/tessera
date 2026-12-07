#!/usr/bin/env bash
# Mutation check: plant one known bug at a time in PayoutVault and confirm the
# test suite catches it. A guarantee whose tests still pass with the bug in
# place is not really tested.
#
# Usage: ./mutation-check.sh            (Foundry tests only, ~30 s)
#        WITH_HALMOS=1 ./mutation-check.sh   (HALMOS="uvx --from halmos halmos" if not installed)
set -euo pipefail

here="$(cd "$(dirname "$0")" && pwd)"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

# name | perl substitution applied to src/PayoutVault.sol
mutations=(
  "exactly-once: never mark executed|s/executed\[messageId\] = true;//"
  "exactly-once: skip the replay check|s/if \(executed\[messageId\]\) revert AlreadyExecuted\(messageId\);//"
  "access: anyone can pay|s/onlyOperator whenNotPaused/whenNotPaused/"
  "pause: ignored|s/external onlyOperator whenNotPaused/external onlyOperator/"
  "limit: check removed|s/if \(amount > remaining\) revert DailyLimitExceeded\(amount, remaining\);//"
  "limit: never resets|s/spentToday = 0;//"
  "conservation: totalPaid not tracked|s/totalPaid \+= amount;//"
  "guardian: can unpause|s/function unpause\(\) external onlyOwner/function unpause() external/"
)

export FOUNDRY_FUZZ_RUNS=256
export FOUNDRY_INVARIANT_RUNS=64
survived=0
printf '%-45s %s\n' "mutation" "result"
for m in "${mutations[@]}"; do
  name="${m%%|*}"
  sub="${m#*|}"
  rm -rf "$work/c" && mkdir -p "$work/c"
  cp -R "$here/src" "$here/test" "$here/foundry.toml" "$work/c/"
  ln -s "$here/lib" "$work/c/lib"
  perl -0pi -e "$sub" "$work/c/src/PayoutVault.sol"
  if cmp -s "$here/src/PayoutVault.sol" "$work/c/src/PayoutVault.sol"; then
    printf '%-45s %s\n' "$name" "ERROR: mutation did not apply"
    survived=$((survived + 1))
    continue
  fi
  caught=""
  if ! (cd "$work/c" && forge test >/dev/null 2>&1); then caught="forge"; fi
  if [ -n "${WITH_HALMOS:-}" ]; then
    if ! (cd "$work/c" && ${HALMOS:-halmos} --contract PayoutVaultSymbolicTest >/dev/null 2>&1); then
      caught="${caught:+$caught+}halmos"
    fi
  fi
  if [ -n "$caught" ]; then
    printf '%-45s %s\n' "$name" "caught ($caught)"
  else
    printf '%-45s %s\n' "$name" "SURVIVED"
    survived=$((survived + 1))
  fi
done

if [ "$survived" -ne 0 ]; then
  echo "$survived mutation(s) survived" >&2
  exit 1
fi
echo "all mutations caught"
