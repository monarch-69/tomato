#!/usr/bin/env bash
# M5: live tracking over SSE. Every status change arrives (even back to back), the rider's
# location and ETA appear once assigned, the ETA drops as the rider gets closer, and the
# stream ends by itself after DELIVERED.
source "$(dirname "$0")/lib.sh"
echo "M5: live tracking  ($BASE_URL)"

# A random far-away spot per run, so no other run's riders take this order
LAT=$(awk -v r="$RANDOM" 'BEGIN { printf "%.4f", 30 + r / 32767 * 5 }')
LNG=$(awk -v r="$RANDOM" 'BEGIN { printf "%.4f", 75 + r / 32767 * 5 }')
north() { awk -v l="$LAT" -v d="$1" 'BEGIN { printf "%.4f", l + d }'; }

req POST /api/eval/actors "" "{\"riders\":1,\"restaurants\":1,\"customers\":2,\"near\":{\"lat\":$LAT,\"lng\":$LNG}}"
[[ $STATUS == 200 ]] || { echo "eval hook failed ($STATUS): $RESP"; exit 1; }
RIDER=$(jq -r '.riders[0].token' <<<"$RESP"); RIDER_ID=$(jq -r '.riders[0].id' <<<"$RESP")
REST=$(jq -r '.restaurants[0].token' <<<"$RESP"); REST_ID=$(jq -r '.restaurants[0].id' <<<"$RESP")
CUST=$(jq -r '.customers[0].token' <<<"$RESP"); OTHER=$(jq -r '.customers[1].token' <<<"$RESP")

ping() { req POST "/api/riders/$RIDER_ID/location" "$RIDER" "{\"lat\":$1,\"lng\":$LNG}"; }
ping "$(north 0.02)"   # rider starts ~2.2 km north of the drop-off

new_order "$CUST" "track-$RUN" \
  "{\"restaurant_id\":\"$REST_ID\",\"items\":[{\"name\":\"Roll\",\"qty\":1,\"price\":100}],\"dropoff\":{\"lat\":$LAT,\"lng\":$LNG}}"
OID=$ORDER_ID
check "order created" 201

TRACK="$BASE_URL/api/orders/$OID/track"
code=$(curl -s -o /dev/null -w '%{http_code}' --max-time 3 "$TRACK")
check_true "no token gives 401" test "$code" = 401
code=$(curl -s -o /dev/null -w '%{http_code}' --max-time 3 -H "Authorization: Bearer $OTHER" "$TRACK")
check_true "another customer gets 404" test "$code" = 404
ctype=$(curl -s -o /dev/null -D - --max-time 2 "$TRACK?token=$CUST" | tr -d '\r' | awk -F': ' 'tolower($1)=="content-type"{print $2}')
check_true "?token= works and the response is an event stream" test "$ctype" = "text/event-stream"

# Open the stream and keep it running in the background
curl -sN --max-time 120 -H "Authorization: Bearer $CUST" "$TRACK" > "$TMP/stream" &
STREAM_PID=$!
sleep 1.5

pay "$OID"
set_status "$REST" "$OID" ACCEPTED
set_status "$REST" "$OID" READY      # back to back on purpose: both must still arrive

OFFER=""
for _ in $(seq 20); do
  req GET "/api/riders/$RIDER_ID/offers" "$RIDER" ""
  OFFER=$(jq -r --arg o "$OID" '.offers[] | select(.order_id == $o) | .offer_id' <<<"$RESP" | head -1)
  [[ -n $OFFER ]] && break
  sleep 0.5
done
req POST "/api/riders/$RIDER_ID/offers/$OFFER/accept" "$RIDER" ""
check "rider accepts" 200
sleep 2
set_status "$RIDER" "$OID" PICKED_UP
sleep 1.5
ping "$(north 0.015)"; sleep 1.5
ping "$(north 0.005)"; sleep 1.5      # much closer now
set_status "$RIDER" "$OID" DELIVERED

# The stream should end by itself shortly after DELIVERED
for _ in $(seq 10); do kill -0 "$STREAM_PID" 2>/dev/null || break; sleep 0.5; done
if kill -0 "$STREAM_PID" 2>/dev/null; then ended=no; kill "$STREAM_PID"; else ended=yes; fi
check_true "stream closes by itself after DELIVERED" test "$ended" = yes

grep '^data: ' "$TMP/stream" | sed 's/^data: //' > "$TMP/events"
statuses=$(jq -rs '[.[] | select(.type == "status") | .event | select(. == "PLACED" or . == "ACCEPTED" or . == "READY" or . == "PICKED_UP" or . == "DELIVERED")] | join(",")' "$TMP/events")
check_true "every status change arrives, in order ($statuses)" test "$statuses" = "PLACED,ACCEPTED,READY,PICKED_UP,DELIVERED"
check_true "payment and assignment events arrive" test "$(jq -rs '[.[] | select(.type == "status") | .event] | (index("PAID") != null and index("ASSIGNED") != null)' "$TMP/events")" = true
check_true "once assigned, updates carry the rider's location and an ETA" \
  test "$(jq -rs '[.[] | select(.type == "update" and .status == "READY" and .rider_id != null and .rider_location != null and .eta_seconds > 0)] | length > 0' "$TMP/events")" = true
first_eta=$(jq -rs '[.[] | select(.type == "update" and .status == "PICKED_UP" and .eta_seconds != null) | .eta_seconds] | first' "$TMP/events")
last_eta=$(jq -rs '[.[] | select(.type == "update" and .status == "PICKED_UP" and .eta_seconds != null) | .eta_seconds] | last' "$TMP/events")
check_true "ETA drops as the rider gets closer ($first_eta s -> $last_eta s)" test "$first_eta" -gt "$last_eta"
check_true "last update is DELIVERED with ETA 0" \
  test "$(jq -rs '[.[] | select(.type == "update")] | last | (.status == "DELIVERED" and .eta_seconds == 0)' "$TMP/events")" = true

summary
