#!/bin/bash
# 仅在独立的 macOS 发布作业中运行。此步骤不执行被签名程序。
set -euo pipefail
umask 077
app=${1:?missing application bundle}
for key in BUILD_CERTIFICATE_BASE64 P12_PASSWORD APPLE_ID APPLE_TEAM_ID APPLE_APP_SPECIFIC_PASSWORD; do
  if [ -z "${!key:-}" ]; then
    echo "::error::Missing required signing secret $key" >&2
    exit 1
  fi
done
if [[ ! "$APPLE_TEAM_ID" =~ ^[A-Z0-9]{10}$ ]]; then
  echo "::error::APPLE_TEAM_ID must contain 10 uppercase letters or digits" >&2
  exit 1
fi

work=$(mktemp -d)
keychain="$work/verve.keychain-db"
cleanup() {
  security delete-keychain "$keychain" >/dev/null 2>&1 || true
  rm -rf "$work"
}
trap cleanup EXIT
pass=$(openssl rand -hex 32)
security create-keychain -p "$pass" "$keychain"
security set-keychain-settings -lut 7200 "$keychain"
security unlock-keychain -p "$pass" "$keychain"
printf '%s' "$BUILD_CERTIFICATE_BASE64" | base64 -D > "$work/cert.p12"
if ! security import "$work/cert.p12" -k "$keychain" -P "$P12_PASSWORD" \
    -f pkcs12 -T /usr/bin/codesign -T /usr/bin/security >/dev/null; then
  echo "::error::Check the P12 file and its export password" >&2
  exit 1
fi
rm -f "$work/cert.p12"
unset BUILD_CERTIFICATE_BASE64 P12_PASSWORD
security set-key-partition-list -S apple-tool:,apple:,codesign: -k "$pass" "$keychain" >/dev/null
unset pass
# 只选本次导入且匹配团队的有效 Developer ID Application 身份，拒绝歧义。
identity=$(security find-identity -v -p codesigning "$keychain" |
  awk -v team="$APPLE_TEAM_ID" 'index($0, "\"Developer ID Application: ") && index($0, " (" team ")\"") { print $2 }')
if [[ ! "$identity" =~ ^[0-9A-Fa-f]{40}$ ]]; then
  echo "::error::Expected exactly one valid Developer ID Application identity with private key for APPLE_TEAM_ID" >&2
  exit 1
fi
export SIGNING_KEYCHAIN="$keychain" CODESIGN_IDENTITY="$identity" NOTARY_PROFILE=verve-notary
xcrun notarytool store-credentials "$NOTARY_PROFILE" --keychain "$keychain" \
  --apple-id "$APPLE_ID" --team-id "$APPLE_TEAM_ID" --password "$APPLE_APP_SPECIFIC_PASSWORD" >/dev/null
unset APPLE_ID APPLE_APP_SPECIFIC_PASSWORD
umask 022
bash "$(dirname "$0")/sign-app.sh" "$app"
details=$(codesign --display --verbose=4 "$app" 2>&1)
grep -q '^Authority=Developer ID Application:' <<< "$details"
grep -qx "TeamIdentifier=$APPLE_TEAM_ID" <<< "$details"
grep -q '^Timestamp=' <<< "$details"
grep -q 'flags=.*runtime' <<< "$details"
