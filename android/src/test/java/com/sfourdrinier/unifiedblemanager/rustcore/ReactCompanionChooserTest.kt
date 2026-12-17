// android/src/test/java/com/sfourdrinier/unifiedblemanager/rustcore/ReactCompanionChooserTest.kt

package com.sfourdrinier.unifiedblemanager.rustcore

import android.app.Activity
import android.bluetooth.BluetoothAdapter
import android.bluetooth.BluetoothDevice
import android.bluetooth.BluetoothGatt
import android.bluetooth.BluetoothGattCallback
import android.bluetooth.BluetoothManager
import android.bluetooth.le.ScanFilter
import android.companion.AssociationInfo
import android.companion.AssociationRequest
import android.companion.BluetoothDeviceFilter
import android.companion.BluetoothLeDeviceFilter
import android.companion.CompanionDeviceManager
import android.content.Context
import android.content.Intent
import android.content.IntentSender
import android.net.MacAddress
import android.os.Build
import com.facebook.react.bridge.ReactApplicationContext
import com.sfourdrinier.unifiedblemanager.radio.OwnedAndroidGattRadio
import java.util.regex.Pattern
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test
import org.mockito.ArgumentCaptor
import org.mockito.ArgumentMatchers.any
import org.mockito.ArgumentMatchers.anyBoolean
import org.mockito.ArgumentMatchers.anyInt
import org.mockito.ArgumentMatchers.eq
import org.mockito.Mockito.doAnswer
import org.mockito.Mockito.doReturn
import org.mockito.Mockito.mock
import org.mockito.Mockito.mockConstruction
import org.mockito.Mockito.never
import org.mockito.Mockito.verify

/**
 * Finding 222: the companion chooser built the CLASSIC
 * `BluetoothDeviceFilter`, so a BLE-only peripheral (Polar H10) never
 * appeared in the system dialog. The association request must carry an LE
 * filter with the requested name pattern, and `setSingleDevice` only when a
 * name scopes the request (unscoped + single-device offers an arbitrary
 * device, which is how the wrong association happened).
 */
class ReactCompanionChooserTest {
  @Test
  fun replacementActivityDoesNotConsumeThePreviousChooserResult() = withAssociationRequestBuilders {
    val sender = mock(IntentSender::class.java)
    val first = chooserFixture()
    val second = chooserFixture()
    val firstCodes = mutableListOf<Int>()
    val secondCodes = mutableListOf<Int>()
    captureLaunchCodes(first.activity, firstCodes)
    captureLaunchCodes(second.activity, secondCodes)
    first.associate().onAssociationPending(sender)
    first.chooser.detach()
    val currentResults = mutableListOf<Result<CompanionAssociation>>()
    second.associate(currentResults).onAssociationPending(sender)

    second.chooser.onActivityResult(second.activity, firstCodes.single(), Activity.RESULT_CANCELED, null)
    assertTrue(currentResults.isEmpty())
    second.chooser.onActivityResult(second.activity, secondCodes.single(), Activity.RESULT_CANCELED, null)
    assertEquals(1, currentResults.size)
  }

  @Test
  fun aQueuedLaunchCannotUseTheDetachedActivity() = withAssociationRequestBuilders {
    val ui = mutableListOf<() -> Unit>()
    val fixture = chooserFixture { ui.add(it) }
    val results = mutableListOf<Result<CompanionAssociation>>()
    fixture.associate(results).onAssociationPending(mock(IntentSender::class.java))

    fixture.chooser.detach()
    ui.forEach { it() }

    verify(fixture.activity, never()).startIntentSenderForResult(any(), anyInt(), any(), anyInt(), anyInt(), anyInt())
    assertEquals(RadioFailureKind.CANCELLED, (results.single().exceptionOrNull() as RadioPortFailure).kind)
  }

