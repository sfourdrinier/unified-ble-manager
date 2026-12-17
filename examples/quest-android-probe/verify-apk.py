"""Check the standalone Quest probe's packaged Android boundary."""

import argparse
import hashlib
import os
from pathlib import Path
import subprocess
import xml.etree.ElementTree as ET
from zipfile import ZipFile

ANDROID = "{http://schemas.android.com/apk/res/android}"
PACKAGE = "com.sfourdrinier.ubm.questprobe"


def require(condition, message):
    if not condition:
        raise SystemExit(message)


def verify(apk, analyzer, zipalign):
    with ZipFile(apk) as entries:
        libs = [name for name in entries.namelist() if name.startswith("lib/") and name.endswith(".so")]
    require(libs == ["lib/arm64-v8a/libubm5_jni_echo.so"], f"{apk}: unexpected native files: {libs}")
    subprocess.run([zipalign, "-c", "-P", "16", "4", apk], check=True)

    manifest = ET.fromstring(subprocess.check_output([analyzer, "manifest", "print", apk]))
    require(manifest.get("package") == PACKAGE, f"{apk}: wrong app ID")
    api = manifest.find("uses-sdk")
    require(api is not None and api.get(ANDROID + "minSdkVersion") == "32", f"{apk}: expected minSdk 32")
    require(api.get(ANDROID + "targetSdkVersion") == "34", f"{apk}: expected targetSdk 34")
    permissions = {
        node.get(ANDROID + "name"): node for node in manifest.findall("uses-permission")
        if node.get(ANDROID + "name", "").startswith("android.permission.")
    }
    scan = "android.permission.BLUETOOTH_SCAN"
    require(
        permissions.keys() == {scan, "android.permission.BLUETOOTH_CONNECT"},
        f"{apk}: unexpected Android permissions: {list(permissions)}",
    )
    require(
        permissions[scan].get(ANDROID + "usesPermissionFlags") in {"0x10000", "neverForLocation"},
        f"{apk}: expected neverForLocation on BLUETOOTH_SCAN",
    )
    require(
        any(feature.get(ANDROID + "name") == "android.hardware.bluetooth_le"
            and feature.get(ANDROID + "required") == "false" for feature in manifest.findall("uses-feature")),
        f"{apk}: expected optional BLE feature",
    )
    require(
        any(entry.get(ANDROID + "name") == "com.oculus.supportedDevices"
            and entry.get(ANDROID + "value") == "quest3|quest3s" for entry in manifest.findall("application/meta-data")),
        f"{apk}: expected Quest 3 and 3S device metadata",
    )
    require(not manifest.findall("application/service"), f"{apk}: unexpected services")

    classes = subprocess.check_output([analyzer, "dex", "packages", "--defined-only", apk], text=True)
    forbidden = ("com.facebook.react", "com.facebook.hermes", "expo.modules", "UnifiedBleProtocolJsiBinding",
                 "ReactCompanionChooser", "UbmHeadlessContinuationService")
    require(not any(name in classes for name in forbidden), f"{apk}: found React or Expo host code")
    bridge = "com.ubm.core.MobileCoreBridge"
    require(bridge in classes, f"{apk}: UBM JNI bridge is missing")
    code = subprocess.check_output([analyzer, "dex", "code", "--class", bridge, apk], text=True)
    for method in ("nativeOpenConsumerSessionForBinding", "nativeInvokeForBinding", "nativeDrainForBinding"):
        require(f"native {method}(" in code, f"{apk}: missing JNI declaration {method}")

    digest = hashlib.sha256(apk.read_bytes()).hexdigest()
    print(f"{apk}: verified Quest probe packaging, SHA-256 {digest}")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("apks", type=Path, nargs="+")
    parser.add_argument("--sdk", type=Path, default=os.getenv("ANDROID_HOME") or os.getenv("ANDROID_SDK_ROOT"))
    parser.add_argument("--build-tools", default="36.0.0")
    arguments = parser.parse_args()
    if arguments.sdk is None:
        parser.error("set ANDROID_HOME or pass --sdk")
    for artifact in arguments.apks:
        verify(
            artifact,
            arguments.sdk / "cmdline-tools/latest/bin/apkanalyzer",
            arguments.sdk / "build-tools" / arguments.build_tools / "zipalign",
        )
