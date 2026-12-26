#!/usr/bin/env bash
# Runs every smoke test against BASE_URL (default http://localhost:8080).
# Example: BASE_URL=https://tomato.riteshbuilt.com ./scripts/run_all.sh
cd "$(dirname "$0")" || exit 1
failed=0
for t in test_m*.sh; do
  echo "=============================="
  bash "$t" || failed=1
done
echo "=============================="
[[ $failed -eq 0 ]] && echo "ALL SMOKE TESTS PASSED" || echo "SOME SMOKE TESTS FAILED"
exit $failed
