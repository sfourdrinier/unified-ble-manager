#!/bin/sh
set -eu

project_dir=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd)
download_dir=$(mktemp -d)
trap 'rm -rf "$download_dir"' EXIT HUP INT TERM
release=5.2.1-stable
archive="$download_dir/godotopenxrvendorsaddon.zip"

curl --fail --silent --show-error --location \
    "https://github.com/GodotVR/godot_openxr_vendors/releases/download/$release/godotopenxrvendorsaddon.zip" \
    --output "$archive"
printf '%s  %s\n' feeac18cae3274b007607ddd032bdf4aaf3f1f60cba13619b7d7e02019dee2f8 "$archive" | shasum -a 256 -c
unzip -q "$archive" -d "$download_dir"

vendor_dir="$download_dir/asset/addons/godotopenxrvendors"
test -d "$vendor_dir"
destination="$project_dir/addons/godotopenxrvendors"
if [ -e "$destination" ]; then
    echo "OpenXR Vendors already exists at $destination. Move it aside to install $release." >&2
    exit 1
fi
cp -R "$vendor_dir" "$destination"
