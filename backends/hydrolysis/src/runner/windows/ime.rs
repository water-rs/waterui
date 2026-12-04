//! Win32 text input. IMM32 messages and the TSF document share the same
//! UTF-16 [`EditingSession`] per window.

use std::cell::RefCell;
use std::collections::HashMap;
use std::ptr::NonNull;

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::UI::Input::Ime::{
    GCS_COMPSTR, GCS_RESULTSTR, IME_COMPOSITION_STRING, ImmGetCompositionStringW, ImmGetContext,
    ImmReleaseContext,
};
use windows::Win32::UI::TextServices::{
    ITextStoreACPSink, TEXT_STORE_TEXT_CHANGE_FLAGS, TS_TEXTCHANGE,
};
use windows::Win32::UI::WindowsAndMessaging::{
    PostMessageW, WM_IME_CHAR, WM_IME_COMPOSITION, WM_IME_ENDCOMPOSITION,
};

use super::window::{Win32HostWindow, WindowShared};
use crate::platform::TextInputState;
use crate::runner::editing::EditingSession;
use crate::runner::window::RuntimeWindow;
use crate::text::ParleyEngine;

struct ImeShared {
    session: EditingSession,
    /// The focused editor as the last frame left it; geometry queries resolve
    /// against its display layout, exactly as the Apple text-input bridge does.
    snapshot: Option<crate::renderer::FocusedEditorSnapshot<ParleyEngine>>,
    sink: Option<ITextStoreACPSink>,
    registration: Option<TsfRegistration>,
}

impl ImeShared {
    fn new() -> Self {
        Self {
            session: EditingSession::new(),
            snapshot: None,
            sink: None,
            registration: None,
        }
    }
}

thread_local! {
    static SESSIONS: RefCell<HashMap<usize, ImeShared>> = RefCell::new(HashMap::new());
}

fn with_shared<R>(hwnd: HWND, work: impl FnOnce(&mut ImeShared) -> R) -> R {
    SESSIONS.with(|sessions| {
        work(
            sessions
                .borrow_mut()
                .entry(hwnd.0 as usize)
                .or_insert_with(ImeShared::new),
        )
    })
}

fn with_session<R>(hwnd: HWND, work: impl FnOnce(&mut EditingSession) -> R) -> R {
    with_shared(hwnd, |shared| work(&mut shared.session))
}

/// Runs one editing mutation and schedules the frame that flushes it into the
/// focused model. TSF and IMM both write through this path.
fn edit_session<R>(hwnd: HWND, work: impl FnOnce(&mut EditingSession, u64) -> R) -> R {
    let result = with_session(hwnd, |session| {
        let editor = session.editor_id();
        work(session, editor)
    });
    // SAFETY: the window-handle ownership, COM object lifetimes, and output-pointer validity are upheld by the surrounding Win32 host contract.
    unsafe {
        let _ = PostMessageW(
            Some(hwnd),
            super::WM_APP_WINDOW_REDRAW,
            super::wparam(0),
            super::lparam(0),
        );
    }
    result
}

/// Publishes the renderer's focused-editor snapshot into this window's
/// editing session after every frame whose text input may have moved.
pub(super) fn publish_editing_snapshot(
    hwnd: HWND,
    snapshot: Option<crate::renderer::FocusedEditorSnapshot<ParleyEngine>>,
) {
    with_shared(hwnd, |shared| {
        let before_text = shared.session.text().to_owned();
        let before_selection = shared.session.selection();
        let before_composing = shared.session.composing();
        let _changed = shared
            .session
            .sync_from_renderer::<ParleyEngine>(snapshot.as_ref());
        shared.session.clear_dirty();
        if let Some(sink) = &shared.sink {
            if shared.session.text() != before_text
                || shared.session.composing() != before_composing
            {
                let end = i32::try_from(crate::runner::editing::utf16_len(shared.session.text()))
                    .unwrap_or(i32::MAX);
                let change = TS_TEXTCHANGE {
                    acpStart: 0,
                    acpOldEnd: end,
                    acpNewEnd: end,
                };
                // SAFETY: the window-handle ownership, COM object lifetimes, and output-pointer validity are upheld by the surrounding Win32 host contract.
                unsafe {
                    let _ = sink.OnTextChange(TEXT_STORE_TEXT_CHANGE_FLAGS(0), &raw const change);
                }
            }
            if shared.session.selection() != before_selection {
                // SAFETY: the window-handle ownership, COM object lifetimes, and output-pointer validity are upheld by the surrounding Win32 host contract.
                unsafe {
                    let _ = sink.OnSelectionChange();
                }
            }
        }
        shared.snapshot = snapshot;
    });
}

/// Flushes editing operations the IME wrote since the previous frame into the
/// focused model. Batched operations apply at the outermost batch end inside
/// [`EditingSession::flush`].
pub(super) fn flush_pending_ops(runtime: &mut RuntimeWindow<Win32HostWindow, ParleyEngine>) {
    let hwnd = runtime.platform.hwnd();
    with_session(hwnd, |session| {
        let _ = session.flush(&mut runtime.renderer);
    });
}

/// Pushes platform-visible input enablement for the window.
pub(super) fn sync_text_input_state(hwnd: HWND, state: Option<TextInputState>) {
    if state.is_some() {
        ensure_tsf(hwnd);
    }
    if state.is_none() {
        with_session(hwnd, |session| {
            let id = session.editor_id();
            let _ = session.finish_composing_text(id);
        });
    }
}

