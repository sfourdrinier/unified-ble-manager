package com.sfourdrinier.ubm.questprobe

import android.content.Context
import android.util.Log
import com.sfourdrinier.unifiedblemanager.rustcore.NativeSessionOwner
import com.sfourdrinier.unifiedblemanager.rustcore.RustCoreProcessHost
import com.sfourdrinier.unifiedblemanager.rustcore.RustCoreRejection
import com.sfourdrinier.unifiedblemanager.rustcore.RustCoreSessions
import org.json.JSONObject
import java.util.concurrent.Executors
import java.util.concurrent.TimeUnit

/**
 * Drives one real UBM native session. The worker orders operation admission,
 * replies, wakes and teardown. The caller posts observer updates to its UI.
 */
internal class ProbeSession(
    context: Context,
    private val onOpen: (Result<JSONObject>) -> Unit,
    private val onBatch: (JSONObject) -> Unit,
    private val onDiagnostic: (String) -> Unit,
    private val onClosed: () -> Unit,
) {
    private val worker = Executors.newSingleThreadScheduledExecutor { runnable ->
        Thread(runnable, "quest-probe")
    }
    private var owner: NativeSessionOwner? = null
    private var opening = true
    private var closing = false
    private var closePending = false
    private var operations = 0
    private var draining = false
    private var wakePending = false
    private var cleanupDelayMs = 100L

    // Admission starts explicitly after the caller has retained this object.
    private val appContext = context.applicationContext

    fun open() {
        dispatch {
            try {
                RustCoreProcessHost.shared(appContext).openNativeSession(
                    owner = "unified-ble-manager/quest-probe",
                    expectedWireRevision = "ubm-mobile-wire/3",
                    executor = worker,
                    onWake = {
                        wakePending = true
                        drain()
                    },
                ) { result ->
                    opening = false
                    owner = result.getOrNull()
                    val admission = result.mapCatching { JSONObject(it.admissionJson) }
                    if (!closing) onOpen(admission)
                    if (admission.isFailure) closing = true
                    finishClose()
                }
            } catch (error: Exception) {
                failOpen(error)
            } catch (error: LinkageError) {
                failOpen(error)
            }
        }
    }

    fun invoke(operation: String, args: JSONObject, completion: (JSONObject?) -> Unit) {
        val request = args.toString()
        val accepted = dispatch {
            val current = owner
            if (current == null || closing) {
                onDiagnostic("$operation: native session unavailable")
                completion(null)
                return@dispatch
            }
            operations++
            current.invoke(operation, request, reply { response ->
                operations--
                val value = response.fold(
                    onSuccess = { raw ->
                        parse(raw, operation)?.let { envelope ->
                            if (envelope.optBoolean("ok")) envelope.optJSONObject("value") ?: JSONObject()
                            else {
                                onDiagnostic("$operation: $envelope")
                                null
                            }
                        }
                    },
                    onFailure = { error ->
                        onDiagnostic("$operation: ${describe(error)}")
                        null
                    },
                )
                if (!closing) completion(value)
                finishClose()
            })
        }
        if (!accepted) {
            onDiagnostic("$operation: native session closed")
            completion(null)
        }
    }

    fun close() {
        dispatch {
            closing = true
            finishClose()
        }
    }

    private fun failOpen(error: Throwable) {
        opening = false
        if (!closing) onOpen(Result.failure(error))
        closing = true
        finishClose()
    }

    private fun drain() {
        val current = owner ?: return
        if (closing || draining || !wakePending) return
        draining = true
        wakePending = false
        current.drain(128, 65_536, reply { response ->
            draining = false
            val batch = response.fold(
                onSuccess = { parse(it, "session.drain") },
                onFailure = {
                    onDiagnostic("session.drain: ${describe(it)}")
                    null
                },
            )
            if (batch == null || batch.opt("more") !is Boolean || batch.optJSONArray("records") == null) {
                if (batch != null) onDiagnostic("session.drain: malformed batch envelope")
                closing = true
            } else if (!closing) {
                onBatch(batch)
                wakePending = wakePending || batch.getBoolean("more")
                drain()
            }
            finishClose()
        })
    }

    private fun finishClose() {
        if (!closing || opening || closePending || operations != 0 || draining) return
        val current = owner
        if (current == null) {
            synchronized(worker) {
                if (worker.isShutdown) return
                worker.shutdown()
            }
            onClosed()
            return
        }
        closePending = true
        current.close(reply { response ->
            response.fold(
                onSuccess = {
                    owner = null
                    closePending = false
                    finishClose()
                },
                onFailure = {
                    val message = "session.close: ${describe(it)}. Retrying in $cleanupDelayMs ms."
                    Log.w("UbmQuestProbe", message)
                    onDiagnostic(message)
                    worker.schedule({
                        closePending = false
                        finishClose()
                    }, cleanupDelayMs, TimeUnit.MILLISECONDS)
                    cleanupDelayMs = (cleanupDelayMs * 2).coerceAtMost(5_000L)
                },
            )
        })
    }

    private fun parse(raw: String?, operation: String): JSONObject? =
        runCatching { JSONObject(requireNotNull(raw)) }.getOrElse {
            onDiagnostic("$operation: malformed native reply: ${it.message}")
            null
        }

    private fun describe(error: Throwable) =
        if (error is RustCoreRejection) error.toJson() else error.message ?: error.javaClass.simpleName

    private fun dispatch(action: () -> Unit): Boolean = synchronized(worker) {
        if (worker.isShutdown) return@synchronized false
        worker.execute(action)
        true
    }

    private fun reply(complete: (Result<String?>) -> Unit): RustCoreSessions.Reply =
        object : RustCoreSessions.Reply {
            override fun resolve(value: String?) = complete(Result.success(value))
            override fun reject(rejection: RustCoreRejection) = complete(Result.failure(rejection))
        }
}
