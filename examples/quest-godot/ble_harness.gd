extends Node3D

const ACTIONS := [
	"Find heart sensors", "Next peer", "Start heart monitor", "Stop heart monitor",
	"Request Nearby devices permission", "Open BLE session", "Start scan",
	"Stop scan", "Connect", "Discover GATT", "Next characteristic",
	"Read", "Write fixture bytes", "Subscribe", "Unsubscribe",
	"Disconnect", "Close BLE session", "Cancel pending operation",
	"Back to heart monitor",
]
const MAX_PEERS := 64
const WRITE_WITHOUT_RESPONSE := 0x04
const WRITE_WITH_RESPONSE := 0x02
const FIXTURE_WRITE_UUID := "c00d0002-9870-40b5-991a-55afe3cc0001"
const DISPLAY_BYTES := 32
const HEART_RATE_SERVICE := "0000180d-0000-1000-8000-00805f9b34fb"
const HEART_RATE_MEASUREMENT := "00002a37-0000-1000-8000-00805f9b34fb"

@onready var panel: Label3D = $Origin/Camera/Panel
@onready var heart_monitor := $MonitorViewport/HeartMonitor
@onready var heart_panel: MeshInstance3D = $Origin/Camera/HeartPanel

enum HeartFlow { IDLE, FIND, START, RESCAN }

var host: Object
var ble: Object
var native_available := false
var permission := "unavailable"
var session_open := false
var lifecycle_pending := false
var operation := ""
var request_id := 0
var action_index := 0
var peer_index := 0
var characteristic_index := 0
var advertisements: Dictionary = {}
var characteristics: Array[Dictionary] = []
var connected_peer := ""
var connection_generation := ""
var database_generation := ""
var connecting_peer := ""
var scan_membership := ""
var early_scan_ends: Dictionary = {}
var early_advertisements: Dictionary = {}
var early_link_ends: Dictionary = {}
var early_database_changes: Dictionary = {}
var subscription: Dictionary = {}
var subscription_number := 0
var subscription_terminal := ""
var notifications := 0
var drops := 0
var spent := 0.0
var last_value := PackedByteArray()
var status := "Initializing"
var heart_flow := HeartFlow.IDLE
var diagnostics := false
var awaiting_nearby := false
var monitor_notice := ""

func _ready() -> void:
	var xr := XRServer.find_interface("OpenXR")
	if xr != null and xr.is_initialized():
		get_viewport().use_xr = true
	if Engine.has_singleton("UbmAndroidHost"):
		host = Engine.get_singleton("UbmAndroidHost")
	if host != null and ClassDB.class_exists("UbmBle"):
		ble = ClassDB.instantiate("UbmBle")
		add_child(ble)
		status = "Find heart sensors to begin."
	else:
		status = "The Android BLE add-on is unavailable."
	_refresh_host()
	_refresh_panel()

func _process(delta: float) -> void:
	if ble != null:
		for message: Dictionary in ble.poll():
			_message(message)
	spent += delta
	if spent >= 0.2:
		spent = 0.0
		_refresh_host()
		_continue_after_permission()
		_refresh_panel()

func _refresh_host() -> void:
	if host != null:
		native_available = host.native_ready()
		permission = str(host.ble_permission_state()) if native_available else "unavailable"

func _unhandled_key_input(event: InputEvent) -> void:
	if not event.is_pressed() or event.is_echo():
		return
	if event.is_action("ui_focus_next"):
		_set_diagnostics(not diagnostics)
	elif event.is_action("ui_left") and diagnostics:
		_controller_pressed(&"qualification_previous")
	elif event.is_action("ui_right"):
		_controller_pressed(&"qualification_next")
	elif event.is_action("ui_accept"):
		_controller_pressed(&"qualification_run" if diagnostics else &"qualification_previous")

func _controller_pressed(button: StringName) -> void:
	if diagnostics:
		match button:
			&"qualification_previous": _move(-1)
			&"qualification_next": _move(1)
			&"qualification_run": _execute()
	else:
		match button:
			&"qualification_previous": _guided_primary()
			&"qualification_next": _guided_secondary()
			&"qualification_run": _set_diagnostics(true)

func _set_diagnostics(enabled: bool) -> void:
	diagnostics = enabled
	if enabled:
		action_index = ACTIONS.find("Back to heart monitor")
	_refresh_panel()