fn composition_string(hwnd: HWND, index: IME_COMPOSITION_STRING) -> Option<String> {
    // SAFETY: the window-handle ownership, COM object lifetimes, and output-pointer validity are upheld by the surrounding Win32 host contract.
    unsafe {
        let himc = ImmGetContext(hwnd);
        if himc.is_invalid() {
            return None;
        }
        let bytes = ImmGetCompositionStringW(himc, index, None, 0);
        if bytes <= 0 {
            let _ = ImmReleaseContext(hwnd, himc);
            return None;
        }
        let byte_count = usize::try_from(bytes).unwrap_or(0);
        let mut buffer = vec![0u16; byte_count / 2];
        let read = ImmGetCompositionStringW(
            himc,
            index,
            Some(buffer.as_mut_ptr().cast()),
            u32::try_from(bytes).unwrap_or(u32::MAX),
        );
        let _ = ImmReleaseContext(hwnd, himc);
        if read <= 0 {
            return None;
        }
        Some(String::from_utf16_lossy(
            &buffer[..usize::try_from(read).unwrap_or(0) / 2],
        ))
    }
}

fn imm_composition_text(hwnd: HWND, text: &str) {
    edit_session(hwnd, |session, id| {
        let _ = session.set_composing_text(id, text, 1);
    });
}

fn imm_commit_text(hwnd: HWND, text: &str) {
    edit_session(hwnd, |session, id| {
        let _ = session.commit_text(id, text, 1);
    });
}

fn imm_finish_composition(hwnd: HWND) {
    edit_session(hwnd, |session, id| {
        let _ = session.finish_composing_text(id);
    });
}

/// Answers an IMM32-only input-method message through the same editing
/// session TSF uses.
pub(super) fn handle_imm_message(
    shared: &WindowShared,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let hwnd = shared.hwnd();
    match msg {
        WM_IME_COMPOSITION => {
            let flags = IME_COMPOSITION_STRING(u32::try_from(lparam.0).unwrap_or(0));
            if flags.contains(GCS_COMPSTR)
                && let Some(text) = composition_string(hwnd, GCS_COMPSTR)
            {
                imm_composition_text(hwnd, &text);
            }
            if flags.contains(GCS_RESULTSTR)
                && let Some(text) = composition_string(hwnd, GCS_RESULTSTR)
            {
                imm_commit_text(hwnd, &text);
            }
            LRESULT(0)
        }
        WM_IME_ENDCOMPOSITION => {
            imm_finish_composition(hwnd);
            LRESULT(0)
        }
        WM_IME_CHAR => {
            let units = [
                u16::try_from(wparam.0 & 0xffff).unwrap_or(0),
                u16::try_from((wparam.0 >> 16) & 0xffff).unwrap_or(0),
            ];
            let text = if (wparam.0 >> 16) != 0 {
                String::from_utf16_lossy(&units)
            } else {
                char::from_u32(u32::try_from(wparam.0).unwrap_or(u32::MAX))
                    .map_or_else(String::new, |ch| ch.to_string())
            };
            if !text.is_empty() {
                imm_commit_text(hwnd, &text);
            }
            LRESULT(0)
        }
        _ => LRESULT(0),
    }
}

// ---------------------------------------------------------------------------
// TSF `ITextStoreACP2` document
// ---------------------------------------------------------------------------

use windows::Win32::Foundation::{E_FAIL, E_INVALIDARG, E_NOTIMPL, E_POINTER, POINT, RECT};
use windows::Win32::Graphics::Gdi::{ClientToScreen, ScreenToClient};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::TextServices::{
    CLSID_TF_ThreadMgr, ITextStoreACP2, ITextStoreACP2_Impl, ITextStoreACP2_Vtbl, ITfContext,
    ITfDocumentMgr, ITfThreadMgr, TEXT_STORE_LOCK_FLAGS, TF_AE_END, TF_AE_START,
    TF_DEFAULT_SELECTION, TF_POPF_ALL, TS_AS_TEXT_CHANGE, TS_ATTRVAL, TS_IE_COMPOSITION,
    TS_LF_READWRITE, TS_RT_PLAIN, TS_RUNINFO, TS_SD_INPUTPANEMANUALDISPLAYENABLE,
    TS_SD_TKBAUTOCORRECTENABLE, TS_SD_TKBPREDICTIONENABLE, TS_SD_UIINTEGRATIONENABLE,
    TS_SELECTION_ACP, TS_SELECTIONSTYLE, TS_STATUS, TsActiveSelEnd,
};
use windows::Win32::UI::WindowsAndMessaging::{GetClientRect, USER_DEFAULT_SCREEN_DPI};
use windows::core::{
    ComObject, ComObjectInner, ComObjectInterface, GUID, HRESULT, IInspectable, IInspectable_Vtbl,
    IUnknown, IUnknownImpl, Interface, InterfaceRef,
};
use windows::core::{PCWSTR as CorePCWSTR, PWSTR as CorePWSTR};

use crate::num_cast::{f64_as_i32, i32_as_usize, usize_as_i32};
use crate::runner::editing::{utf16_len, utf16_to_byte};

fn unsupported<T>() -> windows::core::Result<T> {
    Err(E_NOTIMPL.into())
}

fn invalid<T>() -> windows::core::Result<T> {
    Err(E_INVALIDARG.into())
}

fn ordered_range(len: usize, start: i32, end: i32) -> Option<(usize, usize)> {
    let start = if start < 0 { 0 } else { i32_as_usize(start) }.min(len);
    let end = if end < 0 { len } else { i32_as_usize(end) }.min(len);
    (start <= end).then_some((start, end))
}

fn pcwstr_text(text: &CorePCWSTR, len: u32) -> String {
    if text.is_null() || len == 0 {
        return String::new();
    }
    // SAFETY: the window-handle ownership, COM object lifetimes, and output-pointer validity are upheld by the surrounding Win32 host contract.
    let units = unsafe { std::slice::from_raw_parts(text.as_ptr(), len as usize) };
    String::from_utf16_lossy(units)
}

fn scale_for(hwnd: HWND) -> f64 {
    // SAFETY: the window-handle ownership, COM object lifetimes, and output-pointer validity are upheld by the surrounding Win32 host contract.
    f64::from(unsafe { GetDpiForWindow(hwnd) }) / f64::from(USER_DEFAULT_SCREEN_DPI)
}

