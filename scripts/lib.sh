#!/usr/bin/env bash
# Shared helpers for the smoke tests. Sourced by the test_*.sh scripts.
# Needs: curl, jq, openssl. The server must run with EVAL_ENABLED=true.
set -uo pipefail

BASE_URL="${BASE_URL:-http://localhost:8080}"
WEBHOOK_SECRET="${WEBHOOK_SECRET:-whsec_aiopen_r2_test}"
RUN="$(date +%s%N)"   # makes idempotency keys and event ids unique per run
TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT
PASS=0
FAIL=0

for tool in curl jq openssl; do
  command -v "$tool" >/dev/null || { echo "missing tool: $tool"; exit 1; }
done

# req METHOD PATH TOKEN BODY [extra curl args...]  -> sets STATUS, RESP, HEADERS
req() {
  local method=$1 path=$2 token=$3 body=$4
  shift 4
  local args=(-s -X "$method" "$BASE_URL$path" -D "$TMP/headers" -o "$TMP/body" -w '%{http_code}')
  [[ -n $token ]] && args+=(-H "Authorization: Bearer $token")
  [[ -n $body ]] && args+=(-H 'Content-Type: application/json' --data-raw "$body")
  STATUS=$(curl "${args[@]}" "$@")
  RESP=$(cat "$TMP/body")
  HEADERS=$(cat "$TMP/headers")
}

pass() { PASS=$((PASS + 1)); printf '  PASS  %s\n' "$1"; }
fail() { FAIL=$((FAIL + 1)); printf '  FAIL  %s\n        %s\n' "$1" "$2"; }

# check NAME WANT_STATUS [WANT_ERROR_CODE]
check() {
  local name=$1 want=$2 code=${3:-}
  local got_code
  got_code=$(jq -r '.error.code // empty' <<<"$RESP" 2>/dev/null)
  if [[ $STATUS == "$want" && ( -z $code || $got_code == "$code" ) ]]; then
    pass "$name"
  else
    fail "$name" "want $want $code, got $STATUS $got_code: $RESP"
  fi
}

# check_true NAME COMMAND...  (passes when the command succeeds)
check_true() {
  local name=$1
  shift
  if "$@"; then pass "$name"; else fail "$name" "condition failed: $*  | last response: $RESP"; fi
}

summary() {
  echo
  echo "$PASS passed, $FAIL failed"
  [[ $FAIL -eq 0 ]]
}

# make_actors -> sets CUST1 CUST2 REST1 REST1_ID REST2 RIDER1 (tokens) via the eval hook
make_actors() {
  req POST /api/eval/actors "" '{"riders":1,"restaurants":2,"customers":2,"near":{"lat":19.07,"lng":72.87},"rider_capacity":2}'
  [[ $STATUS == 200 ]] || { echo "eval hook failed ($STATUS): $RESP"; exit 1; }
  CUST1=$(jq -r '.customers[0].token' <<<"$RESP")
  CUST2=$(jq -r '.customers[1].token' <<<"$RESP")
  REST1=$(jq -r '.restaurants[0].token' <<<"$RESP")
  REST1_ID=$(jq -r '.restaurants[0].id' <<<"$RESP")
  REST2=$(jq -r '.restaurants[1].token' <<<"$RESP")
  RIDER1=$(jq -r '.riders[0].token' <<<"$RESP")
}

order_body() { # order_body RESTAURANT_ID QTY
  printf '{"restaurant_id":"%s","items":[{"name":"Paneer roll","qty":%s,"price":120.5}]}' "$1" "$2"
}

# new_order TOKEN KEY BODY -> response in STATUS/RESP; sets ORDER_ID on success
new_order() {
  req POST /api/orders "$1" "$3" -H "Idempotency-Key: $2"
  ORDER_ID=$(jq -r '.id // empty' <<<"$RESP")
}

set_status() { # set_status TOKEN ORDER_ID STATUS
  req POST "/api/orders/$2/status" "$1" "{\"status\":\"$3\"}"
}

# sign BODY [UNIX_SECONDS] [SECRET] -> X-Signature header value
sign() {
  local body=$1 t=${2:-$(date +%s)} secret=${3:-$WEBHOOK_SECRET}
  local sig
  sig=$(printf '%s' "$t.$body" | openssl dgst -sha256 -hmac "$secret" -r | cut -d' ' -f1)
  echo "t=$t,v1=$sig"
}

payment_body() { # payment_body EVENT_ID ORDER_ID [TYPE]
  printf '{"id":"%s","type":"%s","data":{"order_id":"%s","amount":241.0}}' "$1" "${3:-payment.succeeded}" "$2"
}

# webhook BODY SIGNATURE   (empty SIGNATURE sends no header)
webhook() {
  if [[ -n $2 ]]; then
    req POST /api/payments/webhook "" "$1" -H "X-Signature: $2"
  else
    req POST /api/payments/webhook "" "$1"
  fi
}

pay() { # pay ORDER_ID  (valid, signed payment.succeeded)
  local body
  body=$(payment_body "evt_${RUN}_$1" "$1")
  webhook "$body" "$(sign "$body")"
}