  @Test
  fun activityLaunchPermissionRefusalReachesTheOwnerAndDoesNotBlockRetry() = withAssociationRequestBuilders {
    val fixture = chooserFixture()
    val refusal = SecurityException("headset denied chooser launch")
    org.mockito.Mockito.doThrow(refusal).doNothing().`when`(fixture.activity)
      .startIntentSenderForResult(any(), anyInt(), any(), anyInt(), anyInt(), anyInt())
    val results = mutableListOf<Result<CompanionAssociation>>()
    val sender = mock(IntentSender::class.java)

    fixture.associate(results).onAssociationPending(sender)

    val failure = results.single().exceptionOrNull() as RadioPortFailure
    assertEquals(RadioFailureKind.PERMISSION_DENIED, failure.kind)
    assertEquals(refusal.message, failure.message)
    fixture.associate().onAssociationPending(sender)
    verify(fixture.activity, org.mockito.Mockito.times(2))
      .startIntentSenderForResult(any(), anyInt(), any(), anyInt(), anyInt(), anyInt())
  }

  private class ChooserFixture(runOnUiThread: (() -> Unit) -> Unit) {
    val activity: Activity = mock(Activity::class.java)
    private val manager: CompanionDeviceManager = mock(CompanionDeviceManager::class.java)
    private val context: Context = mock(Context::class.java)
    private lateinit var callback: CompanionDeviceManager.Callback
    val chooser = AndroidCompanionChooser(context, { activity }, runOnUiThread, 33) { true }

    init {
      doReturn(manager).`when`(context).getSystemService(Context.COMPANION_DEVICE_SERVICE)
      doAnswer { invocation -> callback = invocation.getArgument(1); null }.`when`(manager)
        .associate(any(AssociationRequest::class.java), any(CompanionDeviceManager.Callback::class.java), org.mockito.ArgumentMatchers.isNull())
    }

    fun associate(results: MutableList<Result<CompanionAssociation>> = mutableListOf()): CompanionDeviceManager.Callback {
      chooser.associate(null, null) { results.add(it) }
      return callback
    }
  }

  private fun chooserFixture(runOnUiThread: (() -> Unit) -> Unit = { it() }) = ChooserFixture(runOnUiThread)

  private fun captureLaunchCodes(activity: Activity, codes: MutableList<Int>) {
    doAnswer { invocation -> codes.add(invocation.getArgument(1)); null }.`when`(activity)
      .startIntentSenderForResult(any(), anyInt(), any(), anyInt(), anyInt(), anyInt())
  }

  private fun withAssociationRequestBuilders(test: () -> Unit) {
    mockConstruction(BluetoothLeDeviceFilter.Builder::class.java, { builder, _ ->
      doReturn(mock(BluetoothLeDeviceFilter::class.java)).`when`(builder).build()
    }).use {
      mockConstruction(AssociationRequest.Builder::class.java, { builder, _ ->
        doReturn(builder).`when`(builder).addDeviceFilter(any())
        doReturn(builder).`when`(builder).setSingleDevice(anyBoolean())
        doReturn(mock(AssociationRequest::class.java)).`when`(builder).build()
      }).use { test() }
    }
  }