fn logical_rect_to_screen(hwnd: HWND, rect: kurbo::Rect) -> RECT {
    let scale = scale_for(hwnd);
    let mut origin = POINT::default();
    // SAFETY: the window-handle ownership, COM object lifetimes, and output-pointer validity are upheld by the surrounding Win32 host contract.
    unsafe {
        let _ = ClientToScreen(hwnd, &raw mut origin);
    }
    let x0 = rect.x0.mul_add(scale, f64::from(origin.x));
    let y0 = rect.y0.mul_add(scale, f64::from(origin.y));
    RECT {
        left: f64_as_i32(x0),
        top: f64_as_i32(y0),
        right: f64_as_i32(rect.width().max(1.0).mul_add(scale, x0)),
        bottom: f64_as_i32(rect.height().max(1.0).mul_add(scale, y0)),
    }
}

fn notify_edit(hwnd: HWND, change: TS_TEXTCHANGE, selection_changed: bool, correction: bool) {
    with_shared(hwnd, |shared| {
        if let Some(sink) = &shared.sink {
            // SAFETY: the window-handle ownership, COM object lifetimes, and output-pointer validity are upheld by the surrounding Win32 host contract.
            unsafe {
                let _ = sink.OnTextChange(
                    if correction {
                        TEXT_STORE_TEXT_CHANGE_FLAGS(1)
                    } else {
                        TEXT_STORE_TEXT_CHANGE_FLAGS(0)
                    },
                    &raw const change,
                );
                if selection_changed {
                    let _ = sink.OnSelectionChange();
                }
            }
        }
    });
}

/// The plain-text TSF document of one window. It is deliberately a document
/// over the shared [`EditingSession`], not a parallel IME state machine:
/// composition, reconversion, selection, geometry and commits all converge on
/// the same UTF-16 mirror that IMM32 uses.
struct TextStore {
    hwnd: usize,
}

/// The COM outer object for [`TextStore`]. The `windows` crate's `implement`
/// macro cannot be used in this crate because its generated glue violates the
/// workspace's strict Clippy contract; this is the same single-interface COM
/// layout, written explicitly: identity vtable first, interface vtable second,
/// then the reference count and inner state.
#[repr(C)]
struct TextStore_Impl {
    identity: &'static IInspectable_Vtbl,
    text_store: &'static ITextStoreACP2_Vtbl,
    count: windows::core::imp::WeakRefCount,
    this: TextStore,
}

impl TextStore_Impl {
    const VTABLE_IDENTITY: IInspectable_Vtbl = IInspectable_Vtbl::new::<Self, ITextStoreACP2, 0>();
    const VTABLE_TEXT_STORE: ITextStoreACP2_Vtbl = ITextStoreACP2_Vtbl::new::<Self, -1>();
}

impl core::ops::Deref for TextStore_Impl {
    type Target = TextStore;

    fn deref(&self) -> &Self::Target {
        &self.this
    }
}

impl TextStore {
    const fn hwnd(&self) -> HWND {
        super::hwnd_from_usize(self.hwnd)
    }

    const fn into_outer(self) -> TextStore_Impl {
        TextStore_Impl {
            identity: &TextStore_Impl::VTABLE_IDENTITY,
            text_store: &TextStore_Impl::VTABLE_TEXT_STORE,
            count: windows::core::imp::WeakRefCount::new(),
            this: self,
        }
    }
}

impl ComObjectInner for TextStore {
    type Outer = TextStore_Impl;

    fn into_object(self) -> ComObject<Self> {
        let boxed = Box::new(self.into_outer());
        // SAFETY: `Box::into_raw` returns a non-null heap pointer whose unique
        // ownership is transferred to the COM object; the object begins with
        // the one strong reference in `WeakRefCount::new`.
        unsafe { ComObject::from_raw(Box::into_non_null(boxed)) }
    }
}

impl IUnknownImpl for TextStore_Impl {
    type Impl = TextStore;

    fn get_impl(&self) -> &Self::Impl {
        &self.this
    }

    fn get_impl_mut(&mut self) -> &mut Self::Impl {
        &mut self.this
    }

    fn into_inner(self) -> Self::Impl {
        self.this
    }

    unsafe fn QueryInterface(
        &self,
        iid: *const GUID,
        interface: *mut *mut core::ffi::c_void,
    ) -> HRESULT {
        if iid.is_null() || interface.is_null() {
            return E_POINTER;
        }
        // SAFETY: `iid` was checked non-null and COM passes a GUID-sized value.
        let iid = unsafe { iid.read() };
        let interface_ptr = if iid == IUnknown::IID || iid == IInspectable::IID {
            std::ptr::from_ref(&self.identity).cast::<core::ffi::c_void>()
        } else if ITextStoreACP2_Vtbl::matches(&iid) {
            std::ptr::from_ref(&self.text_store).cast::<core::ffi::c_void>()
        } else {
            // SAFETY: `interface` was checked non-null and COM expects a null
            // output for an unsupported interface.
            unsafe {
                interface.write(std::ptr::null_mut());
            }
            return windows::core::imp::E_NOINTERFACE;
        };
        // SAFETY: `interface` was checked non-null; the returned pointer is a
        // vtable field inside `self`, whose lifetime is reference-counted.
        unsafe {
            interface.write(interface_ptr.cast_mut());
        }
        self.count.add_ref();
        HRESULT(0)
    }

    fn AddRef(&self) -> u32 {
        self.count.add_ref()
    }

    unsafe fn Release(self_: *mut Self) -> u32 {
        // SAFETY: COM callers pass a live outer-object pointer; when the last
        // strong reference is released ownership returns to a Box exactly once.
        unsafe {
            let remaining = (*self_).count.release();
            if remaining == 0 {
                drop(Box::from_raw(self_));
            }
            remaining
        }
    }

    fn is_reference_count_one(&self) -> bool {
        self.count.is_one()
    }

    unsafe fn GetTrustLevel(&self, value: *mut i32) -> HRESULT {
        if value.is_null() {
            return E_POINTER;
        }
        // SAFETY: `value` was checked non-null and COM passes an i32 slot.
        unsafe {
            value.write(0);
        }
        HRESULT(0)
    }

