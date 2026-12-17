extends SceneTree

const ACTIONS = preload("res://ble_harness.gd").ACTIONS

var failures := 0

func _initialize() -> void:
	_run.call_deferred()

func _run() -> void:
	var harness := preload("res://ble_harness.tscn").instantiate()
	root.add_child(harness)
	harness.operation = "scan.start"
	harness._event({"t": "scan-end", "operationId": "old", "reason": "expired"}, PackedByteArray())
	harness._event({"t": "scan-end", "operationId": "scan", "reason": "expired"}, PackedByteArray())
	harness._reply({"ok": true, "value": {"operationId": "scan"}}, PackedByteArray())
	_check(harness.scan_membership.is_empty() and harness.status == "Scan ended: expired", "Early scan terminal wins over successful reply")
	harness.operation = "scan.start"
	harness._event({"t": "scan-end", "operationId": "old", "reason": "expired"}, PackedByteArray())
	harness._reply({"ok": true, "value": {"operationId": "new"}}, PackedByteArray())
	_check(harness.scan_membership == "new", "Stale scan terminal leaves the current scan active")

	harness.operation = "connection.connect"
	harness.connecting_peer = "peer"
	harness._event({"t": "link", "peerId": "peer", "connectionGeneration": "stale", "reason": "remote-ended"}, PackedByteArray())
	harness._reply({"ok": true, "value": {"connectionGeneration": "live"}}, PackedByteArray())
	_check(harness.connected_peer == "peer", "Stale link terminal leaves the current generation active")
	harness._reset_link()
	harness.operation = "connection.connect"
	harness.connecting_peer = "peer"
	harness._event({"t": "link", "peerId": "peer", "connectionGeneration": "lost", "reason": "remote-ended"}, PackedByteArray())
	harness._reply({"ok": true, "value": {"connectionGeneration": "lost"}}, PackedByteArray())
	_check(harness.connected_peer.is_empty() and harness.status == "Link ended: remote-ended", "Early link terminal wins over successful reply")
	harness.connected_peer = "peer"
	harness.connection_generation = "live"
	var discovery := {"ok": true, "value": {"connectionGeneration": "live", "databaseGeneration": "db", "services": [{
		"uuid": "service", "occurrence": 0, "characteristics": [{"uuid": "char", "occurrence": 0, "properties": 0}],
	}]}}
	harness.operation = "gatt.discover"
	harness._event({"t": "db-changed", "peerId": "peer", "connectionGeneration": "live", "databaseGeneration": "db"}, PackedByteArray())
	harness._reply(discovery, PackedByteArray())
	_check(harness.characteristics.is_empty(), "An invalidated GATT database cannot become current after its discovery reply")
	harness.operation = "gatt.discover"
	harness._event({"t": "link", "peerId": "peer", "connectionGeneration": "live", "reason": "peer"}, PackedByteArray())
	harness._reply(discovery, PackedByteArray())
	_check(harness.characteristics.is_empty(), "Discovery cannot install a GATT database after its link ends")

	harness.operation = "gatt.subscribe"
	harness.subscription = {"consumer": "current"}
	harness._event({"t": "stream-end", "consumer": "stale", "reason": "closed", "droppedItems": 2}, PackedByteArray())
	_check(harness.drops == 0, "Stale stream terminal cannot change current subscription state")
	harness._event({"t": "stream-end", "consumer": "current", "reason": "error", "error": {"code": "transport-error"}, "droppedItems": 3}, PackedByteArray())
	harness._reply({"ok": true}, PackedByteArray())
	_check(harness.drops == 3 and "transport-error" in harness.status, "Matching subscription terminal retains reason through subscribe reply")
	_check(harness.subscription.get("consumer") == "current", "Delivery terminal preserves explicit unsubscribe ownership")

	var bytes := PackedByteArray()
	bytes.resize(128)
	harness._message({"kind": "event", "record_type": "value", "json": "deliberately malformed", "value": bytes})
	_check(harness.notifications == 1 and harness.last_value == bytes, "Value row bypasses its JSON representation")
	harness.scan_membership = "name-test"
	harness._event({"t": "adv", "operationId": "name-test", "peerId": "named-later", "localName": null, "rssi": -60}, PackedByteArray())
	harness._event({"t": "adv", "operationId": "name-test", "peerId": "named-later", "localName": "Fixture", "rssi": -56}, PackedByteArray())
	harness._event({"t": "adv", "operationId": "name-test", "peerId": "named-later", "localName": null, "rssi": -48}, PackedByteArray())
	_check(harness.advertisements["named-later"].get("localName") == "Fixture", "Unnamed packets do not clear the peer's observed name")
	_check(harness.advertisements["named-later"].get("rssi") == -48, "The peer retains the latest RSSI")
	harness.advertisements = {"peer": {"localName": "Fixture", "rssi": null}}
	harness.action_index = ACTIONS.find("Read")
	harness.diagnostics = true
	harness._refresh_panel()
	_check("RSSI unavailable" in harness.panel.text, "The sample accepts a missing RSSI")
	_check("Last bytes  " + "00".repeat(32) + "\n" in harness.panel.text, "Sample displays only the first 32 notification bytes")
	_check(harness._fixture_write_uuid() == "c00d0002-9870-40b5-991a-55afe3cc0001", "The stock APK selects the fixture's writable characteristic")
	_test_guided_controls(harness)
	_test_heart_monitor(harness)
	harness.queue_free()
	quit(failures)

