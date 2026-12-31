#!/bin/bash
# 重签操作只接收受信发布标签对应的两个固定文件名，不接受 URL 或本地路径。
set -euo pipefail
mode=${1:?expected prepare or verify}
tag=${TAG:?missing release tag}
case "${ARCH:?missing architecture}" in
  x64) cpu=x86_64 ;;
  arm64) cpu=arm64 ;;
  *) exit 1 ;;
esac

if [[ "$tag" =~ ^browser-v[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.-]+)?$ ]]; then
  name="verve-$tag-darwin-$ARCH.tar.gz"
  artifact="browser-darwin-$ARCH"
  bundle="Verve Browser.app"
  exe=verve-browser
  version=${tag#browser-v}
  identifier=io.github.quorafind.verve-browser
elif [[ "$tag" =~ ^electron-v39\.2\.0-verve\.[1-9][0-9]*$ ]]; then
  name="$tag-darwin-$ARCH.zip"
  artifact="zip-darwin-$ARCH"
  bundle=Electron.app
  exe=Electron
  version=39.2.0
  identifier=com.github.Electron
else
  echo "::error::Unsupported release tag" >&2
  exit 1
fi

unpack() {
  local archive=$1 dest=$2
  mkdir "$dest"
  case "$archive" in
    *.tar.gz) tar -xzf "$archive" -C "$dest" ;;
    *.zip) ditto -x -k "$archive" "$dest" ;;
  esac
  local contents="$dest/$bundle/Contents"
  test "$(plutil -extract CFBundleIdentifier raw -o - "$contents/Info.plist")" = "$identifier"
  test "$(plutil -extract CFBundleShortVersionString raw -o - "$contents/Info.plist")" = "$version"
  test "$(plutil -extract CFBundleExecutable raw -o - "$contents/Info.plist")" = "$exe"
  test "$(lipo -archs "$contents/MacOS/$exe")" = "$cpu"
  # 构建与正式包都不需要符号链接。
  test -z "$(find "$dest" -type l -print)"
}

if [ "$mode" = prepare ]; then
  case "$GITHUB_EVENT_NAME" in
    workflow_dispatch)
      test "$GITHUB_REF" = refs/heads/main
      [[ "$CHECKSUM_SHA256" =~ ^[a-f0-9]{64}$ ]]
      gh release download "$tag" --repo "$GITHUB_REPOSITORY" --dir incoming \
        --pattern SHASUMS256.txt --pattern "$name"
      # 先比对已经独立验过的原始清单，再只核对当前架构，禁止将清单当路径列表执行。
      sums=incoming/SHASUMS256.txt
      test "$(shasum -a 256 "$sums" | awk '{print $1}')" = "$CHECKSUM_SHA256"
      expected=$(awk -v file="$name" '$2 == "*" file || $2 == file { print $1 }' "$sums")
      test "$(shasum -a 256 "incoming/$name" | awk '{print $1}')" = "$expected"
      ;;
    push) test "$GITHUB_REF" = "refs/tags/$tag" ;;
    *) exit 1 ;;
  esac
  unpack "incoming/$name" stage
  {
    echo "app=stage/$bundle"
    echo "artifact=$artifact"
    echo "archive=out/$name"
  } >> "$GITHUB_OUTPUT"
  exit 0
fi

test "$mode" = verify
mkdir out
case "$name" in
  *.tar.gz) tar -czf "out/$name" -C stage . ;;
  *.zip) ditto -c -k --sequesterRsrc stage "out/$name" ;;
esac

# 只验最终交付的压缩包，确保重新打包不会丢掉签名或公证票据。
unpack "out/$name" check
app="check/$bundle"
binary="$app/Contents/MacOS/$exe"
codesign --verify --strict --deep "$app"
xcrun stapler validate "$app"
spctl --assess --type execute "$app"
codesign --display --entitlements :- "$app" 2>/dev/null > entitlements.plist
test "$(/usr/libexec/PlistBuddy -c 'Print :com.apple.security.cs.allow-jit' entitlements.plist)" = true
if [ "$exe" = Electron ]; then
  test "$("$binary" --version)" = "v$version"
  "$binary" --headless tests/electron/apps/hello
  "$binary" --headless tests/electron/apps/renderer-process/main.js
  code=0
  VERVE_NO_SYSTEM_DIALOGS=1 "$binary" tests/electron/apps/window-smoke/main.js || code=$?
  test "$code" = 7
else
  test "$("$binary" --version)" = "verve-browser $version"
  "$binary" --check verve://start --timeout 15
  "$binary" --jitless --check verve://start --timeout 15
fi
shasum -a 256 "out/$name" | tee -a "$GITHUB_STEP_SUMMARY"
