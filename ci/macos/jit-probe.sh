#!/bin/sh
# Signs the JIT probe the ways an embedder might ship it and checks each one:
#
#   unsigned (the linker's ad-hoc signature)  -> the JIT compiles
#   hardened runtime + allow-jit               -> the JIT compiles (MAP_JIT pages)
#   hardened runtime, no entitlement           -> the same result, compiled or not
#
# The last is reported, not enforced: macOS applies the hardened runtime's memory rules to
# Developer ID signatures, not to the ad-hoc one CI can make, so here it still compiles.
#
# Usage: ci/macos/jit-probe.sh <path to jit_probe>
set -eu

probe=$1
here=$(dirname "$0")
expected="result=-1297967296"
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

# JIT v2 T1/T2 codegen targets x86_64 and arm64; other architectures fall back cleanly to T0.
arch=$(lipo -archs "$probe" 2>/dev/null || uname -m)
case "$arch" in
    x86_64|arm64)
        want_jit=compiles
        ;;
    *)
        want_jit=either
        echo "note: $probe is $arch (T0 interpreter fallback)"
        ;;
esac

check() {
    label=$1 want=$2 bin=$3
    out=$("$bin")
    echo "$label: $out"
    case $out in
        *"$expected"*) ;;
        *) echo "::error::$label: wrong result"; exit 1 ;;
    esac
    compiled=$(printf '%s\n' "$out" | sed -n 's/.*compiled=\([0-9]*\).*/\1/p')
    if [ "$want" = compiles ] && [ "$compiled" -eq 0 ]; then
        echo "::error::$label: the JIT compiled nothing"
        exit 1
    fi
}

check "unsigned" "$want_jit" "$probe"

cp "$probe" "$work/allow-jit"
codesign --force --sign - --options runtime --entitlements "$here/allow-jit.entitlements" "$work/allow-jit"
check "hardened, allow-jit" "$want_jit" "$work/allow-jit"

cp "$probe" "$work/no-entitlement"
codesign --force --sign - --options runtime "$work/no-entitlement"
check "hardened, no entitlement" either "$work/no-entitlement"
