#!/bin/bash
# 不接触真实证书或 Apple 服务，只检查签名顺序、失败分支和发布入口。
set -euo pipefail
cd "$(dirname "$0")/../.."
unset CODESIGN_IDENTITY NOTARY_PROFILE SIGNING_KEYCHAIN BUILD_CERTIFICATE_BASE64
log=$(mktemp)
export log
trap 'rm -f "$log"' EXIT

codesign() { echo "codesign $*" >> "$log"; }
ditto() { echo ditto >> "$log"; }
xcrun() { echo "$1 $2" >> "$log"; }
spctl() { echo spctl >> "$log"; }
plutil() {
  case "$2" in
    id) echo mock-id ;;
    status) echo "$TEST_STATUS" ;;
    issues) echo "mock rejection" ;;
  esac
}
export -f codesign ditto xcrun spctl plutil
reject() {
  if "$@" > /dev/null 2>&1; then
    echo "Unexpected success for $*" >&2
    exit 1
  fi
}

reject bash ci/macos/sign-release.sh Foo.app
reject env NOTARY_PROFILE=test bash ci/macos/sign-app.sh Foo.app
reject env ARCH=x64 TAG=invalid bash ci/macos/release-archive.sh prepare
reject env ARCH=x64 TAG=browser-v0.2.3 GITHUB_EVENT_NAME=push GITHUB_REF=refs/heads/main \
  bash ci/macos/release-archive.sh prepare
reject env ARCH=x64 TAG=browser-v0.2.3 GITHUB_EVENT_NAME=workflow_dispatch GITHUB_REF=refs/heads/dev \
  bash ci/macos/release-archive.sh prepare
bash ci/macos/sign-app.sh 'Verve Browser.app'
grep -q -- '--sign - --entitlements' "$log"
! grep -Eq 'timestamp|notarytool' "$log" || exit 1

export NOTARY_PROFILE=test CODESIGN_IDENTITY=mock TEST_STATUS=Invalid
reject bash ci/macos/sign-app.sh Electron.app
grep -q '^notarytool log$' "$log"
! grep -q 'stapler' "$log" || exit 1
: > "$log"
export TEST_STATUS=Accepted
bash ci/macos/sign-app.sh Electron.app
test "$(grep -c -- '--timestamp' "$log")" = 5
test "$(head -n 4 "$log" | grep -c 'Frameworks/Electron Helper')" = 4
sed -n '5p' "$log" | grep -q -- 'allow-jit.entitlements Electron.app$'
test "$(tail -n 3 "$log")" = "$(printf '%s\n' 'stapler staple' 'stapler validate' spctl)"
echo "Signing checks passed"