    fn to_object(&self) -> ComObject<Self::Impl> {
        self.count.add_ref();
        // SAFETY: `self` is inside the reference-counted outer allocation and
        // the count was incremented for the returned owning object.
        unsafe { ComObject::from_raw(NonNull::new_unchecked(std::ptr::from_ref(self).cast_mut())) }
    }
}

impl ComObjectInterface<IUnknown> for TextStore_Impl {
    fn as_interface_ref(&self) -> InterfaceRef<'_, IUnknown> {
        // SAFETY: the identity field is the first COM interface pointer in the
        // outer object and outlives this borrowed interface reference.
        unsafe {
            InterfaceRef::from_raw(NonNull::new_unchecked(
                std::ptr::from_ref(&self.identity)
                    .cast_mut()
                    .cast::<core::ffi::c_void>(),
            ))
        }
    }
}

impl ComObjectInterface<ITextStoreACP2> for TextStore_Impl {
    fn as_interface_ref(&self) -> InterfaceRef<'_, ITextStoreACP2> {
        // SAFETY: the text-store field is the second COM interface pointer in
        // the outer object and outlives this borrowed interface reference.
        unsafe {
            InterfaceRef::from_raw(NonNull::new_unchecked(
                std::ptr::from_ref(&self.text_store)
                    .cast_mut()
                    .cast::<core::ffi::c_void>(),
            ))
        }
    }
}

impl From<TextStore> for ITextStoreACP2 {
    fn from(this: TextStore) -> Self {
        ComObject::new(this).into_interface()
    }
}

impl ITextStoreACP2_Impl for TextStore_Impl {
    fn AdviseSink(
        &self,
        riid: *const GUID,
        punk: windows::core::Ref<windows::core::IUnknown>,
        _dwmask: u32,
    ) -> windows::core::Result<()> {
        // SAFETY: the window-handle ownership, COM object lifetimes, and output-pointer validity are upheld by the surrounding Win32 host contract.
        if unsafe { *riid } != ITextStoreACPSink::IID {
            return invalid();
        }
        let sink: ITextStoreACPSink = punk.ok()?.cast()?;
        with_shared(self.hwnd(), |shared| {
            shared.sink = Some(sink);
        });
        Ok(())
    }

    fn UnadviseSink(
        &self,
        _punk: windows::core::Ref<windows::core::IUnknown>,
    ) -> windows::core::Result<()> {
        with_shared(self.hwnd(), |shared| {
            shared.sink = None;
        });
        Ok(())
    }

    fn RequestLock(&self, dwlockflags: u32) -> windows::core::Result<HRESULT> {
        let granted = TEXT_STORE_LOCK_FLAGS(dwlockflags & TS_LF_READWRITE.0);
        if granted.0 == 0 {
            return invalid();
        }
        let sink = with_shared(self.hwnd(), |shared| shared.sink.clone());
        let Some(sink) = sink else {
            return Err(E_FAIL.into());
        };
        // TSF calls here outside the document lock. The document is main-thread
        // confinement itself, so granting synchronously is the correct simple
        // discipline; edit sessions never re-enter `RequestLock` recursively.
        // SAFETY: the window-handle ownership, COM object lifetimes, and output-pointer validity are upheld by the surrounding Win32 host contract.
        unsafe {
            sink.OnLockGranted(granted)?;
        }
        Ok(HRESULT(0))
    }

    fn GetStatus(&self) -> windows::core::Result<TS_STATUS> {
        Ok(TS_STATUS {
            dwDynamicFlags: 0,
            dwStaticFlags: TS_SD_TKBAUTOCORRECTENABLE
                | TS_SD_TKBPREDICTIONENABLE
                | TS_SD_UIINTEGRATIONENABLE
                | TS_SD_INPUTPANEMANUALDISPLAYENABLE,
        })
    }

    fn QueryInsert(
        &self,
        acpteststart: i32,
        acptestend: i32,
        cch: u32,
        pacpresultstart: *mut i32,
        pacpresultend: *mut i32,
    ) -> windows::core::Result<()> {
        if pacpresultstart.is_null() || pacpresultend.is_null() {
            return Err(E_POINTER.into());
        }
        let (len, selection) = with_shared(self.hwnd(), |shared| {
            (utf16_len(shared.session.text()), shared.session.selection())
        });
        let _ = cch;
        let sel_start = selection.0.min(selection.1);
        let sel_end = selection.0.max(selection.1);
        let start = if acpteststart < 0 {
            0
        } else {
            i32_as_usize(acpteststart)
        }
        .min(len);
        let end = if acptestend < 0 {
            len
        } else {
            i32_as_usize(acptestend)
        }
        .min(len);
        let intersects = start <= sel_end && end >= sel_start;
        let (result_start, result_end) = if intersects {
            (sel_start, sel_end)
        } else {
            (start, end)
        };
        // SAFETY: the window-handle ownership, COM object lifetimes, and output-pointer validity are upheld by the surrounding Win32 host contract.
        unsafe {
            pacpresultstart.write(usize_as_i32(result_start));
            pacpresultend.write(usize_as_i32(result_end));
        }
        Ok(())
    }

    fn GetSelection(
        &self,
        ulindex: u32,
        ulcount: u32,
        pselection: *mut TS_SELECTION_ACP,
        pcfetched: *mut u32,
    ) -> windows::core::Result<()> {
        if pselection.is_null() || pcfetched.is_null() {
            return Err(E_POINTER.into());
        }
        if ulindex != TF_DEFAULT_SELECTION && ulindex != 0 {
            // SAFETY: the window-handle ownership, COM object lifetimes, and output-pointer validity are upheld by the surrounding Win32 host contract.
            unsafe { pcfetched.write(0) };
            return invalid();
        }
        let fetched = u32::from(ulcount > 0);
        if fetched != 0 {
            let (start, end) = with_shared(self.hwnd(), |shared| shared.session.selection());
            let active = if end >= start { TF_AE_END } else { TF_AE_START };
            // SAFETY: the window-handle ownership, COM object lifetimes, and output-pointer validity are upheld by the surrounding Win32 host contract.
            unsafe {
                pselection.write(TS_SELECTION_ACP {
                    acpStart: usize_as_i32(start.min(end)),
                    acpEnd: usize_as_i32(start.max(end)),
                    style: TS_SELECTIONSTYLE {
                        ase: TsActiveSelEnd(active.0),
                        fInterimChar: false.into(),
                    },
                });
            }
        }
        // SAFETY: the window-handle ownership, COM object lifetimes, and output-pointer validity are upheld by the surrounding Win32 host contract.
        unsafe { pcfetched.write(fetched) };
        Ok(())
    }

