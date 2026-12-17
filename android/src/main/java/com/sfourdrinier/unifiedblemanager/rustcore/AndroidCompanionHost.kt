package com.sfourdrinier.unifiedblemanager.rustcore

import android.app.Activity
import android.content.Intent
import java.lang.ref.WeakReference

/** Activity-scoped routing for Android's optional system companion chooser. */
class AndroidCompanionHost(activity: Activity) : AutoCloseable {
  private val foreground = WeakReference(activity)
  private val application = activity.applicationContext
  private val process = RustCoreProcessHost.shared(application)
  private val chooser = AndroidCompanionChooser(
    application,
    { foreground.get() },
    { action -> application.mainExecutor.execute(action) },
  )

  init {
    if (chooser.available()) process.attachCompanionChooser(chooser)
  }

  fun onActivityResult(requestCode: Int, resultCode: Int, data: Intent?) {
    foreground.get()?.let { chooser.onActivityResult(it, requestCode, resultCode, data) }
  }

  override fun close() {
    process.detachCompanionChooser(chooser)
    chooser.detach()
    foreground.clear()
  }
}