class HeartDriver extends RefCounted:
	var calls: Array[String] = []
	var last_args: Dictionary = {}
	func open() -> bool:
		calls.append("open")
		return true
	func request(op: String, args: String) -> int:
		last_args = JSON.parse_string(args)
		calls.append(op)
		return calls.size()
	func request_cancellable(op: String, args: String) -> int:
		return request(op, args)
	func decode_heart_rate(_value: PackedByteArray) -> Dictionary:
		return {"bpm": 77, "contact": "detected", "rr_ms": PackedFloat64Array([750, 800])}

class NearbyPermission extends RefCounted:
	var permission := "denied"
	var prompts := 0
	func native_ready() -> bool:
		return true
	func ble_permission_state() -> String:
		return permission
	func request_ble_permissions() -> bool:
		prompts += 1
		permission = "requesting"
		return true

func _test_guided_controls(harness: Node) -> void:
	var driver := HeartDriver.new()
	var permission := NearbyPermission.new()
	harness.host = permission
	harness.ble = driver
	harness.native_available = true
	harness.session_open = false
	harness.scan_membership = ""
	harness._reset_link()
	harness._set_diagnostics(false)
	harness._controller_pressed(&"qualification_previous")
	harness._controller_pressed(&"qualification_previous")
	_check(permission.prompts == 1 and driver.calls.is_empty(), "A requests permission once")
	permission.permission = "granted"
	harness._refresh_host()
	harness._continue_after_permission()
	_check(driver.calls == ["open"], "Permission grant automatically opens the BLE session")
	harness._message({"kind": "opened"})
	_check(driver.calls.back() == "scan.start" and driver.last_args.serviceUuids == ["0000180d-0000-1000-8000-00805f9b34fb"], "Opening starts a Heart Rate Service scan")
	harness._event({"t": "adv", "operationId": "old-scan", "peerId": "stale"}, PackedByteArray())
	harness._reply({"ok": true, "value": {"operationId": "test-scan"}}, PackedByteArray())
	_check(harness._guided_action().is_empty() and harness.advertisements.is_empty(), "An old scan cannot make a sensor selectable")
	harness.advertisements = {"first": {"localName": "First"}, "second": {"localName": "Second"}}
	harness._controller_pressed(&"qualification_next")
	_check(harness.peer_index == 1 and harness.heart_monitor.sensor.begins_with("Second"), "B selects the next discovered sensor")
	harness._controller_pressed(&"qualification_run")
	_check(harness.diagnostics and harness.panel.visible and not harness.heart_panel.visible, "Diagnostic shortcut hides the monitor")
	harness._controller_pressed(&"qualification_run")
	_check(not harness.diagnostics and harness.heart_panel.visible, "The same shortcut returns without changing sensor selection")
	harness.scan_membership = ""
	harness.host = null

