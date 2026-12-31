#!/bin/bash
# 把 verve-browser 打包成 macOS 应用。
#
#   ci/macos/bundle-browser.sh <verve-browser 可执行文件> <输出目录>
#
# 应用包可以直接双击打开，有自己的图标，能设为默认浏览器，也能附上公证凭证。裸可执行文件都做不到。
# 只有临时签名时，macOS 会拦截从网上下载的副本，用户需要在“隐私与安全性”里选择仍要打开。
#
# 可选的环境变量：
#   VERSION             版本号，默认运行可执行文件的 --version 读取
#   BUNDLE_ID           应用标识，默认 io.github.quorafind.verve-browser
#   CODESIGN_IDENTITY   签名身份，默认 “-”，即临时签名
#   NOTARY_PROFILE      notarytool 的钥匙串配置名，设置后提交公证并附上凭证
set -euo pipefail

if [ $# -ne 2 ]; then
  sed -n '2,13p' "$0" | sed 's/^# \{0,1\}//' >&2
  exit 2
fi
binary=$1
out=$2
root=$(cd "$(dirname "$0")/../.." && pwd)
identity=${CODESIGN_IDENTITY:--}
profile=${NOTARY_PROFILE:-}
bundle_id=${BUNDLE_ID:-io.github.quorafind.verve-browser}
version=${VERSION:-$("$binary" --version | awk '{ print $2 }')}
if [[ ! "$version" =~ ^[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.-]+)?$ ]]; then
  echo "bundle-browser: invalid version '$version'" >&2
  exit 1
fi
if [[ ! "$bundle_id" =~ ^[A-Za-z0-9.-]+$ ]]; then
  echo "bundle-browser: invalid bundle identifier '$bundle_id'" >&2
  exit 1
fi
if [ -n "$profile" ] && [ "$identity" = "-" ]; then
  echo "bundle-browser: notarization needs CODESIGN_IDENTITY" >&2
  exit 1
fi
# 最低系统版本以可执行文件实际链接的为准。
minimum=$(xcrun vtool -show-build "$binary" | awk '$1 == "minos" || $1 == "version" { print $2; exit }')
if [ -z "$minimum" ]; then
  echo "bundle-browser: cannot read the minimum macOS version of $binary" >&2
  exit 1
fi

app="$out/Verve Browser.app"
if [ -e "$app" ]; then
  echo "bundle-browser: $app already exists" >&2
  exit 1
fi
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
cp "$binary" "$app/Contents/MacOS/verve-browser"
cp "$root/assets/verve-icons/verve.icns" "$app/Contents/Resources/verve.icns"
cat > "$app/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleDevelopmentRegion</key>
    <string>en</string>
    <key>CFBundleDisplayName</key>
    <string>Verve Browser</string>
    <key>CFBundleExecutable</key>
    <string>verve-browser</string>
    <key>CFBundleIconFile</key>
    <string>verve</string>
    <key>CFBundleIdentifier</key>
    <string>$bundle_id</string>
    <key>CFBundleInfoDictionaryVersion</key>
    <string>6.0</string>
    <key>CFBundleName</key>
    <string>Verve Browser</string>
    <key>CFBundlePackageType</key>
    <string>APPL</string>
    <key>CFBundleShortVersionString</key>
    <string>$version</string>
    <key>CFBundleURLTypes</key>
    <array>
        <dict>
            <key>CFBundleTypeRole</key>
            <string>Viewer</string>
            <key>CFBundleURLName</key>
            <string>Web address</string>
            <key>CFBundleURLSchemes</key>
            <array>
                <string>http</string>
                <string>https</string>
            </array>
        </dict>
    </array>
    <key>CFBundleVersion</key>
    <string>${version%%-*}</string>
    <key>LSApplicationCategoryType</key>
    <string>public.app-category.productivity</string>
    <key>LSMinimumSystemVersion</key>
    <string>$minimum</string>
    <key>NSHighResolutionCapable</key>
    <true/>
    <key>NSSupportsAutomaticGraphicsSwitching</key>
    <true/>
</dict>
</plist>
PLIST
plutil -lint "$app/Contents/Info.plist"

sign=(codesign --force --options runtime --entitlements "$root/ci/macos/allow-jit.entitlements" --sign "$identity")
# 公证要求可信时间戳，临时签名无法取得。
[ "$identity" = "-" ] || sign+=(--timestamp)
"${sign[@]}" "$app"
codesign --verify --strict --deep --verbose=2 "$app"

if [ -n "$profile" ]; then
  work=$(mktemp -d)
  trap 'rm -rf "$work"' EXIT
  ditto -c -k --keepParent "$app" "$work/browser.zip"
  xcrun notarytool submit "$work/browser.zip" --keychain-profile "$profile" --wait
  xcrun stapler staple "$app"
  spctl --assess --type execute --verbose=2 "$app"
fi
echo "$app"
