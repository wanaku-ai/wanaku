#!/usr/bin/env bash
set -euo pipefail

if [[ -z ${ORT_LIB_LOCATION:-} ]]; then
    exit 0
fi

archive=$1
install -m 0755 "$ORT_LIB_LOCATION"/libonnxruntime.*.dylib "$archive/"
cp "$ORT_LIB_LOCATION/../LICENSE" "$archive/ONNX-Runtime-LICENSE"
cp "$ORT_LIB_LOCATION/../ThirdPartyNotices.txt" "$archive/ONNX-Runtime-ThirdPartyNotices.txt"
unset ORT_DYLIB_PATH DYLD_LIBRARY_PATH DYLD_FALLBACK_LIBRARY_PATH
"$archive/wanaku-server" --version
