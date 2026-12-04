package dev.waterui.hydrolysis.cpu

import android.view.SurfaceHolder
import android.view.SurfaceView
import org.junit.Assert.assertTrue
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [34])
class HydrolysisCpuBandTest {
    @Test
    fun `cpu band is a SurfaceView implementing SurfaceHolder Callback`() {
        assertTrue(SurfaceView::class.java.isAssignableFrom(HydrolysisCpuBand::class.java))
        assertTrue(SurfaceHolder.Callback::class.java.isAssignableFrom(HydrolysisCpuBand::class.java))
    }
}
