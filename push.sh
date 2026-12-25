#!/usr/bin/env bash
set -euo pipefail

commit_message=$1-

echo "Intiating push...\n"
echo "current status...\n"
git status
echo "git add .\n"
git add .
echo "git commit -m $commit_message\n"
git commit -m "$commit_message"
echo "git push -u origin master\n"
git push -u origin master
