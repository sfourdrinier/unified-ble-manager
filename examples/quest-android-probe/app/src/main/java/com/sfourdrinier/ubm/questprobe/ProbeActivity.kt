package com.sfourdrinier.ubm.questprobe

import android.Manifest
import android.app.Activity
import android.content.pm.PackageManager
import android.os.Build
import android.os.Bundle
import android.os.SystemClock
import android.text.InputType
import android.util.Base64
import android.util.Log
import android.view.View
import android.widget.AdapterView
import android.widget.ArrayAdapter
import android.widget.Button
import android.widget.EditText
import android.widget.LinearLayout
import android.widget.ScrollView
import android.widget.Spinner
import android.widget.TextView
import org.json.JSONArray
import org.json.JSONException
import org.json.JSONObject

class ProbeActivity : Activity() {
    private data class Peer(val id: String, var name: String?, val number: Int) {
        override fun toString() = "$number · ${name ?: "Unnamed peer"}"
    }

    private data class Characteristic(val selector: JSONObject, val properties: Int) {
        override fun toString(): String =
            "${selector.getString("characteristicUuid")} #${selector.getInt("characteristicOccurrence")} " +
                "(service ${selector.getString("serviceUuid")} #${selector.getInt("serviceOccurrence")})"
    }

    private data class Link(val peer: Peer, val lease: String, val generation: String, var lost: Boolean = false)
    private data class Token(val id: String, val admission: Long) {
        fun applyTo(args: JSONObject): JSONObject = args.put("operationId", id).put("admission", admission)
    }
    private data class Subscription(val consumer: String, val characteristic: Characteristic)

    private lateinit var status: TextView
    private lateinit var streamStatus: TextView
    private lateinit var trace: TextView
    private lateinit var filter: EditText
    private lateinit var payload: EditText
    private lateinit var peers: Spinner
    private lateinit var characteristics: Spinner
    private lateinit var peerChoices: ArrayAdapter<Peer>
    private lateinit var characteristicChoices: ArrayAdapter<Characteristic>
    private val buttons = mutableMapOf<String, Button>()
    private val seenPeers = mutableMapOf<String, Peer>()
    private val traceLines = ArrayDeque<String>()