  @Test
  fun selectedCompanionLowercaseMacOpensTheExactAndroidGattDevice() {
    val reactContext = mock(ReactApplicationContext::class.java)
    val manager = mock(CompanionDeviceManager::class.java)
    doReturn(manager).`when`(reactContext).getSystemService(Context.COMPANION_DEVICE_SERVICE)
    doReturn(mock(android.app.Activity::class.java)).`when`(reactContext).currentActivity
    mockConstruction(BluetoothLeDeviceFilter.Builder::class.java, { builder, _ ->
      doReturn(mock(BluetoothLeDeviceFilter::class.java)).`when`(builder).build()
    }).use {
      mockConstruction(AssociationRequest.Builder::class.java, { builder, _ ->
        doReturn(builder).`when`(builder).addDeviceFilter(any())
        doReturn(builder).`when`(builder).setSingleDevice(anyBoolean())
        doReturn(mock(AssociationRequest::class.java)).`when`(builder).build()
      }).use {
        val chooser = ReactCompanionChooser(reactContext, 33) { true }
        var selected: CompanionAssociation? = null
        chooser.associate(null, null) { selected = it.getOrThrow() }
        val callback = ArgumentCaptor.forClass(CompanionDeviceManager.Callback::class.java)
        verify(manager).associate(any(AssociationRequest::class.java), callback.capture(), org.mockito.ArgumentMatchers.isNull())
        val mac = mock(MacAddress::class.java)
        doReturn("dc:56:7b:d9:e8:a4").`when`(mac).toString()
        val info = mock(AssociationInfo::class.java)
        doReturn(10).`when`(info).id
        doReturn(mac).`when`(info).deviceMacAddress
        callback.value.onAssociationCreated(info)
        org.junit.Assert.assertEquals("dc:56:7b:d9:e8:a4", selected!!.peerId)

        val context = mock(Context::class.java)
        val bluetoothManager = mock(BluetoothManager::class.java)
        val adapter = mock(BluetoothAdapter::class.java)
        val device = mock(BluetoothDevice::class.java)
        val gatt = mock(BluetoothGatt::class.java)
        doReturn("DC:56:7B:D9:E8:A4").`when`(device).address
        doReturn(BluetoothDevice.BOND_BONDED).`when`(device).bondState
        doReturn(BluetoothDevice.DEVICE_TYPE_LE).`when`(device).type
        doReturn(bluetoothManager).`when`(context).getSystemService(Context.BLUETOOTH_SERVICE)
        doReturn(adapter).`when`(bluetoothManager).adapter
        doAnswer { invocation ->
          val address = invocation.getArgument<String>(0)
          require(address == "DC:56:7B:D9:E8:A4") { "Android rejected lowercase address" }
          device
        }.`when`(adapter).getRemoteDevice(any(String::class.java))
        doReturn(gatt).`when`(device).connectGatt(eq(context), eq(false), any(BluetoothGattCallback::class.java), eq(BluetoothDevice.TRANSPORT_LE))
        val radio = OwnedAndroidGattRadio(context, post = { action -> action(); true }, scheduleDelayed = { _, _ -> true })
        radio.connect(selected!!.peerId!!, false)
        org.junit.Assert.assertEquals("bonded", radio.securityState(selected!!.peerId!!).bond)
        org.junit.Assert.assertEquals(0L, radio.pair(selected!!.peerId!!, "le") { _, _ -> })
        verify(adapter, org.mockito.Mockito.times(3)).getRemoteDevice("DC:56:7B:D9:E8:A4")
      }
    }
  }

  @Test
  fun invalidSelectedAddressStillReportsAndroidAdapterRejection() {
    val context = mock(Context::class.java)
    val bluetoothManager = mock(BluetoothManager::class.java)
    val adapter = mock(BluetoothAdapter::class.java)
    doReturn(bluetoothManager).`when`(context).getSystemService(Context.BLUETOOTH_SERVICE)
    doReturn(adapter).`when`(bluetoothManager).adapter
    val rejection = IllegalArgumentException("invalid Bluetooth address")
    org.mockito.Mockito.doThrow(rejection).`when`(adapter).getRemoteDevice("NOT-A-MAC")
    val radio = OwnedAndroidGattRadio(context, post = { action -> action(); true }, scheduleDelayed = { _, _ -> true })

    val error = org.junit.Assert.assertThrows(IllegalStateException::class.java) {
      radio.connect("not-a-mac", false)
    }
    assertTrue(error.message!!.contains("Android rejected Bluetooth device not-a-mac"))
    org.junit.Assert.assertSame(rejection, error.cause)
    verify(adapter).getRemoteDevice("NOT-A-MAC")
  }