    fn SetSelection(
        &self,
        ulcount: u32,
        pselection: *const TS_SELECTION_ACP,
    ) -> windows::core::Result<()> {
        if ulcount != 1 || pselection.is_null() {
            return invalid();
        }
        // SAFETY: the window-handle ownership, COM object lifetimes, and output-pointer validity are upheld by the surrounding Win32 host contract.
        let selection = unsafe { pselection.read() };
        let hwnd = self.hwnd();
        let changed = edit_session(hwnd, |session, editor| {
            session.set_selection(editor, selection.acpStart, selection.acpEnd)
        });
        if changed {
            with_shared(hwnd, |shared| {
                if let Some(sink) = &shared.sink {
                    // SAFETY: the window-handle ownership, COM object lifetimes, and output-pointer validity are upheld by the surrounding Win32 host contract.
                    unsafe {
                        let _ = sink.OnSelectionChange();
                    }
                }
            });
        }
        Ok(())
    }

    fn GetText(
        &self,
        acpstart: i32,
        acpend: i32,
        pchplain: CorePWSTR,
        cchplainreq: u32,
        pcchplainret: *mut u32,
        prgruninfo: *mut TS_RUNINFO,
        cruninforeq: u32,
        pcruninforet: *mut u32,
        pacpnext: *mut i32,
    ) -> windows::core::Result<()> {
        if pcchplainret.is_null() || pacpnext.is_null() {
            return Err(E_POINTER.into());
        }
        let text = with_shared(self.hwnd(), |shared| shared.session.text().to_owned());
        let len = utf16_len(&text);
        let Some((start, end)) = ordered_range(len, acpstart, acpend) else {
            return invalid();
        };
        let byte_start = utf16_to_byte(&text, start);
        let byte_end = utf16_to_byte(&text, end);
        let units: Vec<u16> = text[byte_start..byte_end].encode_utf16().collect();
        let copy = (cchplainreq as usize).min(units.len());
        if copy > 0 {
            if pchplain.is_null() {
                return Err(E_POINTER.into());
            }
            // SAFETY: the window-handle ownership, COM object lifetimes, and output-pointer validity are upheld by the surrounding Win32 host contract.
            unsafe {
                std::ptr::copy_nonoverlapping(units.as_ptr(), pchplain.0, copy);
            }
        }
        // SAFETY: the window-handle ownership, COM object lifetimes, and output-pointer validity are upheld by the surrounding Win32 host contract.
        unsafe {
            pcchplainret.write(u32::try_from(copy).unwrap_or(u32::MAX));
            pacpnext.write(usize_as_i32(start + copy));
        }
        if cruninforeq > 0 {
            if prgruninfo.is_null() || pcruninforet.is_null() {
                return Err(E_POINTER.into());
            }
            // SAFETY: the window-handle ownership, COM object lifetimes, and output-pointer validity are upheld by the surrounding Win32 host contract.
            unsafe {
                prgruninfo.write(TS_RUNINFO {
                    uCount: u32::try_from(copy).unwrap_or(u32::MAX),
                    r#type: TS_RT_PLAIN,
                });
                pcruninforet.write(1);
            }
        } else if !pcruninforet.is_null() {
            // SAFETY: the window-handle ownership, COM object lifetimes, and output-pointer validity are upheld by the surrounding Win32 host contract.
            unsafe { pcruninforet.write(0) };
        }
        Ok(())
    }

    fn SetText(
        &self,
        dwflags: u32,
        acpstart: i32,
        acpend: i32,
        pchtext: &CorePCWSTR,
        cch: u32,
    ) -> windows::core::Result<TS_TEXTCHANGE> {
        let hwnd = self.hwnd();
        let insertion = pcwstr_text(pchtext, cch);
        let before_len = with_shared(hwnd, |shared| utf16_len(shared.session.text()));
        let Some((start, end)) = ordered_range(before_len, acpstart, acpend) else {
            return invalid();
        };
        let insertion_len = utf16_len(&insertion);
        let composition = dwflags & TS_IE_COMPOSITION != 0;
        let changed = edit_session(hwnd, |session, editor| {
            let changed = session.replace_range(editor, start, end, &insertion);
            if changed && composition {
                // A composition replacement is also TSF's reconversion form:
                // already committed text re-enters the composition instead of
                // becoming a fresh commit. Mark the replacement range so the
                // renderer projects it as pre-edit until the IME finishes.
                return session.set_composing_region(
                    editor,
                    usize_as_i32(start),
                    usize_as_i32(start + insertion_len),
                );
            }
            changed
        });
        if !changed {
            return Err(E_FAIL.into());
        }
        let change = TS_TEXTCHANGE {
            acpStart: usize_as_i32(start),
            acpOldEnd: usize_as_i32(end),
            acpNewEnd: usize_as_i32(start + insertion_len),
        };
        notify_edit(hwnd, change, true, dwflags & TS_AS_TEXT_CHANGE != 0);
        Ok(change)
    }

    fn GetFormattedText(
        &self,
        _acpstart: i32,
        _acpend: i32,
    ) -> windows::core::Result<windows::Win32::System::Com::IDataObject> {
        unsupported()
    }

    fn GetEmbedded(
        &self,
        _acppos: i32,
        _rguidservice: *const GUID,
        _riid: *const GUID,
    ) -> windows::core::Result<windows::core::IUnknown> {
        unsupported()
    }