    private var session: ProbeSession? = null
    private var opened = false
    private var closing = false
    private var permissionDialog = false
    private var admission = 0L
    private var activeOperation: Token? = null
    private var operationPending = false
    private var scanStart: String? = null
    private var scanMembership: String? = null
    private val scanEndedDuringStart = mutableSetOf<String>()
    private var link: Link? = null
    private var databaseGeneration: String? = null
    private val failedLinkGenerations = mutableSetOf<String>()
    private val invalidatedDatabases = mutableSetOf<String>()
    private var subscribing: Subscription? = null
    private var subscription: Subscription? = null
    private var notificationCount = 0L
    private var lastNotification = ""
    private var lastReceiptOrdinal: String? = null
    private var controlLost = 0L

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        val contents = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            val padding = (resources.displayMetrics.density * 16).toInt()
            setPadding(padding, padding, padding, padding)
        }
        setContentView(ScrollView(this).apply { addView(contents) })
        status = TextView(this).also { contents.addView(it) }
        addButtons(contents, "Permissions" to ::requestNearbyPermissions, "Open" to ::openSession, "Close" to ::closeSession)
        addButtons(contents, "Adapter state" to ::adapterState, "Counters" to ::counters, "Cancel operation" to ::cancelOperation)
        filter = EditText(this).apply {
            hint = "Optional service UUID filter"
            inputType = InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_FLAG_NO_SUGGESTIONS
            setSingleLine()
        }.also { contents.addView(it) }
        addButtons(contents, "Start scan" to ::startScan, "Stop scan" to ::stopScan)
        peerChoices = choiceAdapter()
        peers = picker(contents, peerChoices)
        addButtons(contents, "Connect" to ::connect, "Disconnect" to ::disconnect, "Discover" to ::discover)
        addButtons(contents, "RSSI" to ::readRssi, "MTU" to ::requestMtu, "Security state" to ::securityState)
        characteristicChoices = choiceAdapter()
        characteristics = picker(contents, characteristicChoices)
        payload = EditText(this).apply {
            hint = "Hex value"
            inputType = InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_FLAG_NO_SUGGESTIONS
            setSingleLine()
            setText("0080ff")
        }.also { contents.addView(it) }
        addButtons(contents, "Read" to ::read, "Write with response" to { write(true) }, "Write without response" to { write(false) })
        addButtons(contents, "Subscribe" to ::subscribe, "Unsubscribe" to ::unsubscribe)
        streamStatus = TextView(this).also { contents.addView(it) }
        trace = TextView(this).also { contents.addView(it) }
        report("Device ${Build.MODEL}, Android API ${Build.VERSION.SDK_INT}")
        refresh()
    }

    override fun onResume() {
        super.onResume()
        refresh()
        if (opened && !closing && hasNearbyPermissions() && !operationPending) adapterState()
    }

    override fun onDestroy() {
        if (!closing) session?.close()
        super.onDestroy()
    }

    override fun onRequestPermissionsResult(requestCode: Int, permissions: Array<out String>, grantResults: IntArray) {
        super.onRequestPermissionsResult(requestCode, permissions, grantResults)
        if (requestCode != NEARBY_REQUEST) return
        permissionDialog = false
        report("Nearby devices permission: ${if (hasNearbyPermissions()) "granted" else "denied"}")
        refresh()
        if (opened && hasNearbyPermissions()) adapterState()
    }

    private fun requestNearbyPermissions() {
        val missing = NEARBY_PERMISSIONS.filter { checkSelfPermission(it) != PackageManager.PERMISSION_GRANTED }
        if (missing.isEmpty()) return
        permissionDialog = true
        refresh()
        requestPermissions(missing.toTypedArray(), NEARBY_REQUEST)
    }

    private fun hasNearbyPermissions() = NEARBY_PERMISSIONS.all { checkSelfPermission(it) == PackageManager.PERMISSION_GRANTED }

    private fun openSession() {
        if (session != null) return
        admission = 0
        controlLost = 0
        val probe = ProbeSession(
            applicationContext,
            onOpen = { result -> ui {
                result.onSuccess {
                    opened = true
                    report("Native session ${it.getLong("sessionId")} · ${it.getString("contractRevision")}")
                    report("Native build: ${it.getJSONObject("buildIdentity")}")
                    adapterState()
                }.onFailure { report("Native session open failed: ${it.message}") }
                refresh()
            } },
            onBatch = { batch -> ui {
                try {
                    acceptBatch(batch)
                } catch (error: JSONException) {
                    report("Malformed native record: ${error.message}. Closing the probe session.")
                    closeSession()
                }
            } },
            onDiagnostic = { message -> ui { report(message) } },
            onClosed = { ui {
                opened = false
                closing = false
                session = null
                scanStart = null
                scanMembership = null
                scanEndedDuringStart.clear()
                clearLink()
                operationPending = false
                activeOperation = null
                report("Native session closed")
                refresh()
            } },
        )
        session = probe
        probe.open()
        refresh()
    }

    private fun closeSession() {
        val current = session ?: return
        closing = true
        activeOperation?.let { cancelOperation() }
        current.close()
        refresh()
    }

    private fun adapterState() = command("adapter.state", cancellable = false) {
        if (it != null) report("Adapter: $it")
    }

    private fun counters() = command("counters.describe", cancellable = false) {
        if (it != null) report("Counters: $it")
    }

    private fun startScan() {
        if (scanStart != null || operationPending) return
        val serviceUuids = JSONArray()
        val service = filter.text.toString().trim()
        if (service.isNotEmpty()) serviceUuids.put(service)
        val args = JSONObject()
            .put("serviceUuids", serviceUuids)
            .put("duplicatePolicy", "all")
            .put("lifetimeMs", 20_000)
        seenPeers.clear()
        peerChoices.clear()
        scanEndedDuringStart.clear()
        scanStart = nextTokenId()
        command("scan.start", args) { answer ->
            val membership = answer?.getString("operationId")
            scanMembership = membership?.takeUnless { it in scanEndedDuringStart }
            if (scanMembership == null) scanStart = null
            scanEndedDuringStart.clear()
            if (scanMembership != null) report("Scan started")
        }
    }

    private fun stopScan() {
        val membership = scanMembership ?: return
        command("scan.stop", JSONObject().put("operationId", membership).put("budgetMs", 10_000), cancellable = false) { answer ->
            if (released("Scan stop", answer)) {
                scanMembership = null
                scanStart = null
            }
        }
    }

    private fun connect() {
        val peer = peers.selectedItem as? Peer ?: return
        val lease = "lease-${admission + 1}"
        val args = JSONObject().put("peerId", peer.id).put("lease", lease).put("transport", "le")
        failedLinkGenerations.clear()
        command("connection.connect", args) { answer ->
            if (answer != null) {
                val generation = answer.getString("connectionGeneration")
                link = Link(peer, lease, generation, generation in failedLinkGenerations)
                report("Connection $generation ${if (link?.lost == true) "already ended" else "established"}")
            }
            failedLinkGenerations.clear()
        }
    }

    private fun disconnect() {
        val current = link ?: return
        command("connection.disconnect", linkArgs(current)) { if (released("Disconnect", it)) clearLink() }
    }

    private fun discover() {
        val current = liveLink() ?: return
        command("gatt.discover", linkArgs(current)) { answer ->
            if (answer == null || liveLink() !== current || current.generation != answer.getString("connectionGeneration")) return@command
            val database = answer.getString("databaseGeneration")
            if (database in invalidatedDatabases) {
                report("Database $database changed before discovery could be used")
                return@command
            }
            databaseGeneration = database
            val services = answer.getJSONArray("services")
            characteristicChoices.clear()
            for (service in services.objects()) {
                for (characteristic in service.getJSONArray("characteristics").objects()) {
                    val selector = JSONObject()
                        .put("serviceUuid", service.getString("uuid"))
                        .put("serviceOccurrence", service.getInt("occurrence"))
                        .put("characteristicUuid", characteristic.getString("uuid"))
                        .put("characteristicOccurrence", characteristic.getInt("occurrence"))
                    characteristicChoices.add(Characteristic(selector, characteristic.getInt("properties")))
                }
            }
            report("Discovered ${services.length()} services and ${characteristicChoices.count} characteristics in database $database")
        }
    }

    private fun readRssi() = connectionCommand("connection.rssi")
    private fun requestMtu() = connectionCommand("connection.request-mtu", JSONObject().put("mtu", 247))

    private fun securityState() {
        val current = liveLink() ?: return
        command("security.state", JSONObject().put("peerId", current.peer.id)) { result ->
            if (result != null) report("Security: $result")
        }
    }

    private fun connectionCommand(operation: String, args: JSONObject = JSONObject()) {
        val current = liveLink() ?: return
        args.put("peerId", current.peer.id).put("lease", current.lease)
        command(operation, args) { if (it != null) report("$operation: $it") }
    }

    private fun read() {
        val current = liveLink() ?: return
        val characteristic = selectedCharacteristic() ?: return
        command("gatt.read", gattArgs(current, characteristic)) {
            if (it != null) report("Read ${valueHex(it)} · ${it.getString("provenance")}")
        }
    }

    private fun write(withResponse: Boolean) {
        val current = liveLink() ?: return
        val characteristic = selectedCharacteristic() ?: return
        val input = payload.text.toString().trim()
        if (input.length % 2 != 0 || input.length > 1024 || !input.all { it in '0'..'9' || it in 'a'..'f' || it in 'A'..'F' }) {
            report("Enter complete hexadecimal bytes, up to 512 bytes")
            return
        }
        val bytes = ByteArray(input.length / 2) { input.substring(it * 2, it * 2 + 2).toInt(16).toByte() }
        val args = gattArgs(current, characteristic)
            .put("valueB64", Base64.encodeToString(bytes, Base64.NO_WRAP))
            .put("mode", if (withResponse) "with-response" else "without-response")
        command("gatt.write", args) { result ->
            if (result != null) report("Write ${bytes.size} bytes: ${result.getString("commitState")}")
        }
    }

    private fun subscribe() {
        val current = liveLink() ?: return
        val characteristic = selectedCharacteristic() ?: return
        if (subscription != null || subscribing != null) return
        val candidate = Subscription("consumer-${admission + 1}", characteristic)
        subscribing = candidate
        notificationCount = 0
        lastNotification = ""
        lastReceiptOrdinal = null
        val args = gattArgs(current, characteristic).put("consumer", candidate.consumer)
        command("gatt.subscribe", args) {
            if (it != null && subscribing === candidate) {
                subscription = candidate
                report("Subscribed · ${it.getString("delivery")}")
            }
            subscribing = null
        }
    }

    private fun unsubscribe() {
        val current = liveLink() ?: return
        val active = subscription ?: return
        val args = gattArgs(current, active.characteristic).put("consumer", active.consumer)
        command("gatt.unsubscribe", args) { answer ->
            if (released("Unsubscribe", answer)) subscription = null
        }
    }

    private fun acceptBatch(batch: JSONObject) {
        if (closing) return
        val lost = batch.getLong("controlLost")
        if (lost != controlLost) {
            controlLost = lost
            report("Native control records lost: $lost. Closing because probe state needs authoritative terminals.")
            closeSession()
            return
        }
        for (record in batch.getJSONArray("records").objects()) {
            when (record.getString("t")) {
                "adv" -> acceptAdvertisement(record)
                "scan-end" -> acceptScanEnd(record)
                "adapter" -> report("Adapter event: ${record.getJSONObject("state")}")
                "link" -> acceptLinkEnd(record)
                "db-changed" -> acceptDatabaseChange(record)
                "value" -> acceptNotification(record)
                "stream-end", "peer-source-loss", "ingress-drop" -> {
                    if (record.getString("t") == "stream-end") {
                        val consumer = record.getString("consumer")
                        if (consumer == subscription?.consumer) subscription = null
                        if (consumer == subscribing?.consumer) subscribing = null
                    }
                    report("${record.getString("t")}: ${record.optString("reason", record.optString("class"))} " +
                        "${record.optString("error")} ${record.optString("count")}")
                }
            }
        }
        refresh()
    }

    private fun acceptAdvertisement(record: JSONObject) {
        val start = scanStart ?: return
        if (record.getString("startOperationId") != start) return
        if (scanMembership != null && record.getString("operationId") != scanMembership) return
        val id = record.getString("peerId")
        val name = if (record.isNull("localName")) null else record.getString("localName").takeIf(String::isNotBlank)
        val existing = seenPeers[id]
        if (existing != null) {
            if (name != null && name != existing.name) {
                existing.name = name
                peerChoices.notifyDataSetChanged()
            }
        } else if (seenPeers.size < 200) {
            val peer = Peer(id, name, seenPeers.size + 1)
            seenPeers[id] = peer
            peerChoices.add(peer)
        }
    }

    private fun acceptScanEnd(record: JSONObject) {
        if (scanStart == null) return
        val membership = record.getString("operationId")
        if (scanMembership == null && operationPending) {
            scanEndedDuringStart.add(membership)
        } else if (membership == scanMembership) {
            scanMembership = null
            scanStart = null
        } else return
        report("Scan ended · ${record.getString("reason")}")
    }

    private fun acceptLinkEnd(record: JSONObject) {
        val generation = record.getString("connectionGeneration")
        val current = link
        if (current == null) {
            if (operationPending) failedLinkGenerations.add(generation)
            return
        }
        if (record.getString("peerId") != current.peer.id || generation != current.generation) return
        current.lost = true
        clearDatabase()
        report("Link $generation ended · ${record.getString("reason")}")
    }

    private fun acceptDatabaseChange(record: JSONObject) {
        val current = liveLink() ?: return
        if (record.getString("peerId") != current.peer.id || record.getString("connectionGeneration") != current.generation) return
        val stale = record.getString("databaseGeneration")
        invalidatedDatabases.add(stale)
        if (stale == databaseGeneration) clearDatabase()
        report("Database $stale invalidated")
    }

    private fun acceptNotification(record: JSONObject) {
        val consumer = record.getString("consumer")
        if (consumer != subscription?.consumer && consumer != subscribing?.consumer) return
        notificationCount++
        lastNotification = "${record.getString("delivery")} · ${valueHex(record)}"
        lastReceiptOrdinal = if (record.isNull("sourceOrdinal")) null else record.getString("sourceOrdinal")
        if (notificationCount == 1L || notificationCount % 100L == 0L) report("Notifications received: $notificationCount · $lastNotification")
    }

    private fun clearLink() {
        link = null
        invalidatedDatabases.clear()
        failedLinkGenerations.clear()
        clearDatabase()
    }

    private fun clearDatabase() {
        databaseGeneration = null
        characteristicChoices.clear()
        subscription = null
        subscribing = null
    }

    private fun cancelOperation() {
        val pending = activeOperation ?: return
        session?.invoke("op.cancel", pending.applyTo(JSONObject())) {
            if (it != null) ui { report("Cancel requested: $it") }
        }
    }

    private fun command(
        name: String,
        args: JSONObject = JSONObject(),
        cancellable: Boolean = true,
        complete: (JSONObject?) -> Unit,
    ) {
        val current = session ?: return
        if (!opened || closing || operationPending) return
        operationPending = true
        activeOperation = if (cancellable) Token(nextTokenId(), ++admission) else null
        activeOperation?.applyTo(args)?.put("budgetMs", 12_000)
        refresh()
        current.invoke(name, args) { answer -> ui {
            operationPending = false
            activeOperation = null
            if (!closing) {
                runCatching { complete(answer) }.onFailure { report("$name reply: ${it.message}") }
                refresh()
            }
        } }
    }

    private fun released(label: String, answer: JSONObject?): Boolean {
        if (answer == null) return false
        report("$label: $answer")
        return answer.getString("state") == "released"
    }

    private fun nextTokenId() = "probe-${admission + 1}"
    private fun liveLink() = link?.takeUnless { it.lost }
    private fun selectedCharacteristic() = characteristics.selectedItem as? Characteristic
    private fun linkArgs(link: Link) = JSONObject().put("peerId", link.peer.id).put("lease", link.lease)
    private fun gattArgs(link: Link, characteristic: Characteristic) =
        JSONObject().put("peerId", link.peer.id).put("selector", characteristic.selector)

    private fun valueHex(record: JSONObject): String {
        val bytes = Base64.decode(record.getString("valueB64"), Base64.NO_WRAP)
        return buildString {
            for (index in 0 until minOf(64, bytes.size)) {
                val byte = bytes[index].toInt() and 0xff
                append(HEX[byte ushr 4])
                append(HEX[byte and 0x0f])
            }
            if (bytes.size > 64) append("… (${bytes.size} bytes)")
        }
    }

    private fun refresh() {
        if (!::streamStatus.isInitialized) return
        val granted = hasNearbyPermissions()
        val ready = opened && !closing && !operationPending
        status.text = "Nearby devices: ${if (granted) "granted" else "not granted"}   " +
            "Session: ${if (closing) "closing" else if (opened) "open" else if (session == null) "closed" else "opening"}"
        streamStatus.text = "Notifications: $notificationCount · $lastNotification" +
            (lastReceiptOrdinal?.let { " · source ordinal $it" } ?: "")
        val online = liveLink() != null
        val properties = selectedCharacteristic()?.properties ?: 0
        setEnabled("Permissions", !granted && !permissionDialog)
        setEnabled("Open", session == null)
        setEnabled("Close", session != null && !closing)
        setEnabled("Adapter state", ready)
        setEnabled("Counters", ready)
        setEnabled("Cancel operation", activeOperation != null && !closing)
        setEnabled("Start scan", ready && granted && scanStart == null)
        setEnabled("Stop scan", ready && scanMembership != null)
        setEnabled("Connect", ready && granted && link == null && peers.selectedItem != null)
        setEnabled("Disconnect", ready && link != null)
        for (label in listOf("Discover", "RSSI", "MTU", "Security state")) setEnabled(label, ready && online)
        setEnabled("Read", ready && online && properties and 0x01 != 0)
        setEnabled("Write with response", ready && online && properties and 0x02 != 0)
        setEnabled("Write without response", ready && online && properties and 0x04 != 0)
        setEnabled("Subscribe", ready && online && properties and 0x18 != 0 && subscription == null)
        setEnabled("Unsubscribe", ready && online && subscription != null)
    }

    private fun report(message: String) {
        Log.i("UbmQuestProbe", message)
        if (traceLines.size >= 28) traceLines.removeFirst()
        traceLines.addLast("${SystemClock.elapsedRealtime()} · $message")
        trace.text = traceLines.joinToString("\n")
    }

    private fun ui(action: () -> Unit) = runOnUiThread {
        if (!isDestroyed) {
            runCatching(action).onFailure { report("Probe rejected a malformed native record: ${it.message}") }
        }
    }

    private fun addButtons(parent: LinearLayout, vararg actions: Pair<String, () -> Unit>) {
        val row = LinearLayout(this)
        for ((label, action) in actions) {
            val button = Button(this).apply {
                text = label
                setOnClickListener { action() }
            }
            row.addView(button, LinearLayout.LayoutParams(0, LinearLayout.LayoutParams.WRAP_CONTENT, 1f))
            buttons[label] = button
        }
        parent.addView(row)
    }

    private fun setEnabled(label: String, enabled: Boolean) {
        buttons.getValue(label).isEnabled = enabled
    }

    private fun <T> choiceAdapter() =
        ArrayAdapter<T>(this, android.R.layout.simple_spinner_item).apply {
            setDropDownViewResource(android.R.layout.simple_spinner_dropdown_item)
        }

    private fun picker(parent: LinearLayout, choices: ArrayAdapter<*>): Spinner = Spinner(this).apply {
        adapter = choices
        onItemSelectedListener = object : AdapterView.OnItemSelectedListener {
            override fun onItemSelected(parent: AdapterView<*>?, view: View?, position: Int, id: Long) = refresh()
            override fun onNothingSelected(parent: AdapterView<*>?) = refresh()
        }
        parent.addView(this)
    }

    private fun JSONArray.objects(): Sequence<JSONObject> = (0 until length()).asSequence().map(::getJSONObject)

    private companion object {
        const val NEARBY_REQUEST = 1
        const val HEX = "0123456789abcdef"
        val NEARBY_PERMISSIONS = arrayOf(Manifest.permission.BLUETOOTH_SCAN, Manifest.permission.BLUETOOTH_CONNECT)
    }
}
