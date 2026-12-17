@tool
extends EditorPlugin

var android_export := AndroidExport.new()

func _enter_tree() -> void:
	add_export_plugin(android_export)

func _exit_tree() -> void:
	remove_export_plugin(android_export)

class AndroidExport extends EditorExportPlugin:
	func _get_name() -> String:
		return "UBM Quest Qualification Permissions"

	func _supports_platform(platform: EditorExportPlatform) -> bool:
		return platform is EditorExportPlatformAndroid

	func _get_android_manifest_element_contents(_platform: EditorExportPlatform, _debug: bool) -> String:
		return """
			<uses-feature android:name="android.hardware.bluetooth_le" android:required="false" />
			<uses-permission android:name="android.permission.BLUETOOTH_SCAN" android:usesPermissionFlags="neverForLocation" />
			<uses-permission android:name="android.permission.BLUETOOTH_CONNECT" />
		"""