    fn QueryInsertEmbedded(
        &self,
        _pguidservice: *const GUID,
        _pformatetc: *const windows::Win32::System::Com::FORMATETC,
    ) -> windows::core::Result<windows::core::BOOL> {
        Ok(false.into())
    }

    fn InsertEmbedded(
        &self,
        _dwflags: u32,
        _acpstart: i32,
        _acpend: i32,
        _pdataobject: windows::core::Ref<windows::Win32::System::Com::IDataObject>,
    ) -> windows::core::Result<TS_TEXTCHANGE> {
        unsupported()
    }

    fn InsertTextAtSelection(
        &self,
        dwflags: u32,
        pchtext: &CorePCWSTR,
        cch: u32,
        pacpstart: *mut i32,
        pacpend: *mut i32,
        pchange: *mut TS_TEXTCHANGE,
    ) -> windows::core::Result<()> {
        if pacpstart.is_null() || pacpend.is_null() || pchange.is_null() {
            return Err(E_POINTER.into());
        }
        let hwnd = self.hwnd();
        let text = pcwstr_text(pchtext, cch);
        let (before_selection, before_end) = with_shared(hwnd, |shared| {
            (shared.session.selection(), utf16_len(shared.session.text()))
        });
        let composition = dwflags & TS_IE_COMPOSITION != 0;
        let changed = edit_session(hwnd, |session, editor| {
            if composition {
                session.set_composing_text(editor, &text, 1)
            } else {
                session.commit_text(editor, &text, 1)
            }
        });
        if !changed {
            return Err(E_FAIL.into());
        }
        let insertion_len = utf16_len(&text);
        let start = if composition {
            with_shared(hwnd, |shared| {
                shared.session.composing().map_or_else(
                    || before_selection.0.min(before_selection.1),
                    |range| range.start,
                )
            })
        } else {
            before_selection.0.min(before_selection.1).min(before_end)
        };
        let end = start + insertion_len;
        let change = TS_TEXTCHANGE {
            acpStart: usize_as_i32(start),
            acpOldEnd: usize_as_i32(before_selection.0.max(before_selection.1).min(before_end)),
            acpNewEnd: usize_as_i32(end),
        };
        // SAFETY: the window-handle ownership, COM object lifetimes, and output-pointer validity are upheld by the surrounding Win32 host contract.
        unsafe {
            pacpstart.write(usize_as_i32(start));
            pacpend.write(usize_as_i32(end));
            pchange.write(change);
        }
        notify_edit(hwnd, change, true, false);
        Ok(())
    }

    fn InsertEmbeddedAtSelection(
        &self,
        _dwflags: u32,
        _pdataobject: windows::core::Ref<windows::Win32::System::Com::IDataObject>,
        _pacpstart: *mut i32,
        _pacpend: *mut i32,
        _pchange: *mut TS_TEXTCHANGE,
    ) -> windows::core::Result<()> {
        unsupported()
    }

    fn RequestSupportedAttrs(
        &self,
        _dwflags: u32,
        _cfilterattrs: u32,
        _pafilterattrs: *const GUID,
    ) -> windows::core::Result<()> {
        Ok(())
    }

    fn RequestAttrsAtPosition(
        &self,
        _acppos: i32,
        _cfilterattrs: u32,
        _pafilterattrs: *const GUID,
        _dwflags: u32,
    ) -> windows::core::Result<()> {
        Ok(())
    }

    fn RequestAttrsTransitioningAtPosition(
        &self,
        _acppos: i32,
        _cfilterattrs: u32,
        _pafilterattrs: *const GUID,
        _dwflags: u32,
    ) -> windows::core::Result<()> {
        Ok(())
    }

    fn FindNextAttrTransition(
        &self,
        _acpstart: i32,
        _acphalt: i32,
        _cfilterattrs: u32,
        _pafilterattrs: *const GUID,
        _dwflags: u32,
        pacpnext: *mut i32,
        pffound: *mut windows::core::BOOL,
        plfoundoffset: *mut i32,
    ) -> windows::core::Result<()> {
        if pacpnext.is_null() || pffound.is_null() || plfoundoffset.is_null() {
            return Err(E_POINTER.into());
        }
        // SAFETY: the window-handle ownership, COM object lifetimes, and output-pointer validity are upheld by the surrounding Win32 host contract.
        unsafe {
            pacpnext.write(0);
            pffound.write(false.into());
            plfoundoffset.write(0);
        }
        Ok(())
    }

    fn RetrieveRequestedAttrs(
        &self,
        _ulcount: u32,
        _paattrvals: *mut TS_ATTRVAL,
        pcfetched: *mut u32,
    ) -> windows::core::Result<()> {
        if pcfetched.is_null() {
            return Err(E_POINTER.into());
        }
        // SAFETY: the window-handle ownership, COM object lifetimes, and output-pointer validity are upheld by the surrounding Win32 host contract.
        unsafe { pcfetched.write(0) };
        Ok(())
    }

    fn GetEndACP(&self) -> windows::core::Result<i32> {
        Ok(with_shared(self.hwnd(), |shared| {
            usize_as_i32(utf16_len(shared.session.text()))
        }))
    }

    fn GetActiveView(&self) -> windows::core::Result<u32> {
        Ok(0)
    }

    fn GetACPFromPoint(
        &self,
        _vcview: u32,
        ptscreen: *const POINT,
        _dwflags: u32,
    ) -> windows::core::Result<i32> {
        if ptscreen.is_null() {
            return Err(E_POINTER.into());
        }
        let hwnd = self.hwnd();
        // SAFETY: the window-handle ownership, COM object lifetimes, and output-pointer validity are upheld by the surrounding Win32 host contract.
        let mut point = unsafe { ptscreen.read() };
        // SAFETY: the window-handle ownership, COM object lifetimes, and output-pointer validity are upheld by the surrounding Win32 host contract.
        unsafe {
            let _ = ScreenToClient(hwnd, &raw mut point);
        }
        with_shared(hwnd, |shared| {
            let Some(snapshot) = shared.snapshot.as_ref() else {
                return Err(E_FAIL.into());
            };
            let scale = scale_for(hwnd);
            let x = f64::from(point.x) / scale;
            let y = f64::from(point.y) / scale;
            Ok(usize_as_i32(shared.session.offset_at_point(snapshot, x, y)))
        })
    }

