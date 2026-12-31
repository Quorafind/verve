#!/bin/bash
# 先签嵌套应用。普通构建用临时签名，发布作业另外提供身份和公证配置。
set -euo pipefail
app=${1:?missing application bundle}
identity=${CODESIGN_IDENTITY:--}
profile=${NOTARY_PROFILE:-}
root=$(cd "$(dirname "$0")/../.." && pwd)
sign=(codesign --force --options runtime --sign "$identity")
if [ "$identity" != "-" ]; then
  sign+=(--timestamp)
elif [ -n "$profile" ]; then
  echo "Developer ID signing is required for notarization" >&2
  exit 1
fi
if [ -n "${SIGNING_KEYCHAIN:-}" ]; then
  sign+=(--keychain "$SIGNING_KEYCHAIN")
fi

if [ "${app##*/}" = "Electron.app" ]; then
  for suffix in "" " (GPU)" " (Plugin)" " (Renderer)"; do
    "${sign[@]}" "$app/Contents/Frameworks/Electron Helper$suffix.app"
  done
fi
"${sign[@]}" --entitlements "$root/ci/macos/allow-jit.entitlements" "$app"
codesign --verify --deep --strict "$app"
if [ -z "$profile" ]; then
  exit 0
fi

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
auth=(--keychain-profile "$profile")
if [ -n "${SIGNING_KEYCHAIN:-}" ]; then
  auth+=(--keychain "$SIGNING_KEYCHAIN")
fi

# 单独记录提交编号，即使等待超时也能到 Apple 侧查询，不重复提交。
ditto -c -k --sequesterRsrc --keepParent "$app" "$work/app.zip"
xcrun notarytool submit "$work/app.zip" "${auth[@]}" --output-format json > "$work/submission.json"
id=$(plutil -extract id raw -o - "$work/submission.json")
echo "Notarization submission $id"
xcrun notarytool wait "$id" "${auth[@]}" --output-format json > "$work/result.json"
status=$(plutil -extract status raw -o - "$work/result.json")
if [ "$status" != "Accepted" ]; then
  echo "Notarization $id ended with $status" >&2
  xcrun notarytool log "$id" "${auth[@]}" "$work/log.json"
  plutil -extract issues json -o - "$work/log.json" >&2
  exit 1
fi
echo "Notarization $id accepted"
xcrun stapler staple "$app"
xcrun stapler validate "$app"
spctl --assess --type execute "$app"
