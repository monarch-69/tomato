#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")"
git pull --ff-only
docker compose up --wait -d postgres redis
sqlx migrate run
cargo build --release
sudo systemctl restart tomato
sleep 2
curl -fsS http://127.0.0.1:8080/health && echo
