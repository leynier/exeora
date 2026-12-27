#!/bin/sh
# usage: only-cli-changed.sh <deployed commit> <commit to deploy>
#
# Succeeds when the two differ in nothing but the CLI's folder, which no part
# of the deployed gateway or site is built from. Fails for everything else, a
# commit that is not known or cannot be fetched included: then it is deployed.
set -u
deployed="${1:-}"
wanted="${2:-}"

case "$deployed" in
  '' | *[!0-9a-f]*)
    echo "No deployed commit is known: deploy."
    exit 1
    ;;
esac
if ! git cat-file -e "$deployed^{commit}" 2>/dev/null &&
  ! git fetch --quiet --no-tags --depth=1 origin "$deployed"; then
  echo "The deployed commit $deployed cannot be read: deploy."
  exit 1
fi

git diff --quiet "$deployed" "$wanted" -- . ':(top,exclude)crates/exeora-cli'
case $? in
  0) echo "Nothing but the CLI changed since $deployed: no deploy." ;;
  1)
    echo "Changed since $deployed: deploy."
    git diff --name-only "$deployed" "$wanted" -- . ':(top,exclude)crates/exeora-cli' | head -20
    exit 1
    ;;
  *)
    echo "The two commits cannot be compared: deploy."
    exit 1
    ;;
esac
