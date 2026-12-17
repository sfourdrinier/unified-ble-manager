package com.ubm.godot;

import android.Manifest;
import android.app.Activity;
import android.content.Context;
import android.content.Intent;
import android.content.pm.PackageManager;
import android.util.Log;
import android.view.View;
import com.sfourdrinier.unifiedblemanager.rustcore.AndroidCompanionHost;
import java.util.Set;
import java.util.concurrent.atomic.AtomicBoolean;
import org.godotengine.godot.Godot;
import org.godotengine.godot.plugin.GodotPlugin;
import org.godotengine.godot.plugin.UsedByGodot;

public final class UbmAndroidHost extends GodotPlugin {
    private static final String TAG = "UbmAndroidHost";
    private static final int REQUEST_BLE = 0x5542;
    private final AtomicBoolean requesting = new AtomicBoolean();
    private volatile boolean attached;
    private AndroidCompanionHost companion;

    public UbmAndroidHost(Godot godot) {
        super(godot);
    }

    @Override
    public String getPluginName() {
        return TAG;
    }

    @Override
    public Set<String> getPluginGDExtensionLibrariesPaths() {
        return Set.of("res://addons/ubm_quest/plugin.gdextension");
    }

    @Override
    public View onMainCreate(Activity activity) {
        try {
            System.loadLibrary("ubm_godot");
            attached = nativeAttach(getContext().getApplicationContext());
            if (!attached) {
                Log.e(TAG, "The native BLE host refused to attach");
            } else if (activity != null) {
                companion = new AndroidCompanionHost(activity);
            }
        } catch (LinkageError | RuntimeException error) {
            Log.e(TAG, "Cannot start the native BLE host", error);
        }
        return null;
    }

    @Override
    public void onMainDestroy() {
        requesting.set(false);
        if (companion != null) {
            companion.close();
            companion = null;
        }
        if (attached) {
            attached = false;
            nativeDetach();
        }
    }

    @Override
    public void onMainActivityResult(int requestCode, int resultCode, Intent data) {
        if (companion != null) {
            companion.onActivityResult(requestCode, resultCode, data);
        }
    }

    @Override
    public void onMainRequestPermissionsResult(int requestCode, String[] permissions, int[] grantResults) {
        if (requestCode == REQUEST_BLE) {
            requesting.set(false);
        }
    }

    @UsedByGodot
    public boolean native_ready() {
        return attached;
    }

    @UsedByGodot
    public String ble_permission_state() {
        if (requesting.get()) {
            return "requesting";
        }
        boolean canScan = granted(Manifest.permission.BLUETOOTH_SCAN);
        boolean canConnect = granted(Manifest.permission.BLUETOOTH_CONNECT);
        if (canScan && canConnect) {
            return "granted";
        }
        return canScan || canConnect ? "partial" : "denied";
    }

    @UsedByGodot
    public boolean request_ble_permissions() {
        Activity activity = getActivity();
        if (!attached || activity == null || activity.isFinishing()) {
            return false;
        }
        if (ble_permission_state().equals("granted") || !requesting.compareAndSet(false, true)) {
            return true;
        }
        activity.runOnUiThread(() -> {
            if (activity != getActivity() || activity.isFinishing() || activity.isDestroyed()) {
                requesting.set(false);
                return;
            }
            try {
                activity.requestPermissions(
                        new String[] {Manifest.permission.BLUETOOTH_SCAN, Manifest.permission.BLUETOOTH_CONNECT},
                        REQUEST_BLE);
            } catch (RuntimeException error) {
                requesting.set(false);
                Log.w(TAG, "The BLE permission dialog could not open", error);
            }
        });
        return true;
    }

    private boolean granted(String permission) {
        return getContext().checkSelfPermission(permission) == PackageManager.PERMISSION_GRANTED;
    }

    private native boolean nativeAttach(Context applicationContext);

    private native void nativeDetach();
}