  @Test
  fun heldAndRefusedCancellationRetainsExactOwnerForRetry() {
    val context = mock(ReactApplicationContext::class.java)
    val queue = mutableListOf<Runnable>()
    org.mockito.Mockito.doAnswer { invocation -> queue.add(invocation.getArgument(0)); null }
      .`when`(context).runOnUiQueueThread(any(Runnable::class.java))
    val activity = mock(android.app.Activity::class.java)
    org.mockito.Mockito.doThrow(SecurityException("UI release refused")).doNothing()
      .`when`(activity).finishActivity(42)
    val chooser = ReactCompanionChooser(context, 33) { true }
    var completions = 0
    val callback: (Result<CompanionAssociation>) -> Unit = { completions++ }
    fun field(name: String, value: Any) {
      AndroidCompanionChooser::class.java.getDeclaredField(name).also { it.isAccessible = true }.set(chooser, value)
    }
    field("pending", callback)
    field("pendingActivity", activity)
    field("pendingRequestCode", 42)
    field("uiLaunched", true)
    assertTrue(chooser.cancelAssociation(callback))
    org.junit.Assert.assertEquals(0, completions)
    queue.removeAt(0).run()
    org.junit.Assert.assertEquals(0, completions)
    assertTrue(chooser.cancelAssociation(callback))
    queue.removeAt(0).run()
    org.junit.Assert.assertEquals(1, completions)
    verify(activity, org.mockito.Mockito.times(2)).finishActivity(42)
  }
  @Test
  fun synchronouslyRefusedAssociationDoesNotPoisonTheNextOwner() {
    val context = mock(ReactApplicationContext::class.java)
    val manager = mock(CompanionDeviceManager::class.java)
    org.mockito.Mockito.`when`(context.getSystemService(Context.COMPANION_DEVICE_SERVICE)).thenReturn(manager)
    org.mockito.Mockito.`when`(context.currentActivity).thenReturn(mock(android.app.Activity::class.java))
    mockConstruction(BluetoothLeDeviceFilter.Builder::class.java, { builder, _ ->
      org.mockito.Mockito.doReturn(mock(BluetoothLeDeviceFilter::class.java)).`when`(builder).build()
    }).use {
      mockConstruction(AssociationRequest.Builder::class.java, { builder, _ ->
        org.mockito.Mockito.doReturn(builder).`when`(builder).addDeviceFilter(any())
        org.mockito.Mockito.doReturn(builder).`when`(builder).setSingleDevice(anyBoolean())
        org.mockito.Mockito.doReturn(mock(AssociationRequest::class.java)).`when`(builder).build()
      }).use {
        org.mockito.Mockito.doThrow(SecurityException("permission refused")).doNothing()
          .`when`(manager).associate(any(AssociationRequest::class.java), any(CompanionDeviceManager.Callback::class.java), org.mockito.ArgumentMatchers.isNull())
        val chooser = ReactCompanionChooser(context, 33) { true }
        org.junit.Assert.assertThrows(SecurityException::class.java) { chooser.associate(null, null) {} }
        chooser.associate(null, null) {}
        verify(manager, org.mockito.Mockito.times(2)).associate(any(AssociationRequest::class.java), any(CompanionDeviceManager.Callback::class.java), org.mockito.ArgumentMatchers.isNull())
      }
    }
  }

  @Test
  fun api33ActivityResultWithoutAssociationInfoRejectsAndReleasesTheOwnerOnce() {
    val reactContext = mock(ReactApplicationContext::class.java)
    val activity = mock(android.app.Activity::class.java)
    val chooser = ReactCompanionChooser(reactContext, Build.VERSION_CODES.TIRAMISU) { true }
    var completions = 0
    var result: Result<CompanionAssociation>? = null
    val callback: (Result<CompanionAssociation>) -> Unit = {
      completions++
      result = it
    }
    fun field(name: String, value: Any) {
      AndroidCompanionChooser::class.java.getDeclaredField(name).also { it.isAccessible = true }.set(chooser, value)
    }
    field("pending", callback)
    field("pendingRequestCode", 0x5552)
    field("pendingAssociationId", 10)
    field("uiLaunched", true)
    field("pendingActivity", activity)

    chooser.onActivityResult(mock(android.app.Activity::class.java), 0x5552, android.app.Activity.RESULT_CANCELED, null)
    org.junit.Assert.assertEquals(0, completions)
    chooser.onActivityResult(activity, 0x5552, android.app.Activity.RESULT_OK, Intent())
    chooser.onActivityResult(activity, 0x5552, android.app.Activity.RESULT_OK, Intent())

    assertTrue(result!!.isFailure)
    val failure = result!!.exceptionOrNull() as RadioPortFailure
    org.junit.Assert.assertEquals(RadioFailureKind.UNSUPPORTED, failure.kind)
    org.junit.Assert.assertEquals("unsupportedAssociationMetadata", failure.nativeCode)
    org.junit.Assert.assertEquals(1, completions)
  }

