//! `DirectComposition` compositor-clock pacing shared by every Win32 window.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use windows::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
use windows::Win32::System::Threading::{CreateEventW, INFINITE, SetEvent, WaitForSingleObject};
use windows::Win32::UI::WindowsAndMessaging::PostMessageW;

use super::clock_api::Win11ClockApi;
use super::{WM_APP_FRAME, hwnd_from_usize};

/// One process-wide compositor-clock pacer. The thread parks while no window
/// owes a frame; while active it wakes on each compositor clock tick and posts
/// one coalesced frame message to the message-only window. An event wakes the
/// thread out of either wait when the active count changes or the runner ends.
pub(super) struct CompositorPacer {
    active: AtomicUsize,
    tick_posted: AtomicBool,
    stop: AtomicBool,
    event: usize,
    message_hwnd: usize,
    clock_api: Arc<Win11ClockApi>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl CompositorPacer {
    pub(super) fn new(message_hwnd: usize, clock_api: Arc<Win11ClockApi>) -> Arc<Self> {
        // SAFETY: the window-handle ownership, COM object lifetimes, and output-pointer validity are upheld by the surrounding Win32 host contract.
        let event = unsafe { CreateEventW(None, false, false, None) }
            .expect("hydrolysis Win32 could not create the compositor-pacer wake event");
        Arc::new(Self {
            active: AtomicUsize::new(0),
            tick_posted: AtomicBool::new(false),
            stop: AtomicBool::new(false),
            event: event.0 as usize,
            message_hwnd,
            clock_api,
            thread: Mutex::new(None),
        })
    }

    pub(super) fn start(self: &Arc<Self>) {
        let pacer = Arc::clone(self);
        let thread = std::thread::Builder::new()
            .name("hydrolysis-win32-compositor-pacer".to_owned())
            .spawn(move || pacer.run())
            .expect("hydrolysis Win32 could not start the compositor-pacer thread");
        *self
            .thread
            .lock()
            .expect("hydrolysis Win32 compositor-pacer thread slot poisoned") = Some(thread);
    }

    fn run(&self) {
        loop {
            if self.stop.load(Ordering::Acquire) {
                return;
            }
            if self.active.load(Ordering::Acquire) == 0 {
                // SAFETY: the window-handle ownership, COM object lifetimes, and output-pointer validity are upheld by the surrounding Win32 host contract.
                let _ = unsafe {
                    WaitForSingleObject(
                        windows::Win32::Foundation::HANDLE(self.event as *mut core::ffi::c_void),
                        INFINITE,
                    )
                };
                continue;
            }
            let handle = windows::Win32::Foundation::HANDLE(self.event as *mut core::ffi::c_void);
            let handles = [handle];
            let status = self
                .clock_api
                .wait_for_compositor_clock(Some(&handles), INFINITE);
            if self.stop.load(Ordering::Acquire) {
                return;
            }
            if status == WAIT_OBJECT_0.0 {
                // The wake event shares the compositor wait. Its edge means
                // activation or shutdown changed, never that a frame is due.
                continue;
            }
            if status != WAIT_OBJECT_0.0 + 1 {
                // `STATUS_GRAPHICS_PRESENT_OCCLUDED` and transient clock
                // failures both park instead of spinning; activation and
                // shutdown still wake the thread through `event`.
                // SAFETY: the window-handle ownership, COM object lifetimes, and output-pointer validity are upheld by the surrounding Win32 host contract.
                let _ = unsafe { WaitForSingleObject(handle, 100) };
                continue;
            }
            if self.active.load(Ordering::Acquire) != 0
                && !self.tick_posted.swap(true, Ordering::AcqRel)
            {
                let hwnd = hwnd_from_usize(self.message_hwnd);
                // SAFETY: the window-handle ownership, COM object lifetimes, and output-pointer validity are upheld by the surrounding Win32 host contract.
                let _ = unsafe {
                    PostMessageW(Some(hwnd), WM_APP_FRAME, super::wparam(0), super::lparam(0))
                };
            }
        }
    }

    /// Marks one window as owing compositor ticks. Calls are paired with
    /// [`Self::deactivate_window`].
    pub(super) fn activate_window(&self) {
        if self.active.fetch_add(1, Ordering::AcqRel) == 0 {
            // SAFETY: the window-handle ownership, COM object lifetimes, and output-pointer validity are upheld by the surrounding Win32 host contract.
            let _ = unsafe {
                SetEvent(windows::Win32::Foundation::HANDLE(
                    self.event as *mut core::ffi::c_void,
                ))
            };
        }
    }

    pub(super) fn deactivate_window(&self) {
        let previous = self.active.fetch_sub(1, Ordering::AcqRel);
        debug_assert!(
            previous > 0,
            "hydrolysis Win32 pacer active count underflowed"
        );
        if previous == 1 {
            // SAFETY: the event handle is owned by this pacer and remains open
            // for the lifetime of every thread using it.
            let _ = unsafe {
                SetEvent(windows::Win32::Foundation::HANDLE(
                    self.event as *mut core::ffi::c_void,
                ))
            };
        }
    }

    /// Clears the coalescing bit after the UI thread consumes a frame tick.
    pub(super) fn note_tick_dispatched(&self) {
        self.tick_posted.store(false, Ordering::Release);
    }

    pub(super) fn shutdown(&self) {
        self.stop.store(true, Ordering::Release);
        // SAFETY: the window-handle ownership, COM object lifetimes, and output-pointer validity are upheld by the surrounding Win32 host contract.
        let _ = unsafe {
            SetEvent(windows::Win32::Foundation::HANDLE(
                self.event as *mut core::ffi::c_void,
            ))
        };
        let thread = self
            .thread
            .lock()
            .expect("hydrolysis Win32 compositor-pacer thread slot poisoned")
            .take();
        if let Some(thread) = thread {
            let _ = thread.join();
        }
    }
}

impl Drop for CompositorPacer {
    fn drop(&mut self) {
        // SAFETY: the window-handle ownership, COM object lifetimes, and output-pointer validity are upheld by the surrounding Win32 host contract.
        unsafe {
            let _ = CloseHandle(windows::Win32::Foundation::HANDLE(
                self.event as *mut core::ffi::c_void,
            ));
        }
    }
}
