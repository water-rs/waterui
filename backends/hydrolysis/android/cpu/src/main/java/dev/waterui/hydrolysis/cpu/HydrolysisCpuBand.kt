package dev.waterui.hydrolysis.cpu

import android.annotation.SuppressLint
import android.content.Context
import android.graphics.PixelFormat
import android.os.Build
import android.util.AttributeSet
import android.view.Display
import android.view.SurfaceHolder
import android.view.SurfaceView
import dev.waterui.hydrolysis.HydrolysisSession
import dev.waterui.hydrolysis.NativeBridge

/**
 * The CPU attachment: a [SurfaceView] band whose `SurfaceHolder` lifecycle owns
 * the native `ANativeWindow` lease that `cherenkov-cpu` locks and posts RGBA8
 * software frames into.
 *
 * The band sits as child 0 of the [dev.waterui.hydrolysis.HydrolysisHostView]
 * so every host child (platform-view overlay, native embeddings) draws above
 * it.
 */
// Programmatic-only: the band cannot exist without a live session, so it is
// never inflated by a layout tool.
@SuppressLint("ViewConstructor")
class HydrolysisCpuBand
@JvmOverloads
constructor(
    context: Context,
    private val session: HydrolysisSession,
    attrs: AttributeSet? = null,
    defStyleAttr: Int = 0,
) : SurfaceView(context, attrs, defStyleAttr), SurfaceHolder.Callback {

    /** The host's attachment-generation counter, owned on the UI thread. */
    private var generation = 0L

    init {
        holder.addCallback(this)
        // Software presentation writes 4-byte sRGB pixels directly into
        // `ANativeWindow_Buffer` — start in `RGBX_8888` (opaque) and switch to
        // `RGBA_8888` only when the window asks to blend behind it.
        holder.setFormat(PixelFormat.RGBX_8888)
        setZOrderOnTop(false)
        session.addTranslucencyListener { (translucent, _) ->
            holder.setFormat(if (translucent) PixelFormat.RGBA_8888 else PixelFormat.RGBX_8888)
        }
    }

    override fun surfaceCreated(holder: SurfaceHolder) {
        generation += 1
        val peakRefreshHz = peakRefreshHz()
        val attachedDisplay = checkNotNull(display)
        val (normalRefreshHz, highRefreshHz) =
            if (Build.VERSION.SDK_INT >= 36 && attachedDisplay.hasArrSupport()) {
                val rates = attachedDisplay.supportedRefreshRates
                val suggestions =
                    listOf(Display.FRAME_RATE_CATEGORY_NORMAL, Display.FRAME_RATE_CATEGORY_HIGH)
                        .map { category ->
                            val suggested =
                                attachedDisplay
                                    .getSuggestedFrameRate(category)
                                    .coerceAtMost(peakRefreshHz)
                            rates.filter { it >= suggested }.min()
                        }
                suggestions[0] to suggestions[1]
            } else {
                peakRefreshHz to peakRefreshHz
            }
        session.withNativePtr(NativeBridge::nativeSurfaceAttached.name) { ptr ->
            check(
                NativeBridge.nativeSurfaceAttached(
                    ptr,
                    holder.surface,
                    peakRefreshHz,
                    normalRefreshHz,
                    highRefreshHz,
                    width,
                    height,
                    generation,
                ),
            ) { "hydrolysis android: CPU surface attach failed (generation $generation)" }
        }
    }

    private fun peakRefreshHz(): Float {
        val display =
            checkNotNull(display) { "hydrolysis android: CPU band surface exists without a display" }
        val current = display.mode
        return display.supportedModes
            .filter {
                it.physicalWidth == current.physicalWidth &&
                    it.physicalHeight == current.physicalHeight
            }
            .maxOf { it.refreshRate }
    }

    override fun surfaceChanged(holder: SurfaceHolder, format: Int, width: Int, height: Int) {
        session.withNativePtr(NativeBridge::nativeSurfaceChanged.name) { ptr ->
            NativeBridge.nativeSurfaceChanged(ptr, width, height, generation)
        }
    }

    override fun surfaceDestroyed(holder: SurfaceHolder) {
        session.withNativePtr(NativeBridge::nativeSurfaceDestroyed.name) { ptr ->
            NativeBridge.nativeSurfaceDestroyed(ptr, generation)
        }
    }
}
