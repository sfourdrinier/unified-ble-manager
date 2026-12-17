// android/src/test/java/com/sfourdrinier/unifiedblemanager/rustcore/NativeSessionOwnerTest.kt

package com.sfourdrinier.unifiedblemanager.rustcore

import com.ubm.core.MobileCoreBridge
import java.security.SecureRandom
import java.util.concurrent.CompletableFuture
import java.util.concurrent.CopyOnWriteArrayList
import java.util.concurrent.CountDownLatch
import java.util.concurrent.Executors
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicInteger
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class NativeSessionOwnerTest {
  @Test fun wakeDuringAdmissionReachesTheOwnerAfterItReceivesItsHandle() {
    val fake = FakeCore()
    lateinit var host: RustCoreProcessHost
    val native = object : MobileCorePort by fake {
      override fun openNativeSession(owner: String, expectedWireRevision: String): String {
        // The Rust outbox has already disarmed its wake until a drain.
        host.wake.onWake(8)
        return """{"sessionId":8}"""
      }
    }
    host = RustCoreProcessHost(native, { unusedRadioHost() }, { _, task -> task.run() }) {}
    val queue = QueuedExecutor()
    val trace = mutableListOf<String>()
    val drained = CapturedSessionReply()
    lateinit var handle: NativeSessionOwner
    host.openNativeSession("native", "ubm-mobile-wire/3", queue, {
      trace.add("wake")
      handle.drain(20, 4096, drained)
    }) {
      handle = it.getOrThrow()
      trace.add("admitted")
    }
    queue.runAll()
    assertEquals(listOf("admitted", "wake"), trace)
    assertEquals(fake.drainAnswer, drained.single())
    assertEquals(1, fake.calls.count { it == "drain:8:20:4096" })
  }

  @Test fun poolCannotReleaseNativeSessionDuringCallbackOrByRawDispose() {
    val fake = FakeCore()
    val disposals = AtomicInteger()
    val native = object : MobileCorePort by fake {
      override fun invoke(sessionId: Long, op: String, argsJson: String, callback: MobileCoreBridge.InvokeCallback) {
        disposals.incrementAndGet()
        callback.onResult("""{"ok":true,"value":{"state":"released"}}""")
      }
      override fun openNativeSession(owner: String, expectedWireRevision: String) = """{"sessionId":8}"""
      override fun nativeConsumer(sessionId: Long, requestJson: String, callback: MobileCoreBridge.InvokeCallback) {
        callback.onResult("delivered")
      }
    }
    val host = RustCoreProcessHost(native, { unusedRadioHost() }, { _, task -> task.run() }) {}
    val pool = Executors.newFixedThreadPool(2)
    val resume = CountDownLatch(1)
    val entered = CountDownLatch(1)
    val trace = CopyOnWriteArrayList<String>()
    val opened = CompletableFuture<NativeSessionOwner>()
    val done = CompletableFuture<String>()
    val deadline = TimeUnit.SECONDS
    try {
      host.openNativeSession("native", "ubm-mobile-wire/3", pool, {}) {
        it.fold(opened::complete, opened::completeExceptionally)
      }
      val owner = opened.get(5, deadline)
      for (op in listOf("session.dispose", "session.continuation-dispose")) {
        val refused = CompletableFuture<String>()
        owner.invoke(op, "{}", object : RustCoreSessions.Reply {
          override fun resolve(value: String?) { refused.complete("unexpected") }
          override fun reject(rejection: RustCoreRejection) { refused.complete(rejection.code) }
        })
        assertEquals("ownership.denied", refused.get(5, deadline))
        assertEquals(0, disposals.get())
      }
      owner.nativeConsumer("{}", object : RustCoreSessions.Reply {
        override fun resolve(value: String?) {
          trace.add("started")
          entered.countDown()
          if (resume.await(5, deadline)) trace.add("delivered")
        }
        override fun reject(rejection: RustCoreRejection) { done.completeExceptionally(rejection) }
      })
      assertTrue(entered.await(5, deadline))
      owner.close(object : RustCoreSessions.Reply {
        override fun resolve(value: String?) { trace.add("closed"); done.complete("ok") }
        override fun reject(rejection: RustCoreRejection) { done.completeExceptionally(rejection) }
      })
      pool.submit {}.get(5, deadline)
      assertEquals("close cannot overtake a running consumer", 0, disposals.get())
      resume.countDown()
      assertEquals("ok", done.get(5, deadline))
      assertEquals(1, disposals.get())
      assertEquals(listOf("started", "delivered", "closed"), trace)
    } finally {
      resume.countDown()
      pool.shutdownNow()
    }
  }

  @Test fun nativeSessionSurvivesModuleReplacementAndRetainsItsConsumerUntilCloseSucceeds() {
    val fake = FakeCore()
    val requests = mutableListOf<Pair<Long, String>>()
    lateinit var pending: MobileCoreBridge.InvokeCallback
    val native = object : MobileCorePort by fake {
      override fun openNativeSession(owner: String, expectedWireRevision: String) = """{"sessionId":8,"owner":"$owner"}"""
      override fun nativeConsumer(sessionId: Long, requestJson: String, callback: MobileCoreBridge.InvokeCallback) {
        requests.add(sessionId to requestJson)
        pending = callback
      }
    }
    val process = RustCoreProcessHost(native, { unusedRadioHost() }, { _, task -> task.run() }) { }
    val queue = QueuedExecutor()
    var wakes = 0
    lateinit var owner: NativeSessionOwner
    process.openNativeSession("recording", "ubm-mobile-wire/3", queue, { wakes++ }) { owner = it.getOrThrow() }
    queue.runAll()
    assertEquals("""{"sessionId":8,"owner":"recording"}""", owner.admissionJson)
    assertEquals(1, wakes) // Initial outbox check, even when admission was quiet.
    fun module() = RustCoreSessions(native, process, DirectExecutor, {}, { null }, SecureRandom(), {})
    val bridge = module()
    CapturedSessionReply().also { bridge.openSession("screen", "ubm-mobile-wire/3", it) }.single()
    val unauthorized = CapturedSessionReply()
    bridge.invoke("8", "session.dispose", "{}", unauthorized)
    assertEquals("ownership.denied", unauthorized.rejection().code)
    CapturedSessionReply().also { bridge.closeSession("8", it) }.single()
    bridge.invalidate()
    assertEquals(listOf(7L), fake.invokes.map { it.first })
    val released = """{"ok":true,"value":{"state":"released","failures":[]}}"""
    fake.callbacks.single().onResult(released)
    assertEquals(listOf(fake.openScopes.single()), fake.releasedScopes)
    fake.openRecord = { """{"sessionId":9}""" }
    val next = module()
    CapturedSessionReply().also { next.openSession("recreated", "ubm-mobile-wire/3", it) }.single()
    val foreignDrain = CapturedSessionReply()
    next.drain("8", 20.0, 4096.0, foreignDrain)
    assertEquals("ownership.denied", foreignDrain.rejection().code)
    process.wake.onWake(8)
    process.wake.onWake(8)
    assertEquals(1, wakes)
    queue.runAll()
    assertEquals(2, wakes)
    val drained = CapturedSessionReply()
    owner.drain(20, 4096, drained)
    queue.runAll()
    assertEquals(fake.drainAnswer, drained.single())
    assertTrue(fake.calls.contains("drain:8:20:4096"))
    val first = CapturedSessionReply()
    owner.close(first)
    queue.runAll()
    assertEquals(Triple(8L, "session.dispose", "{}"), fake.invokes.last())
    fake.callbacks.last().onResult("""{"ok":false,"error":{"code":"ownership.denied","domain":"core","operation":"session.dispose"}}""")
    queue.runAll()
    assertEquals("ownership.denied", first.rejection().code)
    val request = """{"version":1,"action":"capabilities"}"""
    val consumer = CapturedSessionReply()
    owner.nativeConsumer(request, consumer)
    queue.runAll()
    val blocked = CapturedSessionReply()
    owner.close(blocked)
    queue.runAll()
    assertEquals("ownership.denied", blocked.rejection().code)
    pending.onResult("""{"ok":true,"value":"accepted"}""")
    assertTrue(consumer.resolved.isEmpty())
    queue.runAll()
    assertEquals("""{"ok":true,"value":"accepted"}""", consumer.single())
    assertEquals(listOf(8L to request), requests)
    val retry = CapturedSessionReply()
    owner.close(retry)
    queue.runAll()
    process.wake.onWake(8)
    fake.callbacks.last().onResult(released)
    queue.runAll()
    assertNull(retry.single())
    assertEquals(2, wakes)
    val replay = CapturedSessionReply()
    owner.close(replay)
    val late = CapturedSessionReply()
    owner.nativeConsumer(request, late)
    queue.runAll()
    assertNull(replay.single())
    assertEquals("ownership.denied", late.rejection().code)
    assertEquals(1, requests.size)
    assertEquals(listOf(7L, 8L, 8L), fake.invokes.map { it.first })
    assertEquals(setOf(9L), next.ownedSessions())
    assertEquals(1, fake.installCount)
  }

  @Test fun stalledExecutorBoundsRequestsAndCanStillDrainAndClose() {
    val fake = FakeCore()
    val native = object : MobileCorePort by fake {
      override fun openNativeSession(owner: String, expectedWireRevision: String) = """{"sessionId":8}"""
    }
    val host = RustCoreProcessHost(native, { unusedRadioHost() }, { _, task -> task.run() }) {}
    val queue = QueuedExecutor()
    lateinit var owner: NativeSessionOwner
    host.openNativeSession("test", "ubm-mobile-wire/3", queue, {}) { owner = it.getOrThrow() }
    queue.runAll()
    val admitted = List(NativeSessionQueue.MAX_PENDING_CALLS) {
      CapturedSessionReply().also { owner.drain(4, 1024, it) }
    }
    val overflow = CapturedSessionReply()
    owner.drain(4, 1024, overflow)
    assertEquals("lifecycle.invalid-state", overflow.rejection().code)
    assertEquals(1, queue.size())
    queue.runAll()
    admitted.forEach { assertEquals(fake.drainAnswer, it.single()) }
    assertEquals(admitted.size, fake.calls.count { it.startsWith("drain:") })
    val close = CapturedSessionReply()
    owner.close(close)
    queue.runAll()
    fake.callbacks.single().onResult("""{"ok":true,"value":{"state":"released"}}""")
    queue.runAll()
    assertNull(close.single())
  }

  @Test fun rustCloseStartsDisposalWithPendingRequestsAndStillDeliversTheirReplies() {
    val fake = FakeCore()
    val native = object : MobileCorePort by fake {
      override fun openNativeSession(owner: String, expectedWireRevision: String) = """{"sessionId":8}"""
    }
    val host = RustCoreProcessHost(native, { unusedRadioHost() }, { _, task -> task.run() }) {}
    val queue = QueuedExecutor()
    lateinit var owner: NativeSessionOwner
    host.openNativeSession("rust", "ubm-mobile-wire/3", queue, {}) { owner = it.getOrThrow() }
    queue.runAll()

    val operationReply = CapturedSessionReply()
    owner.invoke("connection.connect", "{}", operationReply)
    val closeReply = CapturedSessionReply()
    owner.closeCancellingPending(closeReply)
    queue.runAll()

    assertEquals(listOf("connection.connect", "session.dispose"), fake.invokes.map { it.second })
    assertTrue(operationReply.resolved.isEmpty())
    val late = CapturedSessionReply()
    owner.invoke("scan.start", "{}", late)
    queue.runAll()
    assertEquals("ownership.denied", late.rejection().code)

    val cancelled = """{"ok":false,"error":{"code":"operation.cancelled"}}"""
    fake.callbacks[0].onResult(cancelled)
    fake.callbacks[1].onResult("""{"ok":true,"value":{"state":"released"}}""")
    queue.runAll()
    assertEquals(cancelled, operationReply.single())
    assertNull(closeReply.single())
  }
}
