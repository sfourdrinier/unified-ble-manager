package com.sfourdrinier.unifiedblemanager.rustcore

import android.content.Intent
import android.content.pm.PackageManager
import android.os.Build
import com.facebook.react.bridge.ActivityEventListener
import com.facebook.react.bridge.ReactApplicationContext

class ReactCompanionChooser @JvmOverloads constructor(
  private val reactContext: ReactApplicationContext,
  sdkInt: Int = Build.VERSION.SDK_INT,
  hasCompanionFeature: () -> Boolean = {
    reactContext.packageManager.hasSystemFeature(PackageManager.FEATURE_COMPANION_DEVICE_SETUP)
  }
) : AndroidCompanionChooser(
  reactContext, { reactContext.currentActivity },
  { action -> reactContext.runOnUiQueueThread { action() } },
  sdkInt, hasCompanionFeature
), ActivityEventListener {
  init {
    reactContext.addActivityEventListener(this)
  }

  override fun detach() {
    super.detach()
    reactContext.removeActivityEventListener(this)
  }

  override fun onNewIntent(intent: Intent) = Unit
}
