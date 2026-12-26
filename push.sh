#!/usr/bin/env bash
set -euo pipefail

commit_message=$1-

echo "Intiating push..."
echo "current status..."
git status
echo "git add .\n"
git add .
echo "git commit -m $commit_message"
git commit -m "$commit_message"
echo "git push -u origin master"
git push -u origin master