  @Test
  fun detachingClosesOwnedPickerBeforeSettlingItsCallback() {
    val context = mock(ReactApplicationContext::class.java)
    org.mockito.Mockito.doAnswer { invocation -> invocation.getArgument<Runnable>(0).run(); null }
      .`when`(context).runOnUiQueueThread(any(Runnable::class.java))
    val activity = mock(android.app.Activity::class.java)
    val chooser = ReactCompanionChooser(context, 33) { true }
    var completed = false
    val callback: (Result<CompanionAssociation>) -> Unit = { outcome ->
      verify(activity).finishActivity(42)
      assertTrue(outcome.isFailure)
      completed = true
    }
    fun field(name: String, value: Any) {
      AndroidCompanionChooser::class.java.getDeclaredField(name).also { it.isAccessible = true }.set(chooser, value)
    }
    field("pending", callback)
    field("pendingActivity", activity)
    field("pendingRequestCode", 42)
    field("uiLaunched", true)
    chooser.detach()
    assertTrue(completed)
    verify(context).removeActivityEventListener(chooser)
  }
  @Test
  fun publicNamePrefixIsAnchoredLiteralAndPreservesArbitrarySuffix() {
    val pattern = companionNamePrefixPattern("Polar.+")
    assertTrue(pattern.matcher("Polar.+ H10\nvariant").matches())
    assertFalse(pattern.matcher("PolarABC").matches())
    assertFalse(pattern.matcher("Other Polar.+").matches())
  }
  @Test
  fun associationRequestCarriesALeFilterWithTheExactNamePattern() {
    mockConstruction(
      BluetoothLeDeviceFilter.Builder::class.java,
      { builder, _ ->
        org.mockito.Mockito.doReturn(builder).`when`(builder).setNamePattern(any(Pattern::class.java))
        org.mockito.Mockito.doReturn(builder).`when`(builder).setScanFilter(any(ScanFilter::class.java))
        org.mockito.Mockito.doReturn(mock(BluetoothLeDeviceFilter::class.java)).`when`(builder).build()
      }
    ).use { leBuilders ->
      mockConstruction(BluetoothDeviceFilter.Builder::class.java).use { classicBuilders ->
        mockConstruction(
          AssociationRequest.Builder::class.java,
          { builder, _ ->
            org.mockito.Mockito.doReturn(builder).`when`(builder)
              .addDeviceFilter(any())
            org.mockito.Mockito.doReturn(builder).`when`(builder).setSingleDevice(anyBoolean())
            org.mockito.Mockito.doReturn(mock(AssociationRequest::class.java)).`when`(builder).build()
          }
        ).use { requestBuilders ->
          buildCompanionAssociationRequest("Polar H10 E9B93D29", null)

          // The request is built from an LE filter builder, never the classic one.
          assertTrue(leBuilders.constructed().isNotEmpty())
          assertTrue(classicBuilders.constructed().isEmpty())

          val patternCaptor = ArgumentCaptor.forClass(Pattern::class.java)
          verify(leBuilders.constructed().single()).setNamePattern(patternCaptor.capture())
          val pattern = patternCaptor.value
          assertTrue(pattern.matcher("Polar H10 E9B93D29").matches())
          assertFalse(pattern.matcher("S39 4BEA LE").matches())
          // Exact-name semantics: the bare prefix alone must not match, so the
          // example passes the strap's full advertised name.
          assertFalse(pattern.matcher("Polar H10").matches())

          val requestBuilder = requestBuilders.constructed().single()
          verify(requestBuilder).addDeviceFilter(any(BluetoothLeDeviceFilter::class.java))
          verify(requestBuilder).setSingleDevice(true)
        }
      }
    }
  }