func _guided_action() -> String:
	if not native_available or awaiting_nearby or lifecycle_pending or not operation.is_empty():
		return ""
	if _is_heart_selector(subscription.get("selector", {})):
		return "Stop heart monitor"
	if not subscription.is_empty():
		return ""
	if session_open and (not connected_peer.is_empty() or not advertisements.is_empty()):
		return "Start heart monitor"
	return "Find heart sensors" if scan_membership.is_empty() else ""

func _guided_primary() -> void:
	var action := _guided_action()
	if not action.is_empty():
		action_index = ACTIONS.find(action)
		_execute()

func _sensor_choice() -> String:
	if _guided_action() != "Start heart monitor":
		return ""
	if connected_peer.is_empty() and advertisements.size() > 1:
		return "Next sensor"
	if scan_membership.is_empty():
		return "Scan again" if connected_peer.is_empty() else "Find another sensor"
	return ""

func _guided_secondary() -> void:
	match _sensor_choice():
		"Next sensor":
			peer_index = (peer_index + 1) % advertisements.size()
		"Scan again":
			_find_heart_sensors()
		"Find another sensor":
			if _request_link("connection.disconnect"):
				heart_flow = HeartFlow.RESCAN
	_refresh_panel()

func _move(offset: int) -> void:
	action_index = posmod(action_index + offset, ACTIONS.size())
	_refresh_panel()

func _execute() -> void:
	if ACTIONS[action_index] == "Back to heart monitor":
		_set_diagnostics(false)
		return
	if not native_available or lifecycle_pending:
		return
	if ACTIONS[action_index] == "Cancel pending operation":
		if operation.is_empty() or operation == "scan.stop":
			status = "No cancellable operation is pending."
		else:
			if ble.cancel(request_id) > 0:
				heart_flow = HeartFlow.IDLE
				status = "Cancellation requested."
			else:
				status = "Cancellation was refused."
		_refresh_panel()
		return
	if not operation.is_empty():
		return
	match ACTIONS[action_index]:
		"Find heart sensors":
			_find_heart_sensors()
		"Start heart monitor":
			if not session_open or (connected_peer.is_empty() and advertisements.is_empty()):
				status = "Find and select a heart sensor first."
			elif not subscription.is_empty():
				status = "Stop the current subscription before starting another."
			elif not connected_peer.is_empty() and not advertisements.is_empty() and advertisements.keys()[peer_index] != connected_peer:
				status = "Disconnect before switching sensors."
			else:
				heart_flow = HeartFlow.START
				_continue_heart_start()
		"Stop heart monitor":
			if _is_heart_selector(subscription.get("selector", {})):
				_request("gatt.unsubscribe", subscription.duplicate())
			else:
				status = "The heart monitor is not running."
		"Request Nearby devices permission":
			_request_permission()
		"Open BLE session":
			if not session_open:
				_open()
		"Close BLE session":
			if session_open:
				lifecycle_pending = ble.close()
				status = "Closing BLE session." if lifecycle_pending else "The native host refused to close."
		"Next peer":
			if not advertisements.is_empty():
				peer_index = (peer_index + 1) % advertisements.size()
		"Next characteristic":
			if not characteristics.is_empty():
				characteristic_index = (characteristic_index + 1) % characteristics.size()
		_:
			if not session_open:
				status = "Open the BLE session first."
				return
			_execute_ble(ACTIONS[action_index])
	_refresh_panel()

func _execute_ble(action: String) -> void:
	match action:
		"Start scan":
			if scan_membership.is_empty():
				_start_scan([])
		"Stop scan":
			if not scan_membership.is_empty():
				_request("scan.stop", {"operationId": scan_membership})
		"Connect":
			if connected_peer.is_empty() and not advertisements.is_empty():
				_connect_selected()
		"Discover GATT", "Disconnect":
			if not connected_peer.is_empty():
				var op := "gatt.discover" if action == "Discover GATT" else "connection.disconnect"
				_request_link(op)
		_:
			_characteristic_action(action)

func _request_permission() -> void:
	status = "Allow Nearby devices on the headset." if host.request_ble_permissions() else "Could not request permission."

func _find_heart_sensors() -> void:
	_refresh_host()
	if permission != "granted":
		awaiting_nearby = host.request_ble_permissions()
		monitor_notice = "" if awaiting_nearby else "Could not open Nearby devices permissions."
	elif not scan_membership.is_empty():
		status = "A scan is already in progress."
	elif session_open:
		_start_scan([HEART_RATE_SERVICE])
	else:
		heart_flow = HeartFlow.FIND
		_open()

