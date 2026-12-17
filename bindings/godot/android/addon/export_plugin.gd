@tool
extends EditorPlugin

var android_export := AndroidExport.new()

func _enter_tree() -> void:
	add_export_plugin(android_export)

func _exit_tree() -> void:
	remove_export_plugin(android_export)

class AndroidExport extends EditorExportPlugin:
	func _get_name() -> String:
		return "UBM Quest"

	func _supports_platform(platform: EditorExportPlatform) -> bool:
		return platform is EditorExportPlatformAndroid

	func _get_android_libraries(_platform: EditorExportPlatform, debug: bool) -> PackedStringArray:
		var mode := "debug" if debug else "release"
		var prefix := "ubm_quest/bin/%s/" % mode
		return PackedStringArray([
			prefix + "ubm-godot-android.aar",
			prefix + "ubm-android-runtime.aar",
		])

	func _get_android_dependencies(_platform: EditorExportPlatform, _debug: bool) -> PackedStringArray:
		# Flat-file AARs do not carry a Gradle dependency graph.
		return PackedStringArray([
			"androidx.core:core:1.13.1",
			"org.jetbrains.kotlin:kotlin-stdlib:2.1.20",
		])
