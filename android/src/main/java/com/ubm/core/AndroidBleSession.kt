package com.ubm.core

import android.content.Context
import com.sfourdrinier.unifiedblemanager.rustcore.NativeSessionOwner
import com.sfourdrinier.unifiedblemanager.rustcore.RustCoreProcessHost
import com.sfourdrinier.unifiedblemanager.rustcore.RustCoreRejection
import com.sfourdrinier.unifiedblemanager.rustcore.RustCoreSessions
import java.util.concurrent.Executors

/** Trusted app-side JNI adapter for clients written in Rust. */
class AndroidBleSession(context: Context, private val client: Long) {
  private val host = RustCoreProcessHost.shared(context.applicationContext)
  private var owner: NativeSessionOwner? = null
  private var started = false
  private var abandoned = false

  @Synchronized
  fun open() {
    check(!started && !abandoned) { "Android BLE session open is single-use" }
    started = true
    host.openNativeSession("unified-ble-manager/android-rust", "ubm-mobile-wire/3", executor,
      { nativeWake(client) }) { result ->
      synchronized(this) {
        result.onSuccess { session ->
          if (abandoned) {
            session.abandon()
          } else {
            owner = session
            nativeReply(client, OPEN, session.admissionJson, false)
          }
        }.onFailure { error ->
          if (!abandoned) reject(OPEN, toRejection("session.open", error))
        }
      }
    }
  }

  fun invoke(request: Long, operation: String, arguments: String) = withOwner(request, operation) { session ->
    session.invoke(operation, arguments, reply(request))
  }

  fun drain() = withOwner(DRAIN, "session.drain") { session ->
    session.drain(32, 64 * 1024, reply(DRAIN))
  }

  fun close() = withOwner(CLOSE, "session.close") { session ->
    session.closeCancellingPending(object : RustCoreSessions.Reply {
      override fun resolve(value: String?) {
        // Keep the released handle until the Rust client abandons it. Its
        // close is idempotent if the observer could not receive this reply.
        nativeReply(client, CLOSE, "{\"state\":\"released\"}", false)
      }

      override fun reject(rejection: RustCoreRejection) = this@AndroidBleSession.reject(CLOSE, rejection)
    })
  }

  @Synchronized
  fun abandon() {
    abandoned = true
    owner?.abandon()
    owner = null
  }

  private fun withOwner(request: Long, operation: String, call: (NativeSessionOwner) -> Unit) {
    val session = synchronized(this) { owner }
    if (session == null) {
      reject(request, RustCoreRejection("lifecycle.invalid-state", "core", operation, "Android BLE session is not open"))
    } else {
      call(session)
    }
  }

  private fun reply(request: Long) = object : RustCoreSessions.Reply {
    override fun resolve(value: String?) = nativeReply(client, request, value ?: "null", false)
    override fun reject(rejection: RustCoreRejection) = this@AndroidBleSession.reject(request, rejection)
  }

  private fun reject(request: Long, error: RustCoreRejection) =
    nativeReply(client, request, error.toContinuationEnvelope(), true)

  private fun toRejection(operation: String, error: Throwable): RustCoreRejection =
    error as? RustCoreRejection ?: RustCoreRejection.platform(operation, error)

  private external fun nativeReply(client: Long, request: Long, json: String, refused: Boolean)
  private external fun nativeWake(client: Long)

  private companion object {
    const val OPEN = -1L
    const val CLOSE = -2L
    const val DRAIN = 0L
    val executor = Executors.newCachedThreadPool()
  }
}
