#!/usr/bin/env bash
# Import the Developer ID Application certificate into a temporary keychain
# on a CI macOS runner, and export its identity as MACOS_SIGN_IDENTITY for
# the later steps (build-binary.sh and package.sh sign with it):
#
#   MACOS_CERTIFICATE_P12_BASE64=... MACOS_CERTIFICATE_PASSWORD=... \
#     scripts/macos-import-certificate.sh
#
# MACOS_CERTIFICATE_P12_BASE64 is the certificate and its private key,
# exported from Keychain Access as a .p12 and base64-encoded
# (base64 -i cert.p12 | pbcopy). Needs RUNNER_TEMP and GITHUB_ENV.
set -euo pipefail

: "${MACOS_CERTIFICATE_P12_BASE64:?is not set}"
: "${MACOS_CERTIFICATE_PASSWORD:?is not set}"
: "${RUNNER_TEMP:?is not set (run this in CI)}"
: "${GITHUB_ENV:?is not set (run this in CI)}"

keychain=$RUNNER_TEMP/signing.keychain-db
p12=$RUNNER_TEMP/certificate.p12
password=$(uuidgen)
trap 'rm -f "$p12"' EXIT

base64 --decode > "$p12" <<< "$MACOS_CERTIFICATE_P12_BASE64"
security create-keychain -p "$password" "$keychain"
security set-keychain-settings -lut 21600 "$keychain"
security unlock-keychain -p "$password" "$keychain"
security import "$p12" -k "$keychain" -P "$MACOS_CERTIFICATE_PASSWORD" \
  -T /usr/bin/codesign
# Let codesign use the key without a prompt.
security set-key-partition-list -S apple-tool:,apple: -s -k "$password" "$keychain" \
  > /dev/null
# Search the new keychain as well as the existing ones.
existing=()
while IFS= read -r line; do
  line=${line//\"/}
  existing+=("${line//[[:space:]]/}")
done < <(security list-keychains -d user)
security list-keychains -d user -s "$keychain" "${existing[@]}"

identity=$(security find-identity -v -p codesigning "$keychain" |
  awk -F'"' '/Developer ID Application/ {print $2; exit}')
if [[ -z $identity ]]; then
  echo "the certificate is not a valid Developer ID Application identity" >&2
  exit 1
fi
echo "Signing as $identity"
echo "MACOS_SIGN_IDENTITY=$identity" >> "$GITHUB_ENV"
