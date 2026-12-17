#!/bin/sh
set -eu

if [ "$#" -ne 3 ]; then
    echo "Usage: sh $0 debug|release /path/to/libubm_godot.so /path/to/project/addons/ubm_quest" >&2
    exit 2
fi

mode=$1
case $mode in
    debug) variant=Debug ;;
    release) variant=Release ;;
    *) echo "Expected debug or release, got $mode" >&2; exit 2 ;;
esac

script_dir=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd)
repo_dir=$(CDPATH='' cd -- "$script_dir/../../.." && pwd)
rust_library=$(CDPATH='' cd -- "$(dirname -- "$2")" && pwd)/$(basename -- "$2")
destination=$3

test -f "$rust_library"
python3 "$script_dir/verify_exports.py" "$rust_library"

"$repo_dir/example/android/gradlew" -p "$script_dir" --console=plain \
    ":assemble$variant" ":ubm-android-runtime:assemble$variant" \
    "-PubmGodotSo$variant=$rust_library"

bin_dir="$destination/bin/$mode"
mkdir -p "$bin_dir"
cp "$script_dir/addon/plugin.cfg" "$script_dir/addon/export_plugin.gd" "$destination/"
cp "$repo_dir/assets/brand/ubm-mark-512.png" "$destination/"
cp "$script_dir/build/outputs/aar/ubm-godot-android-$mode.aar" "$bin_dir/ubm-godot-android.aar"
cp "$repo_dir/android/build/native-runtime/outputs/aar/ubm-android-runtime-$mode.aar" "$bin_dir/ubm-android-runtime.aar"
(
    cd "$bin_dir"
    shasum -a 256 ubm-godot-android.aar ubm-android-runtime.aar > SHA256SUMS
)
cp "$repo_dir/LICENSE-UBM-SOURCE-AVAILABLE-1.0.md" "$repo_dir/NOTICE" "$repo_dir/THIRD_PARTY_LICENSES.json" "$destination/"
