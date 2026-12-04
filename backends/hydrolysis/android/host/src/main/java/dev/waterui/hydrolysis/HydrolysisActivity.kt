package dev.waterui.hydrolysis

import android.content.Context
import android.content.pm.ActivityInfo
import android.hardware.display.DisplayManager
import android.os.Bundle
import android.view.Display
import android.view.View
import androidx.activity.ComponentActivity
import androidx.activity.enableEdgeToEdge

internal fun Context.attachedOrDefaultDisplay(): Display? =
    try {
        display
    } catch (_: UnsupportedOperationException) {
        getSystemService(DisplayManager::class.java)?.getDisplay(Display.DEFAULT_DISPLAY)
    }

/**
 * The standalone host: the generated `MainActivity` subclasses it and gets a
 * WaterUI session for the app's `waterui_app` cdylib.
 *
 * The session lives in a `ViewModel` under this activity's store
 * ([HydrolysisEmbedding]), so it survives configuration changes and ends
 * only when the owner is cleared; closing the activity finishes it.
 * Subclasses name the library through [nativeLibraryName] and pick the
 * painter through [createContentView].
 */
abstract class HydrolysisActivity : ComponentActivity() {

    /**
     * The session-owned painter this host uses, or `null` for the GPU
     * surface path. Subclasses on the HWUI backend return a `HwuiPainter`
     * here; the same factory reaches a retained session across recreation.
     */
    protected open fun createPainter(): SessionPainter? = null


    private companion object {
        const val LOG_LEVEL_EXTRA = "waterui.log.level"
    }

    /** The app's Hydrolysis launcher cdylib, loaded by [NativeBridge.load]. */
    protected abstract val nativeLibraryName: String

    /** The session's root view — the host view plus the painter's chrome. */
    protected abstract fun createContentView(session: HydrolysisSession): View

    /**
     * Environment overrides, prepared off the main thread after
     * [HydrolysisEnvironment]'s sync installed its defaults. The callback
     * receives an apply closure to run before the native library loads —
     * where the generated `MainActivity` claims its launch-environment
     * handoff. The default launches nothing extra.
     */
    protected open fun prepareEnvironmentOverrides(callback: (() -> Unit) -> Unit) {
        callback {}
    }

    /**
     * Runs on the main thread once the session's content view has mounted —
     * where the generated `MainActivity` emits its startup marker.
     */
    protected open fun onSessionMounted() {}

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        // layout-spec.md §7.1: the app owns edge-to-edge presentation — the
        // system-bar and IME regions reach the renderer as insets the
        // layout engine reasons about, not as framework-consumed padding.
        enableEdgeToEdge()
        if (attachedOrDefaultDisplay()?.isWideColorGamut == true) {
            window.colorMode = ActivityInfo.COLOR_MODE_WIDE_COLOR_GAMUT
        }
        // The window shows the empty host view while the bundled asset tree
        // syncs off the main thread; the session mounts once it finishes.
        setContentView(
            HydrolysisEmbedding.createView(
                this,
                this,
                this,
                onBackPressedDispatcher,
                nativeLibraryName,
                logLevel = intent.getStringExtra(LOG_LEVEL_EXTRA),
                prepareEnvironmentOverrides = ::prepareEnvironmentOverrides,
                createPainter = ::createPainter,
                createContentView = ::createContentView,
                onCloseRequested = ::finish,
                onMounted = ::onSessionMounted,
            ),
        )
    }
}
