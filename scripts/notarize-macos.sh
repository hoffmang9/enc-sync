#!/usr/bin/env bash
# Notarize a signed .dmg with Apple and staple the ticket to it, so
# Gatekeeper accepts it, and the signed enc-sync inside it, even offline:
#
#   APPLE_API_KEY=... APPLE_API_KEY_ID=... APPLE_API_ISSUER_ID=... \
#     scripts/notarize-macos.sh <dmg>
#
# The three APPLE_* values are an App Store Connect API key (Users and
# Access > Integrations > Team Keys, with the Developer role): the contents
# of its AuthKey_<id>.p8 file, its key ID, and the issuer ID shown above the
# list of keys.
set -euo pipefail

dmg=${1:?"usage: $0 <dmg>"}
: "${APPLE_API_KEY:?is not set}"
: "${APPLE_API_KEY_ID:?is not set}"
: "${APPLE_API_ISSUER_ID:?is not set}"

dir=$(mktemp -d)
trap 'rm -rf "$dir"' EXIT
key=$dir/AuthKey_$APPLE_API_KEY_ID.p8
printf '%s\n' "$APPLE_API_KEY" > "$key"
auth=(--key "$key" --key-id "$APPLE_API_KEY_ID" --issuer "$APPLE_API_ISSUER_ID")

result=$(xcrun notarytool submit "$dmg" "${auth[@]}" --wait --timeout 30m \
  --output-format json)
echo "$result"
id=$(plutil -extract id raw - <<< "$result")
status=$(plutil -extract status raw - <<< "$result")
if [[ $status != Accepted ]]; then
  echo "notarization of $dmg ended $status; Apple's log:" >&2
  xcrun notarytool log "$id" "${auth[@]}" >&2 || true
  exit 1
fi

xcrun stapler staple "$dmg"
xcrun stapler validate "$dmg"
spctl --assess --type open --context context:primary-signature --verbose=2 "$dmg"
