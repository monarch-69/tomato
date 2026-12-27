#!/usr/bin/env python3
"""Dispatch load test, like the graders' simulator: N riders, M orders, zero double assignment.

Riders ping every 5 s, poll their offers, accept, then pick up and deliver (freeing capacity).
Orders are created, paid, accepted and marked READY at a steady rate.
Reports assignments, double assignments and READY -> assigned latency (p50/p95/p99).

Usage:  BASE_URL=http://localhost:8080 RIDERS=100 ORDERS=300 ./scripts/load_dispatch.py
Needs only the Python standard library. The server must run with EVAL_ENABLED=true.
"""
import hashlib, hmac, json, os, random, threading, time, urllib.error, urllib.request
from concurrent.futures import ThreadPoolExecutor

BASE = os.environ.get("BASE_URL", "http://localhost:8080").rstrip("/")
SECRET = os.environ.get("WEBHOOK_SECRET", "whsec_aiopen_r2_test")
RIDERS = int(os.environ.get("RIDERS", 100))
ORDERS = int(os.environ.get("ORDERS", 300))
RATE = float(os.environ.get("ORDERS_PER_SEC", 2.5))  # 300 orders in 2 minutes
TIMEOUT = float(os.environ.get("TIMEOUT_SECS", 240))


def call(method, path, token=None, body=None, headers=None):
    data = None if body is None else (body if isinstance(body, bytes) else json.dumps(body).encode())
    req = urllib.request.Request(BASE + path, data=data, method=method)
    req.add_header("Content-Type", "application/json")
    if token:
        req.add_header("Authorization", f"Bearer {token}")
    for k, v in (headers or {}).items():
        req.add_header(k, v)
    try:
        with urllib.request.urlopen(req, timeout=15) as r:
            return r.status, json.loads(r.read() or b"{}")
    except urllib.error.HTTPError as e:
        return e.code, json.loads(e.read() or b"{}")


def pct(values, p):
    s = sorted(values)
    return s[min(len(s) - 1, int(round(p / 100 * (len(s) - 1))))] if s else float("nan")


# A random far-away spot so earlier runs' riders don't interfere
lat, lng = round(random.uniform(10, 30), 4), round(random.uniform(70, 85), 4)
status, actors = call("POST", "/api/eval/actors", body={
    "riders": RIDERS, "restaurants": 10, "customers": ORDERS,
    "near": {"lat": lat, "lng": lng}, "rider_capacity": 2})
assert status == 200, f"eval hook failed: {status} {actors}"
riders, restaurants, customers = actors["riders"], actors["restaurants"], actors["customers"]

lock = threading.Lock()
ready_at, assigned_at, winner = {}, {}, {}  # order id -> time / rider id
doubles, errors = [], []
stop = threading.Event()


def rider_loop(r):
    last_ping = 0.0
    while not stop.is_set():
        if time.time() - last_ping >= 5:
            jitter = {"lat": lat + random.uniform(-0.01, 0.01), "lng": lng + random.uniform(-0.01, 0.01)}
            call("POST", f"/api/riders/{r['id']}/location", r["token"], jitter)
            last_ping = time.time()
        _, body = call("GET", f"/api/riders/{r['id']}/offers", r["token"])
        for o in body.get("offers", []):
            st, order = call("POST", f"/api/riders/{r['id']}/offers/{o['offer_id']}/accept", r["token"])
            if st != 200:
                continue
            oid = order["id"]
            with lock:
                if oid in winner and winner[oid] != r["id"]:
                    doubles.append(oid)
                winner[oid] = r["id"]
                assigned_at.setdefault(oid, time.time())
            for s in ("PICKED_UP", "DELIVERED"):
                call("POST", f"/api/orders/{oid}/status", r["token"], {"status": s})
        time.sleep(0.5)


def place_order(i):
    c, rest = customers[i], restaurants[i % len(restaurants)]
    st, order = call("POST", "/api/orders", c["token"],
                     {"restaurant_id": rest["id"], "items": [{"name": "Roll", "qty": 1, "price": 100.0}]},
                     {"Idempotency-Key": f"load-{i}"})
    if st != 201:
        errors.append(f"create {st} {order}")
        return
    oid = order["id"]
    event = json.dumps({"id": f"evt-{oid}", "type": "payment.succeeded", "data": {"order_id": oid, "amount": 100.0}})
    t = str(int(time.time()))
    sig = hmac.new(SECRET.encode(), f"{t}.{event}".encode(), hashlib.sha256).hexdigest()
    call("POST", "/api/payments/webhook", body=event.encode(), headers={"X-Signature": f"t={t},v1={sig}"})
    for s in ("ACCEPTED", "READY"):
        st, body = call("POST", f"/api/orders/{oid}/status", rest["token"], {"status": s})
        if st != 200:
            errors.append(f"{s} {st} {body}")
            return
    with lock:
        ready_at[oid] = time.time()


threads = [threading.Thread(target=rider_loop, args=(r,), daemon=True) for r in riders]
for t in threads:
    t.start()
time.sleep(1)  # first pings land

print(f"{RIDERS} riders, {ORDERS} orders at {RATE}/s against {BASE}")
started = time.time()
with ThreadPoolExecutor(max_workers=20) as pool:
    for i in range(ORDERS):
        pool.submit(place_order, i)
        time.sleep(1 / RATE)

while time.time() - started < TIMEOUT:
    with lock:
        if len(ready_at) and all(o in assigned_at for o in ready_at):
            break
    time.sleep(1)
stop.set()

lat_s = [assigned_at[o] - ready_at[o] for o in ready_at if o in assigned_at]
print(f"orders READY:        {len(ready_at)} / {ORDERS}")
print(f"orders assigned:     {len(lat_s)}")
print(f"double assignments:  {len(doubles)}")
print(f"errors:              {len(errors)}" + (f"  e.g. {errors[0]}" if errors else ""))
print(f"READY -> assigned:   p50 {pct(lat_s, 50):.2f}s  p95 {pct(lat_s, 95):.2f}s  p99 {pct(lat_s, 99):.2f}s")
print(f"total time:          {time.time() - started:.0f}s")
ok = not doubles and not errors and len(lat_s) == len(ready_at) == ORDERS
print("PASS" if ok else "FAIL")
raise SystemExit(0 if ok else 1)
