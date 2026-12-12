#!/usr/bin/env bash
set -euo pipefail

cd "$(dirname "$0")/.."

# Simulate platform detection at the installer entry point without downloading.
uname() {
    case "$1" in
        -s) printf '%s\n' "$TEST_OS" ;;
        -m) printf '%s\n' "$TEST_ARCH" ;;
    esac
}

curl() {
    printf '%s\n' 'Release lookup attempted' >&2
    return 1
}

export -f uname curl

check_platform() {
    local output
    if output="$(TEST_OS="$1" TEST_ARCH="$2" bash get-wanaku.sh 2>&1)"; then
        printf 'Unexpected installer success for %s/%s\n' "$1" "$2" >&2
        return 1
    fi
    case "$output" in
        *"$3"*) ;;
        *) printf 'Unexpected output for %s/%s:\n%s\n' "$1" "$2" "$output" >&2; return 1 ;;
    esac
    if [[ "$output" == *'Release lookup attempted'* && "$3" == 'Wanaku does not provide'* ]]; then
        printf 'Unexpected release lookup for %s/%s\n' "$1" "$2" >&2
        return 1
    fi
}

check_platform Darwin x86_64 'Wanaku does not provide a release for Darwin/x86_64'
check_platform Darwin amd64 'Wanaku does not provide a release for Darwin/amd64'
check_platform Darwin arm64 'for macos-aarch64...'
check_platform Linux x86_64 'for linux-x86_64...'
check_platform Linux aarch64 'for linux-aarch64...'
