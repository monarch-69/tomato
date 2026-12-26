#!/usr/bin/env bash
# M0/M1: health check, error format, eval hook, JWT auth
source "$(dirname "$0")/lib.sh"
echo "M1: health, errors, eval hook, auth  ($BASE_URL)"

req GET /health "" ""
check "health is 200" 200
check_true "health reports ok" test "$(jq -r .status <<<"$RESP")" = ok

req GET /does-not-exist "" ""
check "unknown route gives JSON 404" 404 NOT_FOUND

req POST /api/eval/actors "" '{"riders":2,"restaurants":1,"customers":1,"near":{"lat":19.07,"lng":72.87},"rider_capacity":2}'
check "eval hook creates actors" 200
check_true "2 riders returned" test "$(jq '.riders | length' <<<"$RESP")" = 2
check_true "riders have id, token, capacity 2" test "$(jq '[.riders[] | select(.id and .token and .capacity == 2)] | length' <<<"$RESP")" = 2
check_true "restaurants and customers have id + token" test "$(jq '[(.restaurants + .customers)[] | select(.id and .token)] | length' <<<"$RESP")" = 2
TOKEN=$(jq -r '.customers[0].token' <<<"$RESP")

req POST /api/eval/actors "" '{"riders":1,"near":{"lat":500,"lng":72.87}}'
check "eval hook rejects lat 500" 400 VALIDATION_ERROR

req POST /api/eval/actors "" '{bad json'
check "bad JSON gives JSON 400" 400 VALIDATION_ERROR

req GET /api/orders/00000000-0000-7000-8000-000000000000 "" ""
check "no token gives 401" 401

req GET /api/orders/00000000-0000-7000-8000-000000000000 "not-a-real-token" ""
check "bad token gives 401" 401

req GET /api/orders/00000000-0000-7000-8000-000000000000 "$TOKEN" ""
check "valid token reaches the handler (404 for a missing order)" 404 NOT_FOUND

summary