    fn GetTextExt(
        &self,
        _vcview: u32,
        acpstart: i32,
        acpend: i32,
        prc: *mut RECT,
        pfclipped: *mut windows::core::BOOL,
    ) -> windows::core::Result<()> {
        if prc.is_null() || pfclipped.is_null() {
            return Err(E_POINTER.into());
        }
        let hwnd = self.hwnd();
        with_shared(hwnd, |shared| {
            let Some(snapshot) = shared.snapshot.as_ref() else {
                return Err(E_FAIL.into());
            };
            let len = utf16_len(shared.session.text());
            let Some((start, end)) = ordered_range(len, acpstart, acpend) else {
                return invalid();
            };
            let mut union = (start == end).then(|| shared.session.caret_rect_at(snapshot, start));
            if start != end {
                shared.session.range_rects(snapshot, start, end, |rect| {
                    union = Some(union.map_or(rect, |old: kurbo::Rect| old.union(rect)));
                });
            }
            let Some(rect) = union else {
                return Err(E_FAIL.into());
            };
            // SAFETY: the window-handle ownership, COM object lifetimes, and output-pointer validity are upheld by the surrounding Win32 host contract.
            unsafe {
                prc.write(logical_rect_to_screen(hwnd, rect));
                pfclipped.write(false.into());
            }
            Ok(())
        })
    }

    fn GetScreenExt(&self, _vcview: u32) -> windows::core::Result<RECT> {
        let hwnd = self.hwnd();
        let mut client = RECT::default();
        // SAFETY: the window-handle ownership, COM object lifetimes, and output-pointer validity are upheld by the surrounding Win32 host contract.
        unsafe {
            GetClientRect(hwnd, &raw mut client).map_err(|_| windows::core::Error::from(E_FAIL))?;
        }
        let mut origin = POINT::default();
        // SAFETY: the window-handle ownership, COM object lifetimes, and output-pointer validity are upheld by the surrounding Win32 host contract.
        unsafe {
            let _ = ClientToScreen(hwnd, &raw mut origin);
        }
        Ok(RECT {
            left: origin.x,
            top: origin.y,
            right: origin.x + (client.right - client.left),
            bottom: origin.y + (client.bottom - client.top),
        })
    }
}

/// One window's TSF registration. Dropping it pops the document and balances
/// the thread-manager activation while the HWND is still alive.
struct TsfRegistration {
    _context: ITfContext,
    document: ITfDocumentMgr,
    thread: ITfThreadMgr,
}

impl Drop for TsfRegistration {
    fn drop(&mut self) {
        // SAFETY: the window-handle ownership, COM object lifetimes, and output-pointer validity are upheld by the surrounding Win32 host contract.
        unsafe {
            let _ = self.document.Pop(TF_POPF_ALL);
            let _ = self.thread.Deactivate();
        }
    }
}

fn create_tsf_registration(hwnd: HWND) -> windows::core::Result<TsfRegistration> {
    // SAFETY: the window-handle ownership, COM object lifetimes, and output-pointer validity are upheld by the surrounding Win32 host contract.
    unsafe {
        let thread: ITfThreadMgr =
            CoCreateInstance(&CLSID_TF_ThreadMgr, None, CLSCTX_INPROC_SERVER)?;
        let _client_id = thread.Activate()?;
        let document = thread.CreateDocumentMgr()?;
        let store: ITextStoreACP2 = TextStore {
            hwnd: hwnd.0 as usize,
        }
        .into();
        let mut context: Option<ITfContext> = None;
        let mut edit_cookie = 0;
        document.CreateContext(0, 0, &store, &raw mut context, &raw mut edit_cookie)?;
        let context = context.ok_or_else(|| windows::core::Error::from(E_FAIL))?;
        document.Push(&context)?;
        let _previous = thread.AssociateFocus(hwnd, &document)?;
        Ok(TsfRegistration {
            _context: context,
            document,
            thread,
        })
    }
}

/// Ensures this window is registered with TSF. Registration is lazy at the
/// first text-input activation so plain windows never pay COM document costs.
fn ensure_tsf(hwnd: HWND) {
    let needs_create = with_shared(hwnd, |shared| shared.registration.is_none());
    if !needs_create {
        return;
    }
    match create_tsf_registration(hwnd) {
        Ok(registration) => with_shared(hwnd, |shared| {
            shared.registration = Some(registration);
        }),
        Err(error) => {
            panic!("hydrolysis Win32 could not initialize the TSF text-services document: {error}")
        }
    }
}

/// Drops the window's TSF registration before its HWND becomes invalid.
pub(super) fn destroy_window(hwnd: HWND) {
    SESSIONS.with(|sessions| {
        sessions.borrow_mut().remove(&(hwnd.0 as usize));
    });
}

#[cfg(all(test, any(feature = "text-field", feature = "secure-field")))]
mod tests {
    use super::*;
    use crate::HeadlessRuntime;
    use crate::platform::InputEvent;
    use crate::platform::{PointerButton, PointerKind};
    use crate::renderer::tests::{MinimalTestTheme, test_environment};
    use crate::runner::editing::utf16_to_byte;
    use core::time::Duration;
    use serde::Deserialize;
    use std::cell::RefCell as StdRefCell;
    use std::time::Instant;
    use waterui::ViewExt as _;
    use waterui_controls::text_field::field;
    use waterui_core::handler::AnyViewBuilder;
    use waterui_core::{AnyView, Binding, Str};
    use windows::Win32::UI::TextServices::{ITextStoreACP2, TS_IE_COMPOSITION};

    const POINTER_ID: u64 = 19;

