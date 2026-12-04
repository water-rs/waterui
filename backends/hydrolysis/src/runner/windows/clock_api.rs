//! Dynamically resolved Windows 11 compositor-clock entry points.
//!
//! These three exports first appear with the Windows 11 build 22502 floor.
//! They cannot be static imports: the PE loader resolves the import table
//! before `main`, so an older but otherwise supported-errorable system would
//! fail with `STATUS_ENTRYPOINT_NOT_FOUND` before the host can report the OS
//! floor. The runner resolves them only after the floor check passes.

use windows::Win32::Foundation::HANDLE;
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows::core::HRESULT;
use windows::core::{BOOL, s, w};

type WaitForCompositorClock = unsafe extern "system" fn(u32, *const HANDLE, u32) -> u32;
type BoostCompositorClock = unsafe extern "system" fn(BOOL) -> HRESULT;
type DisableVBlankVirtualization = unsafe extern "system" fn() -> HRESULT;

/// The process-wide Windows 11 compositor-clock API table.
pub(super) struct Win11ClockApi {
    wait_for_compositor_clock: WaitForCompositorClock,
    boost_compositor_clock: BoostCompositorClock,
    disable_vblank_virtualization: DisableVBlankVirtualization,
}

impl Win11ClockApi {
    /// Loads the required Windows 11 symbols. The libraries stay loaded for
    /// the process lifetime: the function table is passed to the compositor
    /// pacing thread and must never dangle.
    ///
    /// # Panics
    /// Panics when a symbol required by the already verified Windows 11
    /// build floor is absent.
    pub(super) fn load() -> Self {
        // SAFETY: the module handles are process-wide loader references, and
        // each symbol is transmuted only after the OS floor guarantees the
        // exact documented signature exists.
        unsafe {
            let dcomp =
                LoadLibraryW(w!("dcomp.dll")).expect("hydrolysis Win32 could not load dcomp.dll");
            let dxgi =
                LoadLibraryW(w!("dxgi.dll")).expect("hydrolysis Win32 could not load dxgi.dll");
            let wait = GetProcAddress(dcomp, s!("DCompositionWaitForCompositorClock"))
                .expect("hydrolysis requires DCompositionWaitForCompositorClock on Windows 11 build 22502 or newer");
            let boost = GetProcAddress(dcomp, s!("DCompositionBoostCompositorClock"))
                .expect("hydrolysis requires DCompositionBoostCompositorClock on Windows 11 build 22502 or newer");
            let disable = GetProcAddress(dxgi, s!("DXGIDisableVBlankVirtualization"))
                .expect("hydrolysis requires DXGIDisableVBlankVirtualization on Windows 11 build 22502 or newer");
            Self {
                wait_for_compositor_clock: std::mem::transmute::<
                    unsafe extern "system" fn() -> isize,
                    WaitForCompositorClock,
                >(wait),
                boost_compositor_clock: std::mem::transmute::<
                    unsafe extern "system" fn() -> isize,
                    BoostCompositorClock,
                >(boost),
                disable_vblank_virtualization: std::mem::transmute::<
                    unsafe extern "system" fn() -> isize,
                    DisableVBlankVirtualization,
                >(disable),
            }
        }
    }

    /// `DCompositionWaitForCompositorClock` with the same count/pointer
    /// calling convention as the statically linked windows-crate wrapper.
    pub(super) fn wait_for_compositor_clock(
        &self,
        handles: Option<&[HANDLE]>,
        timeout_ms: u32,
    ) -> u32 {
        let count = handles.map_or(0, |handles| {
            u32::try_from(handles.len()).unwrap_or(u32::MAX)
        });
        let pointer = handles.map_or(std::ptr::null(), <[HANDLE]>::as_ptr);
        // SAFETY: the count and pointer describe the caller's live slice for
        // the duration of this call, exactly as the documented API requires.
        unsafe { (self.wait_for_compositor_clock)(count, pointer, timeout_ms) }
    }

    /// `DCompositionBoostCompositorClock`.
    pub(super) fn boost_compositor_clock(&self, enable: bool) -> windows::core::Result<()> {
        // SAFETY: the dynamically resolved symbol has the documented ABI.
        unsafe { (self.boost_compositor_clock)(enable.into()).ok() }
    }

    /// `DXGIDisableVBlankVirtualization`.
    pub(super) fn disable_vblank_virtualization(&self) -> windows::core::Result<()> {
        // SAFETY: the dynamically resolved symbol has the documented ABI.
        unsafe { (self.disable_vblank_virtualization)().ok() }
    }
}
