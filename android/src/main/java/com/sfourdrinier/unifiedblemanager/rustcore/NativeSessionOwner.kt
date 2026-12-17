// android/src/main/java/com/sfourdrinier/unifiedblemanager/rustcore/NativeSessionOwner.kt

package com.sfourdrinier.unifiedblemanager.rustcore

import java.util.ArrayDeque
import java.util.concurrent.Executor
import java.util.concurrent.ForkJoinPool
import java.util.concurrent.RejectedExecutionException
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicInteger

/**
 * An application-owned lease on the process radio. [admissionJson] is the original
 * Rust session admission record. Keep this handle in the application or service
 * that owns intake. Changing screens or replacing the React context has no
 * effect on this session or its connected-device foreground-service leases.
 *
 * [invoke] and [nativeConsumer] return native envelopes unchanged.
 * Calls, replies and wake hints are serialized per owner even on a pool.
 * The owner admits 128 concurrent requests. Further calls are rejected
 * synchronously before dispatch until a reply frees a slot. Keep the
 * executor live. If it refuses a delivery, the common pool drains the
 * current queue so already committed native results can still be observed.
 * [close] releases only this session and its service leases. If disposal fails,
 * retain the same handle, resolve the reported failure and retry. Close is
 * idempotent after release.
 */
class NativeSessionOwner internal constructor(
  private val sessions: RustCoreSessions,
  private val queue: NativeSessionQueue,
  val sessionId: String,
  val admissionJson: String
) {
  fun invoke(op: String, argsJson: String, reply: RustCoreSessions.Reply) =
    queue.call(op, reply) {
      if (op == RustCoreSessions.DISPOSE || op == "session.continuation-dispose") {
        it.reject(RustCoreRejection("ownership.denied", "core", op, "use NativeSessionOwner.close()"))
      } else {
        sessions.invoke(sessionId, op, argsJson, it)
      }
    }

  fun nativeConsumer(requestJson: String, reply: RustCoreSessions.Reply) =
    queue.call("native.consumer", reply) { sessions.nativeConsumer(sessionId, requestJson, it) }

  fun drain(maxItems: Int, maxBytes: Int, reply: RustCoreSessions.Reply) =
    queue.call("session.drain", reply) { sessions.drain(sessionId, maxItems.toDouble(), maxBytes.toDouble(), it) }

  fun close(reply: RustCoreSessions.Reply) =
    close(reply, requireIdle = true)

  /** The Rust client stops admitting calls first. Native disposal cancels and settles the accepted operations. */
  internal fun closeCancellingPending(reply: RustCoreSessions.Reply) =
    close(reply, requireIdle = false)

  private fun close(reply: RustCoreSessions.Reply, requireIdle: Boolean) =
    queue.call("session.close", reply, requireIdle = requireIdle) { sessions.closeSession(sessionId, it) }

  /** Transfer cleanup to the process host when the application's owner disappears. */
  internal fun abandon() = queue.dispatch { sessions.invalidate() }
}

/** One admitted call owns one slot through its reply, including asynchronous
 * JNI completion. There is one extra coalesced wake, independent of data load. */
internal class NativeSessionQueue(private val pool: Executor, private val log: (String) -> Unit) {
  private val tasks = ArrayDeque<() -> Unit>()
  private val wakePending = AtomicBoolean()
  private val slots = AtomicInteger(MAX_PENDING_CALLS)
  internal companion object {
    const val MAX_PENDING_CALLS = 128
  }
  private var running = false
  private var inFlight = 0

  fun call(
    operation: String,
    reply: RustCoreSessions.Reply,
    requireIdle: Boolean = false,
    start: (RustCoreSessions.Reply) -> Unit
  ) {
    if (slots.decrementAndGet() < 0) {
      slots.incrementAndGet()
      reply.reject(RustCoreRejection("lifecycle.invalid-state", "core", operation, "native session capacity reached"))
      return
    }
    dispatch {
      if (requireIdle && inFlight != 0) {
        slots.incrementAndGet()
        reply.reject(RustCoreRejection("ownership.denied", "core", operation, "native session replies are pending"))
        return@dispatch
      }
      inFlight++
      start(object : RustCoreSessions.Reply {
        private fun finish(deliver: () -> Unit) = dispatch {
          inFlight--
          slots.incrementAndGet()
          deliver()
        }
        override fun resolve(value: String?) = finish { reply.resolve(value) }
        override fun reject(rejection: RustCoreRejection) = finish { reply.reject(rejection) }
      })
    }
  }

  fun wake(onWake: () -> Unit) {
    if (wakePending.compareAndSet(false, true)) dispatch {
      wakePending.set(false)
      onWake()
    }
  }

  fun dispatch(task: () -> Unit) {
    synchronized(tasks) {
      tasks.addLast(task)
      if (running) return
      running = true
    }
    try {
      pool.execute(::drain)
    } catch (error: RejectedExecutionException) {
      // Never lose a committed JNI result if the app shuts down its executor.
      log("Native owner executor rejected delivery: ${error.javaClass.simpleName}")
      ForkJoinPool.commonPool().execute(::drain)
    }
  }

  private fun drain() {
    while (true) {
      val task = synchronized(tasks) {
        tasks.pollFirst() ?: run {
          running = false
          return
        }
      }
      try {
        task()
      } catch (error: RuntimeException) {
        log("Native session callback failed: ${error.javaClass.simpleName}")
      }
    }
  }
}