    #[derive(Debug, Deserialize)]
    struct ImeFixture {
        initial: String,
        final_text: String,
        final_composing: String,
        final_selection: (usize, usize),
        steps: Vec<ImeStep>,
    }

    #[derive(Debug, Deserialize)]
    #[serde(tag = "op", rename_all = "snake_case")]
    enum ImeStep {
        TsfCompose { text: String },
        TsfCommit { text: String },
        TsfReconvert { start: i32, end: i32, text: String },
        ImmComposition { text: String },
        ImmCommit { text: String },
        Finish,
    }

    fn runtime_with(view: AnyView) -> HeadlessRuntime {
        let view = StdRefCell::new(Some(view));
        let builder = AnyViewBuilder::<AnyView>::new(move || {
            view.borrow_mut()
                .take()
                .expect("the test view is built once")
        });
        HeadlessRuntime::new_for_tests(
            test_environment(),
            builder,
            400,
            640,
            MinimalTestTheme::default(),
        )
    }

    fn settled(runtime: &mut HeadlessRuntime, start: Instant) {
        for frame in 0..6 {
            let _ = runtime.pump_at(false, start + Duration::from_millis(frame * 16));
        }
    }

    fn focus_field(initial: &str) -> (HeadlessRuntime, Binding<Str>) {
        let value = Binding::container(Str::from(initial.to_owned()));
        let view = AnyView::new(field("Name", &value).width(300.0).height(60.0));
        let mut runtime = runtime_with(view);
        let start = Instant::now();
        settled(&mut runtime, start);
        let center = runtime.renderer().text_editing.text_input_targets[0]
            .bounds
            .center();
        for state in [
            InputEvent::PointerDown {
                id: POINTER_ID,
                kind: PointerKind::Mouse,
                x: crate::num_cast::f64_as_f32(center.x),
                y: crate::num_cast::f64_as_f32(center.y),
                button: PointerButton::Primary,
            },
            InputEvent::PointerUp {
                id: POINTER_ID,
                kind: PointerKind::Mouse,
                x: crate::num_cast::f64_as_f32(center.x),
                y: crate::num_cast::f64_as_f32(center.y),
                button: PointerButton::Primary,
            },
        ] {
            runtime.push_input_event(state);
        }
        settled(&mut runtime, start + Duration::from_millis(100));
        assert!(runtime.focused_text_input_state().is_some());
        (runtime, value)
    }

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().collect()
    }

    fn tsf_insert(store: &ITextStoreACP2, text: &str, composition: bool) {
        let wide = wide(text);
        let mut start = 0;
        let mut end = 0;
        let mut change = TS_TEXTCHANGE::default();
        // SAFETY: the window-handle ownership, COM object lifetimes, and output-pointer validity are upheld by the surrounding Win32 host contract.
        unsafe {
            store
                .InsertTextAtSelection(
                    if composition { TS_IE_COMPOSITION } else { 0 },
                    &wide,
                    &raw mut start,
                    &raw mut end,
                    &raw mut change,
                )
                .expect("TSF fixture insertion succeeds");
        }
    }

    fn tsf_reconvert(store: &ITextStoreACP2, start: i32, end: i32, text: &str) {
        let wide = wide(text);
        // SAFETY: the window-handle ownership, COM object lifetimes, and output-pointer validity are upheld by the surrounding Win32 host contract.
        unsafe {
            store
                .SetText(TS_IE_COMPOSITION, start, end, &wide)
                .expect("TSF fixture reconversion succeeds");
        }
    }

    fn composing_text(session: &EditingSession) -> String {
        let Some(range) = session.composing() else {
            return String::new();
        };
        let text = session.text();
        let start = utf16_to_byte(text, range.start);
        let end = utf16_to_byte(text, range.end);
        text[start..end].to_owned()
    }

    fn replay(fixture_source: &str, seed: usize) {
        let fixture: ImeFixture = toml::from_str(fixture_source).expect("IME fixture parses");
        let hwnd = super::super::hwnd_from_usize(seed);
        let (runtime, _value) = focus_field(&fixture.initial);
        publish_editing_snapshot(hwnd, runtime.renderer().focused_editor_snapshot());
        let store: ITextStoreACP2 = TextStore {
            hwnd: hwnd.0 as usize,
        }
        .into();
        for step in fixture.steps {
            match step {
                ImeStep::TsfCompose { text } => tsf_insert(&store, &text, true),
                ImeStep::TsfCommit { text } => tsf_insert(&store, &text, false),
                ImeStep::TsfReconvert { start, end, text } => {
                    tsf_reconvert(&store, start, end, &text);
                }
                ImeStep::ImmComposition { text } => imm_composition_text(hwnd, &text),
                ImeStep::ImmCommit { text } => imm_commit_text(hwnd, &text),
                ImeStep::Finish => imm_finish_composition(hwnd),
            }
        }
        let (text, composing, selection) = with_session(hwnd, |session| {
            (
                session.text().to_owned(),
                composing_text(session),
                session.selection(),
            )
        });
        SESSIONS.with(|sessions| {
            sessions.borrow_mut().remove(&(hwnd.0 as usize));
        });
        assert_eq!(text, fixture.final_text);
        assert_eq!(composing, fixture.final_composing);
        assert_eq!(selection, fixture.final_selection);
    }

    #[test]
    fn windows_tsf_pinyin_fixture_replays_through_text_store() {
        replay(
            include_str!("../../../tests/fixtures/ime/windows-tsf-pinyin.toml"),
            0x5010_0001,
        );
    }

    #[test]
    fn windows_imm_japanese_fixture_replays_through_imm_bridge() {
        replay(
            include_str!("../../../tests/fixtures/ime/windows-imm-japanese.toml"),
            0x5010_0002,
        );
    }

    #[test]
    fn windows_imm_hangul_fixture_replays_through_imm_bridge() {
        replay(
            include_str!("../../../tests/fixtures/ime/windows-imm-hangul.toml"),
            0x5010_0003,
        );
    }
}
