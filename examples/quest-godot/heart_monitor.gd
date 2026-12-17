extends Control

const WINDOW_SECONDS := 30.0
const MAX_POINTS := 512
const BACKGROUND := Color("#121e2b")
const GRID := Color("#2d4051")
const TEXT := Color("#f2f7fa")
const MUTED := Color("#afc3cf")
const HR := Color("#ff917f")
const RR := Color("#74e6cd")
const BUTTON_TEXT := Color("#0e2330")
const CHART_X := 389.0

@onready var plate := StyleBoxFlat.new()
@onready var button_plate := StyleBoxFlat.new()

var streaming := false
var heart_rate: Array[Vector2] = []
var intervals: Array[Vector2] = []
var last_packet := -INF
var last_point := -INF
var frozen_at := 0.0
var contact := ""
var invalid_packets := 0
var heading := "Heart monitor"
var sensor := ""
var primary := ""
var secondary := ""
var hint := ""

func _ready() -> void:
	plate.bg_color = BACKGROUND
	plate.border_color = GRID
	plate.set_border_width_all(2)
	plate.set_corner_radius_all(28)
	button_plate.bg_color = RR
	button_plate.set_corner_radius_all(18)

func set_controls(title: String, device: String, action: String, alternative: String, explanation: String) -> void:
	heading = title
	sensor = device
	primary = action
	secondary = alternative
	hint = explanation
	queue_redraw()

func begin() -> void:
	heart_rate.clear()
	intervals.clear()
	last_packet = -INF
	last_point = -INF
	contact = ""
	invalid_packets = 0
	streaming = true

func end() -> void:
	if streaming:
		frozen_at = _now()
		streaming = false

func accept(measurement: Dictionary, at: float) -> void:
	if not streaming:
		return
	if measurement.has("error"):
		invalid_packets += 1
		return
	last_packet = at
	contact = measurement.contact
	if contact == "not-detected":
		return
	last_point = at
	heart_rate.append(Vector2(at, measurement.bpm))
	var rr: PackedFloat64Array = measurement.rr_ms
	var beat_at := at
	for index in range(1, rr.size()):
		beat_at -= rr[index] / 1000.0
	var previous: float = intervals.back().x if not intervals.is_empty() else -INF
	for index in range(rr.size()):
		if index > 0:
			beat_at += rr[index] / 1000.0
		if rr[index] > 0.0:
			intervals.append(Vector2(clampf(beat_at, previous, at), rr[index]))
	_prune(heart_rate, at)
	_prune(intervals, at)

func _prune(series: Array[Vector2], at: float) -> void:
	while not series.is_empty() and (series[0].x < at - WINDOW_SECONDS or series.size() > MAX_POINTS):
		series.pop_front()

func _now() -> float:
	return Time.get_ticks_msec() / 1000.0

func _draw() -> void:
	_draw_controls()
	draw_set_transform(Vector2(CHART_X, 0.0))
	draw_style_box(plate, Rect2(0, 0, 720, 520))
	var now := _now() if streaming else frozen_at
	var signal_state := "Stopped" if last_packet != -INF else "Ready"
	if streaming:
		if now - last_packet > 3.0:
			signal_state = "Waiting for sensor"
		elif contact == "not-detected":
			signal_state = "No strap contact"
		else:
			signal_state = "Live"
	_label(Vector2(28, 50), "Heart monitor", 30, TEXT)
	_label(Vector2(470, 49), signal_state, 22, RR if signal_state == "Live" else MUTED)
	_label(Vector2(28, 82), "Last 30 seconds", 21, MUTED)
	if invalid_packets > 0:
		_label(Vector2(470, 82), "%d invalid packets" % invalid_packets, 18, MUTED)
	var display_current := (not streaming or signal_state == "Live") and now - last_point <= 3.0
	_chart(heart_rate, Rect2(91, 150, 588, 117), now, Vector2(50, 120), "Heart rate", "bpm", HR, display_current)
	_chart(intervals, Rect2(91, 339, 588, 117), now, Vector2(450, 1200), "RR interval", "ms", RR, display_current)
	_label(Vector2(91, 493), "30 s ago", 20, MUTED)
	_label(Vector2(621, 493), "Stopped" if not streaming and last_packet != -INF else "Now", 20, MUTED)
	draw_set_transform(Vector2.ZERO)