  @Test
  fun unscopedAssociationListsLeDevicesInsteadOfSingleDevice() {
    mockConstruction(
      BluetoothLeDeviceFilter.Builder::class.java,
      { builder, _ ->
        org.mockito.Mockito.doReturn(mock(BluetoothLeDeviceFilter::class.java)).`when`(builder).build()
      }
    ).use { leBuilders ->
      mockConstruction(
        AssociationRequest.Builder::class.java,
        { builder, _ ->
          org.mockito.Mockito.doReturn(builder).`when`(builder)
            .addDeviceFilter(any())
          org.mockito.Mockito.doReturn(builder).`when`(builder).setSingleDevice(anyBoolean())
          org.mockito.Mockito.doReturn(mock(AssociationRequest::class.java)).`when`(builder).build()
        }
      ).use { requestBuilders ->
        buildCompanionAssociationRequest(null, null)

        assertTrue(leBuilders.constructed().isNotEmpty())
        verify(leBuilders.constructed().single(), never()).setNamePattern(any(Pattern::class.java))
        val requestBuilder = requestBuilders.constructed().single()
        verify(requestBuilder).addDeviceFilter(any(BluetoothLeDeviceFilter::class.java))
        verify(requestBuilder).setSingleDevice(false)
      }
    }
  }

  @Test
  fun serviceUuidScopingRidesTheLeScanFilter() {
    mockConstruction(
      BluetoothLeDeviceFilter.Builder::class.java,
      { builder, _ ->
        org.mockito.Mockito.doReturn(builder).`when`(builder).setScanFilter(any(ScanFilter::class.java))
        org.mockito.Mockito.doReturn(mock(BluetoothLeDeviceFilter::class.java)).`when`(builder).build()
      }
    ).use { leBuilders ->
      mockConstruction(
        AssociationRequest.Builder::class.java,
        { builder, _ ->
          org.mockito.Mockito.doReturn(builder).`when`(builder)
            .addDeviceFilter(any())
          org.mockito.Mockito.doReturn(builder).`when`(builder).setSingleDevice(anyBoolean())
          org.mockito.Mockito.doReturn(mock(AssociationRequest::class.java)).`when`(builder).build()
        }
      ).use {
        mockConstruction(
          ScanFilter.Builder::class.java,
          { builder, _ ->
            org.mockito.Mockito.doReturn(builder).`when`(builder)
              .setServiceUuid(any())
            org.mockito.Mockito.doReturn(mock(ScanFilter::class.java)).`when`(builder).build()
          }
        ).use { scanBuilders ->
          buildCompanionAssociationRequest(null, "0000180d-0000-1000-8000-00805f9b34fb")

          assertTrue(scanBuilders.constructed().isNotEmpty())
          verify(leBuilders.constructed().single()).setScanFilter(any(ScanFilter::class.java))
        }
      }
    }
  }

  /**
   * Finding 236: a named associate for an already-associated device reports
   * the existing record as already-associated and never reaches the system
   * chooser, so the OS cannot accumulate a duplicate.
   */
  @Test
  fun namedAssociateReportsTheExistingAssociationWithoutLaunchingTheChooser() {
    val reactContext = mock(ReactApplicationContext::class.java)
    val manager = mock(CompanionDeviceManager::class.java)
    org.mockito.Mockito.`when`(
      reactContext.getSystemService(Context.COMPANION_DEVICE_SERVICE)
    ).thenReturn(manager)
    val info = mock(AssociationInfo::class.java)
    org.mockito.Mockito.`when`(info.id).thenReturn(4)
    org.mockito.Mockito.`when`(info.displayName).thenReturn("Polar H10 E9B93D29")
    org.mockito.Mockito.`when`(manager.myAssociations).thenReturn(listOf(info))

    val chooser = ReactCompanionChooser(reactContext, Build.VERSION_CODES.TIRAMISU) { true }
    var result: Result<CompanionAssociation>? = null
    chooser.associate("Polar H10 E9B93D29", null) { result = it }

    val association = result!!.getOrThrow()
    org.junit.Assert.assertEquals(4L, association.associationId)
    assertTrue(association.alreadyAssociated)
    org.junit.Assert.assertEquals("Polar H10 E9B93D29", association.displayName)
    verify(manager, never()).associate(
      any(AssociationRequest::class.java),
      any(CompanionDeviceManager.Callback::class.java),
      any()
    )
  }

