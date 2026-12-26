#!/usr/bin/env bash
# M2: order creation with Idempotency-Key, state machine, access rules
source "$(dirname "$0")/lib.sh"
echo "M2: orders  ($BASE_URL)"
make_actors

BODY=$(order_body "$REST1_ID" 2)
new_order "$CUST1" "k1-$RUN" "$BODY"
check "create order gives 201" 201
check_true "new order is PLACED and unpaid" test "$(jq -r '.status + " " + .payment_status' <<<"$RESP")" = "PLACED PENDING"
check_true "total is computed by the server (2 x 120.5)" test "$(jq '.total == 241' <<<"$RESP")" = true
FIRST_ID=$ORDER_ID

new_order "$CUST1" "k1-$RUN" "$BODY"
check "retry with same key gives 201" 201
check_true "retry returns the same order" test "$ORDER_ID" = "$FIRST_ID"
check_true "retry is marked Idempotent-Replayed" grep -qi '^idempotent-replayed: true' <<<"$HEADERS"

new_order "$CUST1" "k1-$RUN" "$(order_body "$REST1_ID" 3)"
check "same key with a different body is rejected" 409 IDEMPOTENCY_KEY_REUSED

req POST /api/orders "$CUST1" "$BODY"
check "missing Idempotency-Key gives 400" 400 VALIDATION_ERROR

new_order "$CUST1" "k2-$RUN" '{bad json'
check "bad JSON gives 400" 400 VALIDATION_ERROR

new_order "$CUST1" "k3-$RUN" "$(order_body "$REST1_ID" 0)"
check "qty 0 gives 400" 400 VALIDATION_ERROR

new_order "$RIDER1" "k4-$RUN" "$BODY"
check "a rider cannot create orders" 403

new_order "$CUST1" "k5-$RUN" "$(order_body 00000000-0000-7000-8000-000000000000 1)"
check "unknown restaurant gives 404" 404 NOT_FOUND

# two identical requests at the same moment must create one order
for i in 1 2; do
  curl -s -X POST "$BASE_URL/api/orders" -H "Authorization: Bearer $CUST1" -H "Idempotency-Key: par-$RUN" \
    -H 'Content-Type: application/json' --data-raw "$BODY" -o "$TMP/par$i" &
done
wait
check_true "parallel retries create one order" test "$(jq -r .id "$TMP/par1")" = "$(jq -r .id "$TMP/par2")"

req GET "/api/orders/$FIRST_ID" "$CUST1" ""
check "owner can read the order" 200
req GET "/api/orders/$FIRST_ID" "$REST1" ""
check "its restaurant can read the order" 200
req GET "/api/orders/$FIRST_ID" "$CUST2" ""
check "another customer gets 404" 404 NOT_FOUND
req GET /api/orders/not-a-uuid "$CUST1" ""
check "bad order id gives 400" 400 VALIDATION_ERROR

set_status "$REST1" "$FIRST_ID" ACCEPTED
check "accepting an unpaid order is blocked" 409 PAYMENT_REQUIRED
set_status "$REST1" "$FIRST_ID" READY
check "skipping a step is illegal" 409 ILLEGAL_TRANSITION
set_status "$CUST1" "$FIRST_ID" ACCEPTED
check "a customer cannot accept" 403
set_status "$REST2" "$FIRST_ID" ACCEPTED
check "another restaurant cannot touch it" 403
set_status "$REST1" "$FIRST_ID" SHIPPED
check "unknown status gives 400" 400 VALIDATION_ERROR

set_status "$CUST1" "$FIRST_ID" CANCELLED
check "customer can cancel a PLACED order" 200
set_status "$CUST1" "$FIRST_ID" CANCELLED
check "nothing leaves CANCELLED" 409 ILLEGAL_TRANSITION

summary