func _continue_after_permission() -> void:
	if not awaiting_nearby or permission == "requesting":
		return
	awaiting_nearby = false
	if permission == "granted":
		_find_heart_sensors()
	else:
		monitor_notice = "Allow Nearby devices to find your sensor."

func _open() -> void:
	lifecycle_pending = ble.open()
	status = "Opening BLE session." if lifecycle_pending else "The native host refused to open."
	if not lifecycle_pending:
		heart_flow = HeartFlow.IDLE
		monitor_notice = "Could not open Bluetooth. Try again."

func _start_scan(services: Array) -> void:
	advertisements.clear()
	early_advertisements.clear()
	peer_index = 0
	_request("scan.start", {"serviceUuids": services, "duplicatePolicy": "all", "lifetimeMs": 12000})

func _connect_selected() -> bool:
	connecting_peer = advertisements.keys()[peer_index]
	if _request("connection.connect", {"peerId": connecting_peer, "lease": "quest-harness", "intent": "direct"}):
		return true
	connecting_peer = ""
	return false

func _request_link(op: String) -> bool:
	return _request(op, {"peerId": connected_peer, "lease": "quest-harness"})

func _continue_heart_start() -> void:
	var admitted := false
	if not scan_membership.is_empty():
		admitted = _request("scan.stop", {"operationId": scan_membership})
	elif connected_peer.is_empty() and not advertisements.is_empty():
		admitted = _connect_selected()
	elif not connected_peer.is_empty():
		if database_generation.is_empty():
			admitted = _request_link("gatt.discover")
		else:
			heart_flow = HeartFlow.IDLE
			for choice in characteristics:
				if _is_heart_selector(choice.selector):
					_subscribe(choice.selector)
					return
			status = "This sensor has no Heart Rate Measurement characteristic."
			monitor_notice = "This sensor does not provide heart rate."
	if not admitted:
		heart_flow = HeartFlow.IDLE

func _is_heart_selector(selector: Dictionary) -> bool:
	return selector.get("serviceUuid") == HEART_RATE_SERVICE and selector.get("characteristicUuid") == HEART_RATE_MEASUREMENT

func _subscribe(selector: Dictionary) -> void:
	subscription_number += 1
	var args := {"peerId": connected_peer, "selector": selector, "consumer": "quest-harness-%d" % subscription_number}
	subscription_terminal = ""
	subscription = args.duplicate()
	if not _request("gatt.subscribe", args):
		subscription = {}

func _characteristic_action(action: String) -> void:
	if connected_peer.is_empty() or characteristics.is_empty():
		status = "Connect and discover a GATT database first."
		return
	var choice := characteristics[characteristic_index]
	var args := {"peerId": connected_peer, "selector": choice.selector}
	match action:
		"Read":
			_request("gatt.read", args)
		"Write fixture bytes":
			if _fixture_write_uuid() != choice.selector.characteristicUuid:
				status = "Select the fixture's configured writable characteristic."
				return
			var properties: int = choice.properties
			if properties & WRITE_WITH_RESPONSE:
				args["mode"] = "with-response"
			elif properties & WRITE_WITHOUT_RESPONSE:
				args["mode"] = "without-response"
			else:
				status = "The fixture characteristic is not writable."
				return
			_request("gatt.write", args, PackedByteArray([0, 128, 255]))
		"Subscribe":
			if subscription.is_empty():
				_subscribe(choice.selector)
		"Unsubscribe":
			if not subscription.is_empty():
				_request("gatt.unsubscribe", subscription.duplicate())

func _fixture_write_uuid() -> String:
	for argument in OS.get_cmdline_user_args():
		if argument.begins_with("--fixture-write-uuid="):
			return argument.trim_prefix("--fixture-write-uuid=").to_lower()
	return FIXTURE_WRITE_UUID

func _request(op: String, args: Dictionary, bytes: Variant = null) -> bool:
	args["budgetMs"] = 12000
	var encoded_args := JSON.stringify(args)
	if op == "scan.stop":
		request_id = ble.request(op, encoded_args)
	elif bytes == null:
		request_id = ble.request_cancellable(op, encoded_args)
	else:
		request_id = ble.request_bytes(op, encoded_args, bytes)
	if request_id <= 0:
		status = "The native owner refused " + op
		monitor_notice = "Bluetooth could not start that action. Try again."
		return false
	monitor_notice = ""
	operation = op
	status = "Waiting for " + op
	return true

