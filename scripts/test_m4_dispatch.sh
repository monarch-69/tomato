#!/usr/bin/env bash
# M4: dispatch. READY orders are offered to a nearby free rider, accept assigns exactly once,
# capacity is respected. SLOW=1 also checks the 30 s timeout: late accept fails, order moves on.
source "$(dirname "$0")/lib.sh"
echo "M4: dispatch  ($BASE_URL)"

# A random far-away spot per run, so riders from earlier runs never get these orders
LAT=$(awk -v r="$RANDOM" 'BEGIN { printf "%.4f", 10 + r / 32767 * 20 }')
LNG=$(awk -v r="$RANDOM" 'BEGIN { printf "%.4f", 70 + r / 32767 * 15 }')

# Capacity 1 per rider, so we can see a full rider being skipped
req POST /api/eval/actors "" "{\"riders\":2,\"restaurants\":1,\"customers\":1,\"near\":{\"lat\":$LAT,\"lng\":$LNG},\"rider_capacity\":1}"
[[ $STATUS == 200 ]] || { echo "eval hook failed ($STATUS): $RESP"; exit 1; }
RT[0]=$(jq -r '.riders[0].token' <<<"$RESP"); RID[0]=$(jq -r '.riders[0].id' <<<"$RESP")
RT[1]=$(jq -r '.riders[1].token' <<<"$RESP"); RID[1]=$(jq -r '.riders[1].id' <<<"$RESP")
REST=$(jq -r '.restaurants[0].token' <<<"$RESP"); REST_ID=$(jq -r '.restaurants[0].id' <<<"$RESP")
CUST=$(jq -r '.customers[0].token' <<<"$RESP")

ping_riders() {
  for i in 0 1; do req POST "/api/riders/${RID[$i]}/location" "${RT[$i]}" "{\"lat\":$LAT,\"lng\":$LNG}"; done
}

# ready_order KEY -> ORDER_ID of a paid order the restaurant has marked READY
ready_order() {
  new_order "$CUST" "$1-$RUN" "$(order_body "$REST_ID" 1)"
  local oid=$ORDER_ID
  pay "$oid"
  set_status "$REST" "$oid" ACCEPTED
  set_status "$REST" "$oid" READY
  ORDER_ID=$oid
}

# wait_for_offer ORDER_ID -> sets W (index of the rider holding it) and OFFER_ID; polls up to 10 s
wait_for_offer() {
  W=""; OFFER_ID=""
  for _ in $(seq 20); do
    for i in 0 1; do
      req GET "/api/riders/${RID[$i]}/offers" "${RT[$i]}" ""
      OFFER_ID=$(jq -r --arg o "$1" '.offers[] | select(.order_id == $o) | .offer_id' <<<"$RESP" | head -1)
      [[ -n $OFFER_ID ]] && { W=$i; return 0; }
    done
    sleep 0.5
  done
  return 1
}

ping_riders
check "riders report their location" 200

ready_order first
ORDER1=$ORDER_ID
check "order is READY" 200
check_true "a nearby rider gets an offer within 10 s" wait_for_offer "$ORDER1"
A=$W; B=$((1 - W)); OFFER1=$OFFER_ID

req GET "/api/riders/${RID[$B]}/offers" "${RT[$B]}" ""
check_true "only one rider holds the offer" bash -c "! grep -q '$ORDER1' <<<'$RESP'"
req GET "/api/riders/${RID[$A]}/offers" "${RT[$B]}" ""
check "a rider cannot read another rider's offers" 403
req POST "/api/riders/${RID[$B]}/offers/$OFFER1/accept" "${RT[$B]}" ""
check "another rider cannot accept this offer" 404 NOT_FOUND

req POST "/api/riders/${RID[$A]}/offers/$OFFER1/accept" "${RT[$A]}" ""
check "rider accepts the offer" 200
check_true "order now has this rider" test "$(jq -r .rider_id <<<"$RESP")" = "${RID[$A]}"
req POST "/api/riders/${RID[$A]}/offers/$OFFER1/accept" "${RT[$A]}" ""
check "a retried accept gives the same answer" 200
req GET "/api/orders/$ORDER1" "$CUST" ""
check_true "customer sees the assigned rider" test "$(jq -r .rider_id <<<"$RESP")" = "${RID[$A]}"

# Rider A is now full (capacity 1), so the next order must go to rider B
ready_order second
ORDER2=$ORDER_ID
check_true "next order is offered to someone" wait_for_offer "$ORDER2"
check_true "a full rider is skipped: it goes to the other rider" test "$W" = "$B"
req POST "/api/riders/${RID[$B]}/offers/$OFFER_ID/accept" "${RT[$B]}" ""
check "the other rider accepts it" 200

set_status "${RT[$B]}" "$ORDER1" PICKED_UP
check "a rider not assigned to the order cannot pick it up" 403
set_status "${RT[$A]}" "$ORDER1" PICKED_UP
check "assigned rider picks it up" 200
set_status "${RT[$A]}" "$ORDER1" DELIVERED
check "assigned rider delivers it" 200
set_status "${RT[$B]}" "$ORDER2" PICKED_UP
set_status "${RT[$B]}" "$ORDER2" DELIVERED
check "second order delivered, both riders are free again" 200

if [[ ${SLOW:-0} == 1 ]]; then
  ping_riders
  ready_order third
  ORDER3=$ORDER_ID
  check_true "third order is offered" wait_for_offer "$ORDER3"
  X=$W; Y=$((1 - W)); OLD=$OFFER_ID
  echo "  ...not accepting; waiting 32 s for the offer to time out"
  sleep 32
  req POST "/api/riders/${RID[$X]}/offers/$OLD/accept" "${RT[$X]}" ""
  check "accepting after the 30 s timeout fails" 409 OFFER_EXPIRED
  check_true "the order moves to the next rider" wait_for_offer "$ORDER3"
  check_true "and it is the other rider" test "$W" = "$Y"
fi

summary