func _draw_controls() -> void:
	draw_style_box(plate, Rect2(0, 0, 361, 520))
	_label(Vector2(28, 56), "Sensor controls", 22, MUTED)
	_label(Vector2(28, 116), heading, 28, TEXT, 306)
	if not sensor.is_empty():
		_label(Vector2(28, 160), sensor, 22, MUTED, 306)
	var y := 198.0
	var line := ""
	for word in hint.split(" ", false):
		var next := word if line.is_empty() else line + " " + word
		if ThemeDB.fallback_font.get_string_size(next, HORIZONTAL_ALIGNMENT_LEFT, -1, 22).x > 302.0:
			_label(Vector2(28, y), line, 22, MUTED)
			line = word
			y += 29.0
		else:
			line = next
	if not line.is_empty():
		_label(Vector2(28, y), line, 22, MUTED)
	if not primary.is_empty():
		draw_style_box(button_plate, Rect2(28, 286, 305, 70))
		draw_circle(Vector2(63, 321), 19, BUTTON_TEXT, true, -1.0, true)
		_label(Vector2(55, 329), "A", 22, RR)
		_label(Vector2(96, 330), primary, 26, BUTTON_TEXT, 220)
	if not secondary.is_empty():
		draw_arc(Vector2(52, 397), 16, 0.0, TAU, 36, MUTED, 2.0, true)
		_label(Vector2(46, 404), "B", 19, TEXT)
		_label(Vector2(83, 404), secondary, 22, TEXT, 244)
	draw_line(Vector2(28, 453), Vector2(333, 453), GRID, 1)
	_label(Vector2(28, 489), "Click stick   ·   BLE diagnostics", 19, MUTED)

func _chart(series: Array[Vector2], area: Rect2, now: float, limits: Vector2, title: String,
		unit: String, ink: Color, show_value: bool) -> void:
	var floor_time := now - WINDOW_SECONDS
	for point in series:
		if point.x >= floor_time:
			limits.x = minf(limits.x, floorf(point.y))
			limits.y = maxf(limits.y, ceilf(point.y))
	_label(Vector2(28, area.position.y - 19), title, 25, TEXT)
	var latest := "—"
	if show_value and not series.is_empty() and now - series.back().x <= 3.0:
		latest = "%d" % roundi(series.back().y)
	_label(Vector2(544, area.position.y - 19), latest + " " + unit, 25, ink)
	draw_rect(area, Color("#0d1824"))
	for i in range(7):
		var x := area.position.x + area.size.x * i / 6.0
		draw_line(Vector2(x, area.position.y), Vector2(x, area.end.y), GRID, 1)
	for i in range(3):
		var y := area.position.y + area.size.y * i / 2.0
		draw_line(Vector2(area.position.x, y), Vector2(area.end.x, y), GRID, 1)
	_label(Vector2(28, area.position.y + 8), "%d" % int(limits.y), 17, MUTED)
	_label(Vector2(28, area.end.y), "%d" % int(limits.x), 17, MUTED)
	var previous := Vector2.ZERO
	var previous_time := -INF
	for point in series:
		if point.x < floor_time:
			continue
		var x := area.position.x + area.size.x * clampf((point.x - floor_time) / WINDOW_SECONDS, 0.0, 1.0)
		var y := area.end.y - area.size.y * inverse_lerp(limits.x, limits.y, point.y)
		var position_on_chart := Vector2(x, y)
		if point.x - previous_time <= 3.0:
			draw_line(previous, position_on_chart, ink, 3, true)
		draw_circle(position_on_chart, 3.2, ink, true, -1.0, true)
		previous = position_on_chart
		previous_time = point.x

func _label(at: Vector2, text: String, size_px: int, ink: Color, width := -1) -> void:
	draw_string(ThemeDB.fallback_font, at, text, HORIZONTAL_ALIGNMENT_LEFT, width, size_px, ink)
