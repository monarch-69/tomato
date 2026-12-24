#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")"
git pull --ff-only
docker compose up -d postgres redis
cargo build --release
sudo systemctl restart tomato-live
sleep 2
curl -fsS http://127.0.0.1:8080/health && echo
