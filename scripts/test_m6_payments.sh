#!/usr/bin/env bash
# M3: signed payment webhook, forged and replayed events, pay-before-accept
source "$(dirname "$0")/lib.sh"
echo "M3: payments webhook  ($BASE_URL)"
make_actors

new_order "$CUST1" "pay-$RUN" "$(order_body "$REST1_ID" 2)"
[[ $STATUS == 201 ]] || { echo "could not create order: $RESP"; exit 1; }
OID=$ORDER_ID

EVENT=$(payment_body "evt_$RUN" "$OID")
SIG=$(sign "$EVENT")

webhook "$EVENT" "$(sign "$EVENT" "" whsec_wrong_secret)"
check "forged signature is rejected" 401
webhook "$EVENT" "$(sign "$EVENT" 1000)"
check "old timestamp is rejected" 401
webhook "$EVENT" ""
check "missing signature is rejected" 401
webhook "${EVENT/241.0/1.0}" "$SIG"
check "body changed after signing is rejected" 401

webhook "$EVENT" "$SIG"
check "valid signed event is accepted" 200
req GET "/api/orders/$OID" "$CUST1" ""
check_true "order is now PAID" test "$(jq -r .payment_status <<<"$RESP")" = PAID

webhook "$EVENT" "$SIG"
check "replayed event is rejected" 409 DUPLICATE_EVENT

UNKNOWN=$(payment_body "evt_unknown_$RUN" 00000000-0000-7000-8000-000000000000)
webhook "$UNKNOWN" "$(sign "$UNKNOWN")"
check "event for an unknown order gives 404" 404 NOT_FOUND

set_status "$REST1" "$OID" ACCEPTED
check "restaurant can accept after payment" 200
set_status "$REST1" "$OID" READY
check "restaurant can mark it READY" 200

new_order "$CUST1" "fail-$RUN" "$(order_body "$REST1_ID" 2)"
FAILED=$(payment_body "evt_failed_$RUN" "$ORDER_ID" payment.failed)
webhook "$FAILED" "$(sign "$FAILED")"
check "payment.failed is recorded" 200
req GET "/api/orders/$ORDER_ID" "$CUST1" ""
check_true "failed payment leaves the order unpaid" test "$(jq -r .payment_status <<<"$RESP")" = PENDING

summary