func _message(message: Dictionary) -> void:
	var kind: String = message.get("kind", "")
	if kind == "event" and message.get("record_type", "") == "value":
		var bytes: PackedByteArray = message.get("value", PackedByteArray())
		_accept_notification(bytes)
		if heart_monitor.streaming:
			_accept_heart_notification(_decode_record(message).get("consumer"), bytes)
		return
	match kind:
		"opened":
			session_open = true
			lifecycle_pending = false
			status = "BLE session opened."
			if heart_flow == HeartFlow.FIND:
				heart_flow = HeartFlow.IDLE
				_start_scan([HEART_RATE_SERVICE])
		"closed":
			session_open = false
			lifecycle_pending = false
			scan_membership = ""
			early_advertisements.clear()
			_reset_link()
			status = "BLE session released."
		"error":
			lifecycle_pending = false
			heart_flow = HeartFlow.IDLE
			monitor_notice = "Bluetooth reported a problem. Try again."
			status = "Host: " + str(message.get("json", "native error"))
		"reply":
			if message.get("id", 0) == request_id:
				_reply(_decode_record(message), message.get("value", PackedByteArray()))
		"event":
			_event(_decode_record(message), message.get("value", PackedByteArray()))

func _decode_record(message: Dictionary) -> Dictionary:
	var decoded: Variant = JSON.parse_string(message.get("json", "{}"))
	return decoded if decoded is Dictionary else {}

func _reply(envelope: Dictionary, bytes: PackedByteArray) -> void:
	var completed := operation
	operation = ""
	if not envelope.get("ok", false):
		heart_flow = HeartFlow.IDLE
		match completed:
			"scan.start":
				early_scan_ends.clear()
				early_advertisements.clear()
				monitor_notice = "Could not scan. Check Bluetooth and try again."
			"connection.connect":
				_reset_link()
				monitor_notice = "Could not connect. Wake the strap and try again."
			"gatt.discover":
				early_database_changes.clear()
				monitor_notice = "Could not read sensor services. Try again."
			"gatt.subscribe":
				_clear_subscription()
				monitor_notice = "Could not start the heart stream. Try again."
			"gatt.unsubscribe":
				monitor_notice = "Could not stop the heart stream. Try again."
			_:
				monitor_notice = "Bluetooth could not finish that action."
		status = "%s: %s" % [completed, str(envelope.get("error", "invalid reply"))]
		return
	var result: Dictionary = envelope.get("value", {})
	status = completed + " completed"
	match completed:
		"scan.start":
			scan_membership = result.operationId
			if early_advertisements.has(scan_membership):
				advertisements = early_advertisements[scan_membership]
			early_advertisements.clear()
			if early_scan_ends.has(scan_membership):
				_end_scan(early_scan_ends[scan_membership])
			early_scan_ends.clear()
		"scan.stop": scan_membership = ""
		"connection.connect":
			connected_peer = connecting_peer
			connection_generation = result.connectionGeneration
			connecting_peer = ""
			if early_link_ends.has(connection_generation):
				_end_link(early_link_ends[connection_generation])
			early_link_ends.clear()
		"connection.disconnect":
			if result.get("state", "") == "release-failed":
				heart_flow = HeartFlow.IDLE
				monitor_notice = "Could not disconnect. Try again."
				status = "Disconnect retained cleanup: " + str(result)
			else:
				var find_again := heart_flow == HeartFlow.RESCAN
				_reset_link()
				if find_again:
					_find_heart_sensors()
		"gatt.discover":
			var discovered: String = result.databaseGeneration
			var invalidated := early_database_changes.has(discovered)
			early_database_changes.clear()
			if connected_peer.is_empty() or connection_generation != result.connectionGeneration:
				heart_flow = HeartFlow.IDLE
				status = "Link ended before discovery could be used."
				monitor_notice = "Sensor disconnected. Try starting again."
				return
			if invalidated:
				heart_flow = HeartFlow.IDLE
				status = "GATT database changed. Discover again."
				monitor_notice = "Sensor changed. Try starting again."
				return
			database_generation = discovered
			characteristics.clear()
			characteristic_index = 0
			for service: Dictionary in result.services:
				for item: Dictionary in service.characteristics:
					characteristics.append({"selector": {
						"serviceUuid": service.uuid, "serviceOccurrence": int(service.occurrence),
						"characteristicUuid": item.uuid, "characteristicOccurrence": int(item.occurrence),
					}, "properties": int(item.properties)})
		"gatt.read":
			last_value = bytes
		"gatt.subscribe":
			if not subscription_terminal.is_empty():
				status = subscription_terminal
			elif _is_heart_selector(subscription.get("selector", {})):
				heart_monitor.begin()
				action_index = ACTIONS.find("Stop heart monitor")
				status = "Heart monitor started."
		"gatt.unsubscribe":
			if result.get("state", "") == "release-failed":
				status = "Unsubscribe retained cleanup: " + str(result)
				monitor_notice = "Could not stop the heart stream. Try again."
			else:
				if _is_heart_selector(subscription.get("selector", {})):
					action_index = ACTIONS.find("Start heart monitor")
					status = "Heart monitor stopped."
				_clear_subscription()
	if heart_flow == HeartFlow.START and completed in ["scan.stop", "connection.connect", "gatt.discover"]:
		_continue_heart_start()