  @Test
  fun listingReportsEveryAssociation() {
    val manager = mock(CompanionDeviceManager::class.java)
    val infos = listOf(association(4, "Polar H10 E9B93D29"), association(5, "Polar H10 E9B93D29"))
    org.mockito.Mockito.`when`(manager.myAssociations).thenReturn(infos)
    val chooser = chooserFor(manager)

    val records = chooser.listAssociations()

    org.junit.Assert.assertEquals(2, records.size)
    org.junit.Assert.assertEquals(4L, records[0].associationId)
    org.junit.Assert.assertEquals("Polar H10 E9B93D29", records[1].displayName)
  }

  @Test
  fun disassociateRemovesTheKnownAssociation() {
    val manager = mock(CompanionDeviceManager::class.java)
    val infos = listOf(association(4, "Polar H10 E9B93D29"), association(5, "Polar H10 E9B93D29"))
    org.mockito.Mockito.`when`(manager.myAssociations).thenReturn(infos)
    val chooser = chooserFor(manager)

    chooser.disassociate(5)

    verify(manager).disassociate(5)
  }

  @Test
  fun disassociateOfAnUnknownAssociationReportsIt() {
    val manager = mock(CompanionDeviceManager::class.java)
    val infos = listOf(association(4, "Polar H10 E9B93D29"))
    org.mockito.Mockito.`when`(manager.myAssociations).thenReturn(infos)
    val chooser = chooserFor(manager)

    try {
      chooser.disassociate(9)
      org.junit.Assert.fail("expected an unknown association to be reported")
    } catch (error: RadioPortFailure) {
      org.junit.Assert.assertEquals("associationUnknown", error.nativeCode)
    }
    verify(manager, never()).disassociate(anyInt())
  }

  @Test
  fun unknownNameProceedsToTheSystemChooser() {
    val reactContext = mock(ReactApplicationContext::class.java)
    val manager = mock(CompanionDeviceManager::class.java)
    org.mockito.Mockito.`when`(
      reactContext.getSystemService(Context.COMPANION_DEVICE_SERVICE)
    ).thenReturn(manager)
    val info = mock(AssociationInfo::class.java)
    org.mockito.Mockito.`when`(info.id).thenReturn(4)
    org.mockito.Mockito.`when`(info.displayName).thenReturn("Polar H10 E9B93D29")
    org.mockito.Mockito.`when`(manager.myAssociations).thenReturn(listOf(info))

    // No Activity is attached, so the chooser UI cannot launch: reaching
    // this refusal proves the unknown name was not short-circuited.
    val chooser = ReactCompanionChooser(reactContext, Build.VERSION_CODES.TIRAMISU) { true }
    try {
      chooser.associate("Polar Verity Sense", null) {}
      org.junit.Assert.fail("expected the chooser to require a foreground Activity")
    } catch (error: RadioPortFailure) {
      org.junit.Assert.assertEquals("associationActivityUnavailable", error.nativeCode)
    }
  }

  private fun chooserFor(manager: CompanionDeviceManager): ReactCompanionChooser {
    val reactContext = mock(ReactApplicationContext::class.java)
    org.mockito.Mockito.`when`(
      reactContext.getSystemService(Context.COMPANION_DEVICE_SERVICE)
    ).thenReturn(manager)
    return ReactCompanionChooser(reactContext, Build.VERSION_CODES.TIRAMISU) { true }
  }

  private fun association(id: Int, displayName: String): AssociationInfo {
    val info = mock(AssociationInfo::class.java)
    org.mockito.Mockito.`when`(info.id).thenReturn(id)
    org.mockito.Mockito.`when`(info.displayName).thenReturn(displayName)
    return info
  }
}
