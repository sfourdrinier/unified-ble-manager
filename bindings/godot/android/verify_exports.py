"""Check the defined dynamic exports used by the Quest Godot add-on."""

import os
import shutil
import subprocess
import sys
from pathlib import Path


REQUIRED_EXPORTS = {
    "libubm_godot.so": {
        "gdext_rust_init",
        "Java_com_ubm_godot_UbmAndroidHost_nativeAttach",
        "Java_com_ubm_godot_UbmAndroidHost_nativeDetach",
        "Java_com_ubm_core_AndroidBleSession_nativeReply",
        "Java_com_ubm_core_AndroidBleSession_nativeWake",
    },
    "libubm5_jni_echo.so": {
        "Java_com_ubm_core_MobileCoreBridge_nativeOpenConsumerSessionForBinding",
        "Java_com_ubm_core_MobileCoreBridge_nativeInvokeForBinding",
        "Java_com_ubm_core_MobileCoreBridge_nativeDrainForBinding",
    },
}


def find_readelf():
    for name in ("llvm-readelf", "readelf"):
        candidate = shutil.which(name)
        if candidate:
            return candidate

    ndks = []
    if ndk := os.environ.get("ANDROID_NDK_HOME"):
        ndks.append(Path(ndk))
    if sdk := os.environ.get("ANDROID_HOME") or os.environ.get("ANDROID_SDK_ROOT"):
        ndks.extend(sorted((Path(sdk) / "ndk").glob("*"), reverse=True))
    for ndk in ndks:
        for binary in ndk.glob("toolchains/llvm/prebuilt/*/bin/llvm-readelf*"):
            if binary.name in {"llvm-readelf", "llvm-readelf.exe"} and os.access(binary, os.X_OK):
                return str(binary)
    raise SystemExit("Install Android NDK llvm-readelf and set ANDROID_HOME or put readelf on PATH")


def verify_exports(library):
    if library.name not in REQUIRED_EXPORTS:
        raise SystemExit(f"Unexpected Quest library: {library.name}")
    symbols = subprocess.check_output(
        [find_readelf(), "--wide", "--dyn-syms", str(library)],
        env={**os.environ, "LC_ALL": "C"},
        text=True,
    )
    exported = set()
    for line in symbols.splitlines():
        columns = line.split()
        if len(columns) < 8:
            continue
        _, _, _, kind, binding, visibility, section, name = columns[:8]
        if (
            kind == "FUNC"
            and binding in {"GLOBAL", "WEAK"}
            and visibility in {"DEFAULT", "PROTECTED"}
            and section != "UND"
        ):
            exported.add(name)
    missing = REQUIRED_EXPORTS[library.name] - exported
    if missing:
        raise SystemExit(f"{library.name} missing dynamic exports: {', '.join(sorted(missing))}")


if __name__ == "__main__":
    if len(sys.argv) != 2:
        raise SystemExit("Usage: verify_exports.py LIBRARY")
    verify_exports(Path(sys.argv[1]).absolute())
