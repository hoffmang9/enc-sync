#!/usr/bin/env bash
# Fail unless Windows accepts each file's Authenticode signature. Runs on
# Windows (Git Bash), after CI signs the release files:
#
#   scripts/check-windows-signature.sh <file>...
set -euo pipefail

[[ $# -gt 0 ]] || { echo "usage: $0 <file>..." >&2; exit 2; }
for file in "$@"; do
  status=$(powershell.exe -NoProfile -Command \
    "(Get-AuthenticodeSignature -LiteralPath '$(cygpath -w "$file")').Status" | tr -d '\r')
  if [[ $status != Valid ]]; then
    echo "$file: signature status $status" >&2
    exit 1
  fi
  echo "$file: signed"
done