func _event(record: Dictionary, bytes: PackedByteArray) -> void:
	match record.get("t", ""):
		"adv":
			var membership: String = record.operationId
			if membership == scan_membership:
				_remember_peer(advertisements, record)
			elif operation == "scan.start":
				if not early_advertisements.has(membership) and early_advertisements.size() < 4:
					early_advertisements[membership] = {}
				if early_advertisements.has(membership):
					_remember_peer(early_advertisements[membership], record)
		"scan-end":
			var membership: String = record.operationId
			var reason := str(record.get("reason", "unknown"))
			if membership == scan_membership:
				_end_scan(reason)
			elif operation == "scan.start":
				early_scan_ends[membership] = reason
		"value":
			_accept_notification(bytes)
			if heart_monitor.streaming:
				_accept_heart_notification(record.get("consumer"), bytes)
		"stream-end":
			if not subscription.is_empty() and record.get("consumer") == subscription["consumer"]:
				drops += int(record.get("droppedItems", 0))
				subscription_terminal = "Subscription ended: " + str(record.get("reason", "unknown"))
				if record.has("error"):
					subscription_terminal += " · " + str(record.error)
				heart_monitor.end()
				monitor_notice = "The sensor stream ended. Press A to release it."
				status = subscription_terminal
		"ingress-drop":
			drops += int(record.get("count", 0))
		"link":
			var reason := str(record.get("reason", "unknown"))
			if _current_link(record):
				_end_link(reason)
			elif operation == "connection.connect" and record.get("peerId") == connecting_peer:
				early_link_ends[record.connectionGeneration] = reason
		"db-changed":
			if _current_link(record):
				var changed: String = record.databaseGeneration
				if operation == "gatt.discover":
					early_database_changes[changed] = true
				if changed == database_generation:
					_clear_database()
					status = "GATT database changed. Discover again."

func _remember_peer(peers: Dictionary, record: Dictionary) -> void:
	var peer: String = record.peerId
	if (peers.has(peer) or peers.size() < MAX_PEERS) and record.get("connectable") != false:
		if not record.get("localName") and peers.has(peer):
			record["localName"] = peers[peer].get("localName")
		peers[peer] = record

func _end_scan(reason: String) -> void:
	scan_membership = ""
	status = "Scan ended: " + reason
	if advertisements.is_empty():
		monitor_notice = "No sensors found. Wear or wake the strap and try again."

func _end_link(reason: String) -> void:
	var changing_sensor := heart_flow == HeartFlow.RESCAN and operation == "connection.disconnect"
	_reset_link()
	if changing_sensor:
		heart_flow = HeartFlow.RESCAN
	else:
		monitor_notice = "Sensor disconnected."
	status = "Link ended: " + reason

func _accept_notification(bytes: PackedByteArray) -> void:
	notifications += 1
	last_value = bytes

func _accept_heart_notification(consumer: Variant, bytes: PackedByteArray) -> void:
	if consumer is String and consumer == subscription.get("consumer"):
		heart_monitor.accept(ble.decode_heart_rate(bytes), Time.get_ticks_msec() / 1000.0)

func _current_link(record: Dictionary) -> bool:
	return not connected_peer.is_empty() and connected_peer == record.get("peerId") \
		and connection_generation == record.get("connectionGeneration")

