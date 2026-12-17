"""Verify the merged Quest manifest and APK boundaries of the test scene."""

import re
import subprocess
import sys
import xml.etree.ElementTree as ET
from pathlib import Path
from tempfile import TemporaryDirectory
from zipfile import ZipFile

sys.dont_write_bytecode = True
sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "bindings/godot/android"))
from verify_exports import REQUIRED_EXPORTS, verify_exports


def require(condition, message):
    if not condition:
        raise SystemExit(message)


def main():
    if len(sys.argv) != 3:
        raise SystemExit("Usage: verify-apk.py APK APKANALYZER")
    apk = Path(sys.argv[1]).resolve(strict=True)
    manifest = subprocess.check_output([sys.argv[2], "manifest", "print", str(apk)])
    root = ET.fromstring(manifest)
    android = "{http://schemas.android.com/apk/res/android}"
    sdk = root.find("uses-sdk")
    require(sdk is not None, "Merged manifest has no SDK constraints")
    require(sdk.get(android + "minSdkVersion") == "32", "Unexpected minimum SDK")
    require(sdk.get(android + "targetSdkVersion") == "34", "Unexpected target SDK")

    permissions = {
        entry.get(android + "name"): entry for entry in root.findall("uses-permission")
    }
    scan = permissions.get("android.permission.BLUETOOTH_SCAN")
    require(scan is not None, "Missing BLUETOOTH_SCAN")
    # ApkAnalyzer renders binary flag values as hexadecimal.
    require(
        scan.get(android + "usesPermissionFlags") in {"neverForLocation", "0x10000", "0x00010000"},
        "BLUETOOTH_SCAN missing neverForLocation",
    )
    require("android.permission.BLUETOOTH_CONNECT" in permissions, "Missing BLUETOOTH_CONNECT")
    require(
        all(
            name not in permissions
            for name in (
                "android.permission.ACCESS_FINE_LOCATION",
                "android.permission.ACCESS_COARSE_LOCATION",
                "android.permission.BLUETOOTH_ADVERTISE",
                "android.permission.REQUEST_OBSERVE_COMPANION_DEVICE_PRESENCE",
                "com.oculus.permission.EYE_TRACKING",
            )
        ),
        "Unexpected BLE permission in foreground qualification APK",
    )
    feature = next(
        (
            entry
            for entry in root.findall("uses-feature")
            if entry.get(android + "name") == "android.hardware.bluetooth_le"
        ),
        None,
    )
    require(feature is not None and feature.get(android + "required") == "false", "BLE must be optional")
    metadata = {
        entry.get(android + "name"): entry.get(android + "value")
        for entry in root.findall("application/meta-data")
    }
    require(
        set(metadata.get("com.oculus.supportedDevices", "").split("|")) == {"quest3", "quest3s"},
        "Unexpected Meta Quest device list",
    )
    categories = {
        entry.get(android + "name")
        for entry in root.findall("./application/activity/intent-filter/category")
    }
    require("com.oculus.intent.category.VR" in categories, "Missing OpenXR launch category")
    require(
        metadata.get("org.godotengine.plugin.v2.UbmAndroidHost") == "com.ubm.godot.UbmAndroidHost",
        "Godot Android plugin registration is missing",
    )
    with ZipFile(apk) as archive:
        names = archive.namelist()
        natives = [name for name in names if name.startswith("lib/") and name.endswith(".so")]
        require(natives and all(name.startswith("lib/arm64-v8a/") for name in natives), "APK is not ARM64-only")
        with TemporaryDirectory() as directory:
            for soname in REQUIRED_EXPORTS:
                entry = f"lib/arm64-v8a/{soname}"
                require(natives.count(entry) == 1, f"Expected one {soname}")
                verify_exports(Path(archive.extract(entry, directory)))
        require(
            not any(re.search(r"reactnative|hermes|libjsi|unified_ble_native_protocol", name) for name in natives),
            "React Native code entered the Quest APK",
        )
        require("assets/addons/ubm_quest/plugin.gdextension" in names, "Missing packaged GDExtension config")
    dex = subprocess.check_output(
        [sys.argv[2], "dex", "packages", "--defined-only", str(apk)], text=True
    )
    for method in (
        "com.ubm.godot.UbmAndroidHost boolean nativeAttach(android.content.Context)",
        "com.ubm.godot.UbmAndroidHost void nativeDetach()",
        "com.ubm.core.AndroidBleSession void nativeWake(long)",
        "com.ubm.core.AndroidBleSession void nativeReply(long,long,java.lang.String,boolean)",
    ):
        require(method in dex, f"Expected JNI method was removed or renamed: {method}")
    require("com.facebook.react" not in dex, "React Native classes entered the Quest APK")
    print(f"Quest export verified: {apk}")


if __name__ == "__main__":
    main()
