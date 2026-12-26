#!/usr/bin/env bash
# M4: rider location pings, nearby search, offline after 60 s
# SLOW=1 also waits 65 s to check that a silent rider goes offline.
source "$(dirname "$0")/lib.sh"
echo "M4: rider locations  ($BASE_URL)"

req POST /api/eval/actors "" '{"riders":2,"restaurants":0,"customers":1,"near":{"lat":19.07,"lng":72.87}}'
[[ $STATUS == 200 ]] || { echo "eval hook failed ($STATUS): $RESP"; exit 1; }
R1=$(jq -r '.riders[0].token' <<<"$RESP"); R1_ID=$(jq -r '.riders[0].id' <<<"$RESP")
R2=$(jq -r '.riders[1].token' <<<"$RESP"); R2_ID=$(jq -r '.riders[1].id' <<<"$RESP")
CUST=$(jq -r '.customers[0].token' <<<"$RESP")

# Admin token for the nearby view (send X-Admin-Key if the route is protected)
req GET /api/eval/admin-token "" "" ${ADMIN_KEY:+-H "X-Admin-Key: $ADMIN_KEY"}
ADMIN=$(jq -r '.token // empty' <<<"$RESP")
[[ -n $ADMIN ]] || { echo "could not get an admin token ($STATUS): $RESP"; exit 1; }

# A unique spot per run, so riders left over from earlier runs don't get in the way
LAT=$(awk -v r="$RANDOM" 'BEGIN { printf "%.4f", 18.90 + r / 32767 * 0.30 }')
LNG=72.8700
FAR_LAT=$(awk -v l="$LAT" 'BEGIN { printf "%.4f", l + 0.05 }')   # about 5.5 km north

req POST "/api/riders/$R1_ID/location" "$R1" "{\"lat\":$LAT,\"lng\":$LNG}"
check "rider can report own location" 200
req POST "/api/riders/$R2_ID/location" "$R2" "{\"lat\":$FAR_LAT,\"lng\":$LNG}"
check "second rider reports a location 5.5 km away" 200

req POST "/api/riders/$R2_ID/location" "$R1" "{\"lat\":$LAT,\"lng\":$LNG}"
check "rider cannot report another rider's location" 403
req POST "/api/riders/$R1_ID/location" "$CUST" "{\"lat\":$LAT,\"lng\":$LNG}"
check "customer cannot report a rider location" 403
req POST "/api/riders/$R1_ID/location" "" "{\"lat\":$LAT,\"lng\":$LNG}"
check "no token gives 401" 401
req POST "/api/riders/$R1_ID/location" "$R1" '{"lat":500,"lng":72.87}'
check "lat 500 gives 400" 400 VALIDATION_ERROR
req POST "/api/riders/$R1_ID/location" "$R1" '{"lat":89.9,"lng":72.87}'
check "lat beyond what Redis GEO stores gives 400" 400 VALIDATION_ERROR
req POST "/api/riders/$R1_ID/location" "$R1" '{"lat":19.07}'
check "missing lng gives 400" 400 VALIDATION_ERROR

req GET "/api/riders/nearby?lat=$LAT&lng=$LNG&radius_km=3" "$ADMIN" ""
check "admin can list nearby riders" 200
check_true "near rider is listed" grep -q "$R1_ID" <<<"$RESP"
check_true "far rider (5.5 km) is not listed in 3 km" bash -c "! grep -q '$R2_ID' <<<'$RESP'"
check_true "near rider is listed first, a few metres away" test "$(jq --arg id "$R1_ID" '.riders[0].rider_id == $id and .riders[0].distance_km < 0.05' <<<"$RESP")" = true

req GET "/api/riders/nearby?lat=$LAT&lng=$LNG&radius_km=10" "$ADMIN" ""
check_true "far rider appears in a 10 km search" grep -q "$R2_ID" <<<"$RESP"

req GET "/api/riders/nearby?lat=$LAT&lng=$LNG" "$CUST" ""
check "customer cannot use the nearby view" 403
req GET "/api/riders/nearby?lat=abc&lng=$LNG" "$ADMIN" ""
check "bad query gives 400" 400 VALIDATION_ERROR

if [[ ${SLOW:-0} == 1 ]]; then
  echo "  ...waiting 65 s with no pings from rider 1"
  sleep 65
  req GET "/api/riders/nearby?lat=$LAT&lng=$LNG&radius_km=3" "$ADMIN" ""
  check_true "silent rider is offline after 60 s" bash -c "! grep -q '$R1_ID' <<<'$RESP'"
  req POST "/api/riders/$R1_ID/location" "$R1" "{\"lat\":$LAT,\"lng\":$LNG}"
  req GET "/api/riders/nearby?lat=$LAT&lng=$LNG&radius_km=3" "$ADMIN" ""
  check_true "a new ping brings the rider back online" grep -q "$R1_ID" <<<"$RESP"
fi

summary