func _reset_link() -> void:
	heart_flow = HeartFlow.IDLE
	connected_peer = ""
	connection_generation = ""
	connecting_peer = ""
	early_link_ends.clear()
	early_database_changes.clear()
	_clear_database()

func _clear_database() -> void:
	database_generation = ""
	characteristics.clear()
	_clear_subscription()

func _clear_subscription() -> void:
	heart_monitor.end()
	subscription = {}
	subscription_terminal = ""

func _refresh_panel() -> void:
	panel.visible = diagnostics
	heart_panel.visible = not diagnostics
	if not diagnostics:
		_show_monitor_controls()
		return
	var peer_label := "—"
	if not advertisements.is_empty():
		var peer: Dictionary = advertisements.values()[peer_index]
		var rssi: Variant = peer.get("rssi")
		var signal_label := "%d dBm" % rssi if rssi is float or rssi is int else "RSSI unavailable"
		peer_label = "%s (%d of %d, %s)" % [
			peer.localName if peer.get("localName") else "Unnamed peripheral",
			peer_index + 1, advertisements.size(), signal_label,
		]
	var characteristic_label := "—"
	if not characteristics.is_empty():
		characteristic_label = "%s (%d of %d)" % [
			characteristics[characteristic_index].selector.characteristicUuid,
			characteristic_index + 1, characteristics.size(),
		]
	var link_label := "Disconnected"
	if not connected_peer.is_empty():
		var connected_name: Variant = advertisements.get(connected_peer, {}).get("localName")
		link_label = str(connected_name) if connected_name else "Connected"
	panel.text = "\n".join([
		"UBM Quest BLE",
		"A / B to choose · Right stick to run",
		"[%s]" % ACTIONS[action_index],
		"Nearby %s · %s" % [permission, "Scanning" if not scan_membership.is_empty() else "Ready"],
		"Peer   " + peer_label,
		"Link   " + link_label,
		"Notifications %d · Reported drops %d" % [notifications, drops],
	])
	if ACTIONS[action_index] in ["Discover GATT", "Next characteristic", "Read", "Write fixture bytes", "Subscribe", "Unsubscribe"]:
		panel.text += "\nGATT  " + characteristic_label + "\nLast bytes  " + last_value.slice(0, DISPLAY_BYTES).hex_encode()
	panel.text += "\n" + status.left(105)

func _show_monitor_controls() -> void:
	var action := _guided_action()
	var secondary := _sensor_choice()
	var heading := "Heart monitor"
	var device := ""
	var detail := monitor_notice
	if not connected_peer.is_empty():
		var linked_name: Variant = advertisements.get(connected_peer, {}).get("localName")
		device = str(linked_name) if linked_name else "Heart rate sensor"
	elif not advertisements.is_empty():
		var selected: Dictionary = advertisements.values()[peer_index]
		device = str(selected.get("localName")) if selected.get("localName") else "Unnamed heart sensor"
		if advertisements.size() > 1:
			device += "  %d/%d" % [peer_index + 1, advertisements.size()]
	var caption := ""
	if not native_available:
		heading = "Bluetooth unavailable"
	elif awaiting_nearby:
		heading = "Allow Nearby devices"
		caption = "Accept the headset permission prompt."
	elif lifecycle_pending:
		heading = "Opening Bluetooth" if not session_open else "Closing Bluetooth"
	elif operation == "scan.start" or (action.is_empty() and not scan_membership.is_empty()):
		heading = "Looking for sensors"
		caption = "Keep the strap on and within range."
	elif operation in ["scan.stop", "connection.connect", "gatt.discover", "gatt.subscribe"]:
		heading = "Starting monitor"
	elif operation == "gatt.unsubscribe":
		heading = "Stopping monitor"
	elif operation == "connection.disconnect":
		heading = "Disconnecting sensor"
	elif action == "Stop heart monitor":
		heading = "Monitoring" if heart_monitor.streaming else "Stream ended"
		action = "Stop" if heart_monitor.streaming else "Release sensor"
	elif action == "Start heart monitor":
		heading = "Sensor ready"
		action = "Start"
		if not connected_peer.is_empty():
			heading = "Monitor stopped"
			action = "Start again"
	elif action == "Find heart sensors":
		action = "Find sensors"
		caption = "Wear your strap, then find it here."
	heart_monitor.set_controls(heading, device, action, secondary, detail if not detail.is_empty() else caption)