func _test_heart_monitor(harness: Node) -> void:
	var driver := HeartDriver.new()
	harness.ble = driver
	harness.native_available = true
	harness.session_open = true
	harness._reset_link()
	harness.advertisements = {"peer": {"localName": "Fixture"}}
	harness.peer_index = 0
	harness.scan_membership = "scan"
	harness._controller_pressed(&"qualification_previous")
	_check(driver.calls == ["scan.stop"], "Starting stops the active scan first")
	harness._reply({"ok": true}, PackedByteArray())
	_check(driver.calls.back() == "connection.connect", "Starting connects the selected peer")
	harness._reply({"ok": true, "value": {"connectionGeneration": "live"}}, PackedByteArray())
	_check(driver.calls.back() == "gatt.discover", "Starting discovers the current link")
	harness._reply({"ok": true, "value": {"connectionGeneration": "live", "databaseGeneration": "db", "services": [{
		"uuid": "0000180d-0000-1000-8000-00805f9b34fb", "occurrence": 0,
		"characteristics": [{"uuid": "00002a37-0000-1000-8000-00805f9b34fb", "occurrence": 0, "properties": 16}],
	}]}}, PackedByteArray())
	_check(driver.calls.back() == "gatt.subscribe", "Starting subscribes to Heart Rate Measurement")
	harness._reply({"ok": true}, PackedByteArray())
	var monitor: Control = harness.heart_monitor
	_check(monitor.streaming, "The chart begins on confirmed subscription")
	harness._message({"kind":"event", "record_type":"value", "json": '{"consumer":"retired"}'})
	_check(monitor.heart_rate.is_empty(), "A previous consumer cannot draw into the current chart")
	harness._message({"kind":"event", "record_type":"value",
		"json": JSON.stringify({"consumer": harness.subscription.consumer})})
	_check(monitor.heart_rate.size() == 1 and monitor.intervals.size() == 2, "Current notifications add HR and RR samples")
	if monitor.intervals.size() == 2:
		_check(is_equal_approx(monitor.intervals[1].x - monitor.intervals[0].x, 0.8), "Batched RR values have distinct beat positions")
	monitor.accept({"error": "profile.codec.truncated"}, 20.0)
	_check(monitor.invalid_packets == 1, "Malformed packets are counted")
	monitor.accept({"bpm": 85, "contact": "detected", "rr_ms": PackedFloat64Array([680])}, 50.0)
	_check(monitor.heart_rate.size() == 1 and monitor.intervals.size() == 1, "History expires outside 30 seconds")
	harness._controller_pressed(&"qualification_previous") # Stop
	_check(driver.calls.back() == "gatt.unsubscribe", "Stopping releases the same subscription")
	harness._reply({"ok": true, "value": {"state": "release-failed"}}, PackedByteArray())
	_check(monitor.streaming and not harness.subscription.is_empty(), "A refusal retains the active subscription for retry")
	harness._controller_pressed(&"qualification_previous") # Retry stop
	harness._reply({"ok": true, "value": {"state": "released"}}, PackedByteArray())
	_check(not monitor.streaming and harness.subscription.is_empty(), "Confirmed stop freezes the chart")
	harness._controller_pressed(&"qualification_previous") # Restart on the existing connection
	_check(driver.calls.back() == "gatt.subscribe", "Restart reuses the existing GATT database")
	harness._reply({"ok": true}, PackedByteArray())
	_check(monitor.streaming and monitor.heart_rate.is_empty(), "A new subscription starts a fresh chart")
	harness._event({"t":"link", "peerId":"peer", "connectionGeneration":"live", "reason":"peer"}, PackedByteArray())
	_check(not monitor.streaming, "Link termination freezes the chart")
	harness.ble = null

func _check(condition: bool, label: String) -> void:
	if not condition:
		failures += 1
		push_error(label)
