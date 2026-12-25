//! Self-healing logon-scoped Host discovery, session lifecycle and protected conversion dispatch.
#![allow(non_snake_case)]

use crate::candidate_popup::CandidatePopup;
use crate::candidate_session::CandidateSession;
use crate::edit::manual::ManualEdit;
use crate::edit::{EditPolicy, ProtectionProfile};
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle, ThreadId};
use std::time::{Duration, Instant};
use sumibi_core::candidate::CandidateItem;
use sumibi_core::{RequestId, Revision};
use sumibi_ipc::bootstrap::Mode;
use sumibi_ipc::conversion_log::{self, Recorder, Writer};
#[cfg(not(feature = "spike"))]
use sumibi_ipc::current_bootstrap_pipe_name;
#[cfg(feature = "spike")]
use sumibi_ipc::fixture_bootstrap_pipe_name as current_bootstrap_pipe_name;
use sumibi_ipc::job::{Request, Reservation};
use sumibi_ipc::worker::Worker;
use sumibi_ipc::Stop;
use windows::core::{Interface, Result, BOOL, GUID, PCWSTR};
use windows::Win32::Foundation::{
    E_FAIL, HINSTANCE, HWND, LPARAM, LRESULT, RPC_E_WRONG_THREAD, WPARAM,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::TextServices::*;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, GetWindowLongPtrW, PostMessageW,
    RegisterClassExW, SetWindowLongPtrW, UnregisterClassW, GWLP_USERDATA, HWND_MESSAGE, WM_APP,
    WM_NCDESTROY, WNDCLASSEXW,
};

pub const COMMAND_CONVERT: GUID = GUID::from_u128(0x42e4ca10_7cae_4a74_bf57_d497c5667a2c);
pub const CONVERT_KEY: TF_PRESERVEDKEY = TF_PRESERVEDKEY {
    uVKey: 0x4a, // 'J'
    uModifiers: TF_MOD_CONTROL,
};

const WM_SUMIBI_DRAIN: u32 = WM_APP + 42;
const CONVERSION_TIMEOUT: Duration = Duration::from_secs(15);

/// Lock-free observable state shared between the background IPC worker and the STA thread.
pub struct SharedSessionState {
    diagnostics: Option<Recorder>,
    connected: AtomicBool,
    allowed: AtomicBool,
    auto_allowed: AtomicBool,
    input: AtomicU64,
    settings: AtomicU64,
    authorization: AtomicU64,
    protection_profile: std::sync::atomic::AtomicU8,
}

impl SharedSessionState {
    fn new() -> Self {
        Self {
            diagnostics: None,
            connected: AtomicBool::new(false),
            allowed: AtomicBool::new(false),
            auto_allowed: AtomicBool::new(false),
            input: AtomicU64::new(1),
            settings: AtomicU64::new(0),
            authorization: AtomicU64::new(0),
            protection_profile: std::sync::atomic::AtomicU8::new(0),
        }
    }

    fn record(&self, request: Option<u64>, event: &'static str, detail: std::fmt::Arguments<'_>) {
        if let Some(log) = &self.diagnostics {
            log.record(request, event, detail, None);
        }
    }

    pub fn is_ready(&self) -> bool {
        self.connected.load(Ordering::Acquire) && self.allowed.load(Ordering::Acquire)
    }

    pub fn is_auto_allowed(&self) -> bool {
        self.connected.load(Ordering::Acquire) && self.auto_allowed.load(Ordering::Acquire)
    }

    pub fn is_input_monitored(&self) -> bool {
        self.allowed.load(Ordering::Acquire) || self.auto_allowed.load(Ordering::Acquire)
    }

    pub fn is_connected(&self) -> bool {
        self.connected.load(Ordering::Acquire)
    }

    pub fn revision(&self) -> Revision {
        Revision {
            input: self.input.load(Ordering::Acquire),
            settings: self.settings.load(Ordering::Acquire),
            authorization: self.authorization.load(Ordering::Acquire),
        }
    }

    pub fn protection_profile(&self) -> ProtectionProfile {
        match self.protection_profile.load(Ordering::Acquire) {
            1 => ProtectionProfile::Strict,
            _ => ProtectionProfile::Standard,
        }
    }

    pub fn set_protection_profile(&self, profile: ProtectionProfile) {
        let val = match profile {
            ProtectionProfile::Standard => 0,
            ProtectionProfile::Strict => 1,
        };
        self.protection_profile.store(val, Ordering::Release);
    }
}

enum WorkerCommand {
    Convert {
        current_result: Option<String>,
        auto_conversion: bool,
        request_id: u64,
        revision: Revision,
        text: String,
        deadline: Instant,
    },
}

enum WorkerEvent {
    Completed {
        request_id: u64,
        text: String,
        alternatives: Option<Vec<CandidateItem>>,
        skipped: bool,
    },
    Failed {
        request_id: u64,
    },
}

#[inline]
pub(crate) fn debug_log(msg: &str) {
    let wide: Vec<u16> = format!("[Sumibi-TIP] {msg}\0").encode_utf16().collect();
    unsafe {
        windows::Win32::System::Diagnostics::Debug::OutputDebugStringW(windows::core::PCWSTR(
            wide.as_ptr(),
        ));
    }
}

struct RetainedConversion {
    source: String,
    current: String,
    context: ITfContext,
    anchor: ITfRange,
    revision: Revision,
    deadline: Instant,
}

struct ConvertedText {
    source: String,
    current: String,
    ticket: ManualEdit,
    retained: Option<RetainedConversion>,
}

struct PendingEdit {
    id: u64,
    target: ConvertedText,
    additional: bool,
    auto_conversion: bool,
}

struct CandidateSelection {
    target: ConvertedText,
    session: CandidateSession,
    popup: CandidatePopup,
}

struct DrainSink {
    owner: ThreadId,
    manager: ITfThreadMgr,
    client: u32,
    state: Arc<SharedSessionState>,
    event_receiver: Receiver<WorkerEvent>,
    pending_ticket: RefCell<Option<PendingEdit>>,
    last_conversion: RefCell<Option<RetainedConversion>>,
    selection: RefCell<Option<CandidateSelection>>,
    run: Rc<RefCell<crate::run_record::RunRecord>>,
    auto_callback: RefCell<Option<Box<dyn Fn()>>>,
}

impl DrainSink {
    fn ready_for(&self, ticket: &ManualEdit, auto_conversion: bool) -> bool {
        let permitted = if auto_conversion {
            self.state.is_auto_allowed()
        } else {
            self.state.is_ready()
        };
        permitted && self.state.revision() == ticket.revision() && ticket.is_current()
    }

    fn apply(
        &self,
        target: ConvertedText,
        replacement: String,
        auto_conversion: bool,
    ) -> Result<()> {
        let ConvertedText { source, ticket, .. } = target;
        if !self.ready_for(&ticket, auto_conversion) {
            return Err(windows::Win32::Foundation::E_ABORT.into());
        }
        let context = ticket.context().clone();
        let request = ticket.request();
        let revision = ticket.revision();
        let (anchor, used_composition) = ticket.finish_retaining(
            &self.manager,
            self.client,
            request,
            revision,
            replacement.clone(),
            {
                let state = self.state.clone();
                move || {
                    let permitted = if auto_conversion {
                        state.is_auto_allowed()
                    } else {
                        state.is_ready()
                    };
                    permitted && state.revision() == revision
                }
            },
        )?;
        self.state.record(
            None,
            "composition_mode",
            format_args!(
                "{}",
                if used_composition {
                    "two_phase"
                } else {
                    "direct"
                }
            ),
        );
        // Capture a fresh edit ticket on the next hotkey. Some applications
        // update the selection only after the initial TSF write has returned.
        if let Some(anchor) = anchor {
            self.last_conversion.replace(Some(RetainedConversion {
                source,
                current: replacement,
                context,
                anchor,
                revision,
                deadline: Instant::now() + Duration::from_secs(60),
            }));
        } else {
            debug_log("Drain could not retain conversion range");
        }
        if auto_conversion {
            self.run.borrow_mut().clear();
        }
        Ok(())
    }

    fn drain(&self) -> Result<bool> {
        if self.owner != thread::current().id() {
            return Err(RPC_E_WRONG_THREAD.into());
        }
        let mut handled = false;
        while let Ok(event) = self.event_receiver.try_recv() {
            let request_id = match &event {
                WorkerEvent::Completed { request_id, .. } | WorkerEvent::Failed { request_id } => {
                    *request_id
                }
            };
            if !self
                .pending_ticket
                .borrow()
                .as_ref()
                .is_some_and(|pending| pending.id == request_id)
            {
                self.state.record(
                    Some(request_id),
                    "reply_ignored",
                    format_args!("request no longer pending"),
                );
                continue;
            }
            let Some(pending) = self.pending_ticket.take() else {
                continue;
            };
            let target = pending.target;
            if pending.additional && matches!(event, WorkerEvent::Failed { .. }) {
                if target.ticket.is_current() && self.state.revision() == target.ticket.revision() {
                    self.last_conversion.replace(target.retained);
                }
                continue;
            }
            if !self.ready_for(&target.ticket, pending.auto_conversion) {
                self.state.record(
                    Some(request_id),
                    "reply_discarded",
                    format_args!(
                    "connected={}, allowed={}, auto_allowed={}, revision_matches={}, expired={}, invalidated_by={:?}",
                    self.state.is_connected(), self.state.allowed.load(Ordering::Acquire),
                    self.state.auto_allowed.load(Ordering::Acquire),
                    self.state.revision() == target.ticket.revision(),
                    Instant::now() >= target.ticket.deadline(), target.ticket.invalidation_reason()
                ),
                );
                debug_log("Drain discarded stale target");
                continue;
            }
            match event {
                WorkerEvent::Completed { skipped: true, .. } if pending.auto_conversion => {
                    self.state.record(
                        Some(request_id),
                        "auto_skipped",
                        format_args!("decisions predicate skipped non-Japanese text"),
                    );
                    debug_log("Auto-conversion skipped by Decisions API");
                    handled = true;
                }
                WorkerEvent::Completed {
                    text,
                    alternatives: None,
                    skipped: false,
                    ..
                } if !pending.additional => match self.apply(target, text, pending.auto_conversion)
                {
                    Ok(()) => {
                        self.state.record(
                            Some(request_id),
                            "text_applied",
                            format_args!("initial conversion"),
                        );
                        handled = true;
                    }
                    Err(error) => {
                        self.state.record(
                            Some(request_id),
                            "edit_rejected",
                            format_args!("HRESULT 0x{:08x}", error.code().0 as u32),
                        );
                        debug_log(&format!(
                            "Drain edit rejected: HRESULT 0x{:08x}",
                            error.code().0 as u32
                        ));
                    }
                },
                WorkerEvent::Completed {
                    alternatives: Some(items),
                    ..
                } if pending.additional && items.len() > 1 => {
                    if target.ticket.source().ok().as_deref() != Some(&target.current) {
                        self.state.record(
                            Some(request_id),
                            "candidates_discarded",
                            format_args!("current text no longer matches"),
                        );
                        continue;
                    }
                    let session = CandidateSession::new(
                        target.source.clone(),
                        target.current.clone(),
                        items,
                        request_id,
                    );
                    let bounds = target.ticket.candidate_bounds().ok();
                    let mut displayed = false;
                    if self.ready_for(&target.ticket, false) {
                        if let Ok(popup) = CandidatePopup::new(bounds, &session) {
                            self.selection.replace(Some(CandidateSelection {
                                target,
                                session,
                                popup,
                            }));
                            self.state.record(
                                Some(request_id),
                                "candidates_displayed",
                                format_args!("popup shown"),
                            );
                            debug_log("Drain displayed additional candidates");
                            displayed = true;
                        }
                    }
                    handled |= displayed;
                    if !displayed {
                        self.state.record(
                            Some(request_id),
                            "candidates_not_displayed",
                            format_args!("popup failed or target became stale"),
                        );
                    }
                }
                _ if pending.additional => {
                    self.state.record(
                        Some(request_id),
                        "no_additional_candidates",
                        format_args!("current result only"),
                    );
                    debug_log("Drain received no additional candidates");
                    self.last_conversion.replace(target.retained);
                }
                _ => {}
            }
        }
        Ok(handled)
    }

    fn cancel_pending(&self) {
        if let Some(mut pending) = self.pending_ticket.take() {
            self.state.record(
                Some(pending.id),
                "request_cancelled",
                format_args!("pending edit cleared"),
            );
            let _ = pending.target.ticket.cancel();
        }
    }

    fn cancel_auto_pending(&self) {
        let is_auto = self
            .pending_ticket
            .borrow()
            .as_ref()
            .is_some_and(|pending| pending.auto_conversion);
        if is_auto {
            self.cancel_pending();
        }
    }

    fn expire_targets(&self) {
        let expired = self
            .last_conversion
            .borrow()
            .as_ref()
            .is_some_and(|target| {
                Instant::now() >= target.deadline || self.state.revision() != target.revision
            });
        if expired {
            self.last_conversion.take();
        }
        self.expire_selection();
    }

    fn expire_selection(&self) {
        let expired = self
            .selection
            .borrow()
            .as_ref()
            .is_some_and(|selection| !self.ready_for(&selection.target.ticket, false));
        if expired {
            self.selection.take();
        }
    }

    fn candidate_key(&self, context: Option<&ITfContext>, vk: u32, test: bool) -> bool {
        self.expire_selection();
        let Some(mut active) = self.selection.take() else {
            return false;
        };
        let same_context = context.is_some_and(|context| {
            let token = context_token(context);
            token != 0 && token == context_token(active.target.ticket.context())
        });
        if !same_context || command_modifier() {
            return false;
        }
        let digit = char::from_u32(vk).filter(|digit| digit.is_ascii_digit());
        let accepted = match vk {
            0x0d | 0x1b | 0x26 | 0x28 => true,
            _ => digit.is_some_and(|digit| active.session.digit_index(digit).is_some()),
        };
        if !accepted {
            return false;
        }
        if test {
            self.selection.replace(Some(active));
            return true;
        }
        match vk {
            0x26 | 0x28 => {
                if vk == 0x26 {
                    active.session.prev();
                } else {
                    active.session.next();
                }
                active.popup.render(&active.session);
                self.selection.replace(Some(active));
            }
            0x1b => {
                self.last_conversion.replace(active.target.retained);
            }
            _ => {
                if let Some(digit) = digit {
                    active.session.select_digit(digit);
                }
                if let Some(text) = active.session.confirm() {
                    if text == active.target.current {
                        self.last_conversion.replace(active.target.retained);
                    } else {
                        let _ = self.apply(active.target, text, false);
                    }
                }
            }
        }
        true
    }
}

struct DrainWindow {
    hwnd: HWND,
    class_name: Vec<u16>,
}

impl DrainWindow {
    fn create(sink: *const DrainSink) -> Option<Self> {
        let instance = unsafe { GetModuleHandleW(None).ok()? };
        let hinstance: HINSTANCE = instance.into();
        let class_name_str = format!("Sumibi.TipDrain.{:x}\0", sink as usize);
        let class_name: Vec<u16> = class_name_str.encode_utf16().collect();

        let wnd_class = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(drain_window_proc),
            hInstance: hinstance,
            lpszClassName: PCWSTR(class_name.as_ptr()),
            ..Default::default()
        };

        let atom = unsafe { RegisterClassExW(&wnd_class) };
        if atom == 0 {
            return None;
        }

        let hwnd = unsafe {
            CreateWindowExW(
                Default::default(),
                PCWSTR(class_name.as_ptr()),
                PCWSTR::null(),
                Default::default(),
                0,
                0,
                0,
                0,
                Some(HWND_MESSAGE),
                None,
                Some(hinstance),
                None,
            )
        };

        if let Ok(hwnd) = hwnd {
            unsafe {
                let _ = SetWindowLongPtrW(hwnd, GWLP_USERDATA, sink as isize);
            }
            Some(Self { hwnd, class_name })
        } else {
            unsafe {
                let _ = UnregisterClassW(PCWSTR(class_name.as_ptr()), Some(hinstance));
            }
            None
        }
    }

    fn destroy(&mut self) {
        unsafe {
            let instance: Option<HINSTANCE> = GetModuleHandleW(None).ok().map(Into::into);
            let _ = SetWindowLongPtrW(self.hwnd, GWLP_USERDATA, 0);
            let _ = DestroyWindow(self.hwnd);
            let _ = UnregisterClassW(PCWSTR(self.class_name.as_ptr()), instance);
        }
    }
}

unsafe extern "system" fn drain_window_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_SUMIBI_DRAIN => {
            let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const DrainSink;
            if !ptr.is_null() {
                let sink = unsafe { &*ptr };
                let _ = sink.drain();
                if sink.selection.borrow().is_some() || sink.last_conversion.borrow().is_some() {
                    unsafe {
                        windows::Win32::UI::WindowsAndMessaging::SetTimer(Some(hwnd), 1, 250, None);
                    }
                }
            }
            LRESULT(0)
        }
        windows::Win32::UI::WindowsAndMessaging::WM_TIMER => {
            let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const DrainSink;
            if let Some(sink) = unsafe { ptr.as_ref() } {
                if wparam.0 == 2 {
                    unsafe {
                        let _ = windows::Win32::UI::WindowsAndMessaging::KillTimer(Some(hwnd), 2);
                    }
                    if let Some(cb) = sink.auto_callback.borrow().as_ref() {
                        cb();
                    }
                } else {
                    sink.expire_targets();
                    if sink.selection.borrow().is_none() && sink.last_conversion.borrow().is_none()
                    {
                        unsafe {
                            let _ =
                                windows::Win32::UI::WindowsAndMessaging::KillTimer(Some(hwnd), 1);
                        }
                    }
                }
            }
            LRESULT(0)
        }
        WM_NCDESTROY => unsafe {
            let _ = SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            DefWindowProcW(hwnd, msg, wparam, lparam)
        },
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

/// Layout translation of a key press using the current shift/caps state and
/// without consuming dead-key state (flag 0x4). `None` for non-character keys.
fn translate_key(vk: u32, flags: isize) -> Option<u16> {
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        GetKeyState, GetKeyboardLayout, ToUnicodeEx, VK_CAPITAL, VK_CONTROL, VK_MENU, VK_SHIFT,
    };
    let mut state = [0u8; 256];
    for key in [VK_SHIFT, VK_CONTROL, VK_MENU, VK_CAPITAL] {
        // SAFETY: reads the calling thread's keyboard state only.
        state[key.0 as usize] = unsafe { GetKeyState(key.0 as i32) } as u8;
    }
    let scan = ((flags >> 16) & 0xff) as u32;
    let mut buffer = [0u16; 4];
    // SAFETY: all buffers are live for the call; flag 0x4 leaves the
    // thread's keyboard (dead-key) state unchanged.
    let count = unsafe {
        ToUnicodeEx(
            vk,
            scan,
            &state,
            &mut buffer,
            0x4,
            Some(GetKeyboardLayout(0)),
        )
    };
    (count == 1).then_some(buffer[0])
}

/// Ctrl, Alt or Windows key held: a command, not text.
fn command_modifier() -> bool {
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        GetKeyState, VK_CONTROL, VK_LWIN, VK_MENU, VK_RWIN,
    };
    // SAFETY: reads the calling thread's keyboard state only.
    [VK_CONTROL, VK_MENU, VK_LWIN, VK_RWIN]
        .iter()
        .any(|key| unsafe { GetKeyState(key.0 as i32) } < 0)
}

#[derive(Default)]
struct CommandSlotState {
    pending: Option<WorkerCommand>,
    closed: bool,
}

/// Bounded 1-slot latest-wins command handoff so stale auto-conversion bursts
/// never block or drop a subsequent manual Ctrl+J request.
#[derive(Default)]
struct CommandSlot {
    inner: Mutex<CommandSlotState>,
    wake: Condvar,
}

impl CommandSlot {
    fn push(&self, command: WorkerCommand) -> bool {
        let Ok(mut guard) = self.inner.lock() else {
            return false;
        };
        if guard.closed {
            return false;
        }
        guard.pending = Some(command);
        self.wake.notify_one();
        true
    }

    fn take(&self) -> Option<WorkerCommand> {
        let Ok(mut guard) = self.inner.lock() else {
            return None;
        };
        guard.pending.take()
    }

    fn wait_timeout(&self, timeout: Duration) -> std::result::Result<Option<WorkerCommand>, ()> {
        let Ok(mut guard) = self.inner.lock() else {
            return Err(());
        };
        if guard.pending.is_none() && !guard.closed {
            let (updated, _) = self.wake.wait_timeout(guard, timeout).map_err(|_| ())?;
            guard = updated;
        }
        if let Some(command) = guard.pending.take() {
            return Ok(Some(command));
        }
        if guard.closed {
            return Err(());
        }
        Ok(None)
    }

    fn close(&self) {
        if let Ok(mut guard) = self.inner.lock() {
            guard.closed = true;
            guard.pending = None;
            self.wake.notify_all();
        }
    }
}

pub struct TipHostSession {
    owner: ThreadId,
    manager: ITfThreadMgr,
    client: u32,
    state: Arc<SharedSessionState>,
    stop: Stop,
    command_slot: Arc<CommandSlot>,
    sink: Rc<DrainSink>,
    worker_thread: RefCell<Option<JoinHandle<()>>>,
    preserved_registered: Cell<bool>,
    next_request_id: Rc<Cell<u64>>,
    drain_window: RefCell<Option<DrainWindow>>,
    /// Passive romaji run for caret conversion (ADR 0104); owner thread only.
    run: Rc<RefCell<crate::run_record::RunRecord>>,
    last_context: Rc<RefCell<Option<ITfContext>>>,
    auto_timer_armed: Rc<Cell<bool>>,
    last_auto_text: Rc<RefCell<Option<String>>>,
}

/// Identity token of a TSF context: the IUnknown identity of the object, so
/// every interface/proxy of the same context maps to one value. Never
/// dereferenced.
fn context_token(context: &ITfContext) -> usize {
    context
        .cast::<windows::core::IUnknown>()
        .map(|unknown| unknown.as_raw() as usize)
        .unwrap_or(0)
}

fn is_emacs_executable_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "emacs.exe" | "runemacs.exe" | "emacs-w32.exe"
    )
}

fn should_passthrough_ctrl_j() -> bool {
    std::env::current_exe()
        .ok()
        .and_then(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .map(is_emacs_executable_name)
        })
        .unwrap_or(false)
}

impl TipHostSession {
    /// Start the autonomous session manager and register the conversion hotkey.
    pub fn start(manager: &ITfThreadMgr, client: u32) -> Result<Self> {
        let stop = Stop::new().map_err(|_| windows::core::Error::from(E_FAIL))?;
        let (recorder, writer) = conversion_log::channel();
        let mut state = SharedSessionState::new();
        state.diagnostics = Some(recorder);
        let state = Arc::new(state);

        let command_slot = Arc::new(CommandSlot::default());
        let (evt_tx, evt_rx) = mpsc::sync_channel(4);

        let run = Rc::new(RefCell::new(crate::run_record::RunRecord::default()));
        let last_context = Rc::new(RefCell::new(None));
        let auto_timer_armed = Rc::new(Cell::new(false));
        let last_auto_text = Rc::new(RefCell::new(None));
        let next_request_id: Rc<Cell<u64>> = Rc::new(Cell::new(0));

        let sink = Rc::new(DrainSink {
            owner: thread::current().id(),
            manager: manager.clone(),
            client,
            state: state.clone(),
            event_receiver: evt_rx,
            pending_ticket: RefCell::new(None),
            last_conversion: RefCell::new(None),
            selection: RefCell::new(None),
            run: run.clone(),
            auto_callback: RefCell::new(None),
        });

        let drain_window = DrainWindow::create(Rc::as_ptr(&sink));
        let drain_hwnd = drain_window.as_ref().map(|w| w.hwnd.0 as isize);

        {
            let sink_weak = Rc::downgrade(&sink);
            let manager_cb = manager.clone();
            let state_cb = state.clone();
            let command_slot_cb = command_slot.clone();
            let run_cb = run.clone();
            let ctx_cb = last_context.clone();
            let armed_cb = auto_timer_armed.clone();
            let last_auto_cb = last_auto_text.clone();
            let req_id_cb = next_request_id.clone();
            sink.auto_callback.replace(Some(Box::new(move || {
                armed_cb.set(false);
                let Some(sink) = sink_weak.upgrade() else {
                    return;
                };
                if !state_cb.is_auto_allowed() {
                    return;
                }
                if sink.pending_ticket.borrow().is_some() || sink.selection.borrow().is_some() {
                    return;
                }
                let Some(context) = ctx_cb.borrow().clone() else {
                    return;
                };
                let token = context_token(&context);
                let Some(recorded) = run_cb.borrow().snapshot(token) else {
                    return;
                };
                let edit_policy = Rc::new(Cell::new(EditPolicy {
                    revision: state_cb.revision(),
                    allowed: true,
                    profile: state_cb.protection_profile(),
                }));
                let request_id = req_id_cb.get().wrapping_add(1).max(1);
                req_id_cb.set(request_id);
                let deadline = Instant::now() + CONVERSION_TIMEOUT;
                let Ok(mut ticket) = ManualEdit::capture_with_run(
                    &manager_cb,
                    &context,
                    client,
                    edit_policy,
                    RequestId(request_id.into()),
                    request_id.into(),
                    deadline,
                    Some(recorded),
                ) else {
                    return;
                };
                let Ok(source) = ticket.source() else {
                    let _ = ticket.cancel();
                    return;
                };
                if source.trim().is_empty()
                    || last_auto_cb
                        .borrow()
                        .as_deref()
                        .is_some_and(|prev| prev == source)
                {
                    let _ = ticket.cancel();
                    return;
                }
                last_auto_cb.replace(Some(source.clone()));
                let target = ConvertedText {
                    source: source.clone(),
                    current: String::new(),
                    ticket,
                    retained: None,
                };
                let command = WorkerCommand::Convert {
                    request_id,
                    revision: target.ticket.revision(),
                    text: source,
                    current_result: None,
                    auto_conversion: true,
                    deadline: target
                        .ticket
                        .deadline()
                        .min(Instant::now() + CONVERSION_TIMEOUT),
                };
                sink.pending_ticket.replace(Some(PendingEdit {
                    id: request_id,
                    target,
                    additional: false,
                    auto_conversion: true,
                }));
                if !command_slot_cb.push(command) {
                    sink.cancel_pending();
                } else {
                    state_cb.record(
                        Some(request_id),
                        "auto_dispatched",
                        format_args!("200ms window elapsed"),
                    );
                }
            })));
        }

        let thread_state = state.clone();
        let thread_stop = stop.clone();

        let worker_commands = command_slot.clone();
        let worker_thread = thread::Builder::new()
            .name("sumibi-tip-session".into())
            .spawn(move || {
                worker_loop(
                    thread_state,
                    thread_stop,
                    worker_commands,
                    evt_tx,
                    drain_hwnd,
                    writer,
                );
            })
            .map_err(|_| windows::core::Error::from(E_FAIL))?;

        let session = Self {
            owner: thread::current().id(),
            manager: manager.clone(),
            client,
            state,
            stop,
            command_slot,
            sink,
            worker_thread: RefCell::new(Some(worker_thread)),
            preserved_registered: Cell::new(false),
            next_request_id,
            drain_window: RefCell::new(drain_window),
            run,
            last_context,
            auto_timer_armed,
            last_auto_text,
        };

        // Register preserved key (Ctrl+J), except in Emacs where Ctrl+J must pass through.
        if should_passthrough_ctrl_j() {
            debug_log("Skipping Ctrl+J preserved key registration for Emacs process");
        } else {
            session.register_preserved_key()?;
        }

        Ok(session)
    }

    pub fn state(&self) -> &Arc<SharedSessionState> {
        &self.state
    }

    fn register_preserved_key(&self) -> Result<()> {
        if self.owner != thread::current().id() {
            return Err(RPC_E_WRONG_THREAD.into());
        }
        if self.preserved_registered.get() {
            return Ok(());
        }
        let keys: ITfKeystrokeMgr = self.manager.cast()?;
        let res = unsafe {
            keys.PreserveKey(
                self.client,
                &COMMAND_CONVERT,
                &CONVERT_KEY,
                &"Sumibi conversion".encode_utf16().collect::<Vec<_>>(),
            )
        };
        if let Err(error) = res {
            let code = error.code().0 as u32;
            if code != 0x80040205 && code != 0x80040503 {
                return Err(error);
            }
        }
        self.preserved_registered.set(true);
        Ok(())
    }

    fn unregister_preserved_key(&self) -> Result<()> {
        if self.owner != thread::current().id() {
            return Err(RPC_E_WRONG_THREAD.into());
        }
        if !self.preserved_registered.get() {
            return Ok(());
        }
        let keys: ITfKeystrokeMgr = self.manager.cast()?;
        unsafe {
            keys.UnpreserveKey(&COMMAND_CONVERT, &CONVERT_KEY)?;
        }
        self.preserved_registered.set(false);
        Ok(())
    }

    /// Discard the passive romaji run (focus loss, deactivation, boundaries).
    pub fn clear_run(&self) {
        self.clear_run_with_reason("clear_run");
    }

    /// Discard the passive romaji run and record a diagnostic reason if non-empty.
    pub fn clear_run_with_reason(&self, reason: &str) {
        if self.owner == thread::current().id() {
            let prev_len = self.run.borrow().len();
            if prev_len > 0 {
                self.state.record(
                    None,
                    "run_cleared",
                    format_args!("reason={reason}, prev_len={prev_len}"),
                );
            }
            self.run.borrow_mut().clear();
            self.sink.selection.take();
            self.sink.last_conversion.take();
            self.sink.cancel_pending();
        }
    }

    fn arm_auto_timer(&self) {
        if self.auto_timer_armed.get() {
            return;
        }
        if let Some(window) = self.drain_window.borrow().as_ref() {
            unsafe {
                let _ = windows::Win32::UI::WindowsAndMessaging::SetTimer(
                    Some(window.hwnd),
                    2,
                    sumibi_core::decisions::WINDOW_DURATION_MS as u32,
                    None,
                );
            }
            self.auto_timer_armed.set(true);
        }
    }

    fn kill_auto_timer(&self) {
        if !self.auto_timer_armed.replace(false) {
            return;
        }
        if let Some(window) = self.drain_window.borrow().as_ref() {
            unsafe {
                let _ = windows::Win32::UI::WindowsAndMessaging::KillTimer(Some(window.hwnd), 2);
            }
        }
    }

    /// Observe one key press without ever consuming it. Records only romaji
    /// units, and only while the Host session is ready and the context passes
    /// the metadata-only status gate; every other key is a boundary.
    pub fn observe_key(&self, context: Option<&ITfContext>, vk: u32, flags: isize) {
        if self.owner != thread::current().id() {
            return;
        }
        if vk == 0x4a
            && unsafe { windows::Win32::UI::Input::KeyboardAndMouse::GetKeyState(0x11) < 0 }
        {
            self.state.record(
                None,
                "ctrl_j_observed",
                format_args!("context={}", context.is_some()),
            );
        }
        // Ctrl and Ctrl+J are part of a repeat conversion gesture.
        if !matches!(vk, 0x11 | 0xa2 | 0xa3)
            && !(vk == 0x4a
                && unsafe { windows::Win32::UI::Input::KeyboardAndMouse::GetKeyState(0x11) < 0 })
        {
            self.sink.last_conversion.take();
        }
        let Some(context) = context else {
            self.kill_auto_timer();
            self.last_context.take();
            self.last_auto_text.take();
            let prev_len = self.run.borrow().len();
            if prev_len > 0 {
                self.state.record(
                    None,
                    "run_cleared",
                    format_args!("reason=no_context, prev_len={prev_len}"),
                );
            }
            self.run.borrow_mut().clear();
            return;
        };
        let token = context_token(context);
        let is_ready = self.state.is_input_monitored();
        let status_res = unsafe { context.GetStatus() };
        let status_ok = status_res
            .as_ref()
            .map(|status| {
                crate::protection::input_status_denial_with_profile(
                    *status,
                    self.state.protection_profile(),
                )
                .is_none()
            })
            .unwrap_or(false);
        let gated = is_ready && status_ok;
        if !gated {
            debug_log(&format!(
                "Key observed: gated=false (is_ready={is_ready} [connected={}, allowed={}, auto_allowed={}], status_ok={status_ok})",
                self.state.is_connected(),
                self.state.allowed.load(Ordering::Acquire),
                self.state.auto_allowed.load(Ordering::Acquire)
            ));
            self.kill_auto_timer();
            self.last_context.take();
            self.last_auto_text.take();
            let prev_len = self.run.borrow().len();
            if prev_len > 0 {
                self.state.record(
                    None,
                    "run_cleared",
                    format_args!(
                        "reason=not_gated, prev_len={prev_len}, is_ready={is_ready}, status_ok={status_ok}"
                    ),
                );
            }
            self.run.borrow_mut().clear();
            return;
        }
        self.last_context.replace(Some(context.clone()));
        let cmd_mod = command_modifier();
        let action = crate::run_record::classify(vk, translate_key(vk, flags), cmd_mod);
        if !matches!(action, crate::run_record::KeyAction::Ignore) {
            self.sink.cancel_auto_pending();
            self.state.input.fetch_add(1, Ordering::AcqRel);
            self.last_auto_text.take();
        }
        let mut record = self.run.borrow_mut();
        let prev_len = record.len();
        let prev_context = record.context();
        record.apply(token, action);
        let len = record.len();
        drop(record);
        if prev_len > 0 {
            if action == crate::run_record::KeyAction::Clear {
                self.state.record(
                    None,
                    "run_cleared",
                    format_args!(
                        "reason=key_clear, prev_len={prev_len}, vk=0x{vk:x}, cmd_mod={cmd_mod}"
                    ),
                );
            } else if !matches!(action, crate::run_record::KeyAction::Ignore)
                && prev_context != 0
                && prev_context != token
            {
                self.state.record(
                    None,
                    "run_cleared",
                    format_args!("reason=context_changed, prev_len={prev_len}, new_len={len}"),
                );
            }
        }
        if len > 0 && self.state.is_auto_allowed() {
            if !matches!(action, crate::run_record::KeyAction::Ignore) {
                self.arm_auto_timer();
            }
        } else if len == 0 {
            self.kill_auto_timer();
            self.last_auto_text.take();
        }
        debug_log(&format!(
            "Key observed: gated=true, action={}, run_units={}",
            action.label(),
            len
        ));
    }

    pub(crate) fn candidate_key(&self, context: Option<&ITfContext>, vk: u32, test: bool) -> bool {
        self.owner == thread::current().id() && self.sink.candidate_key(context, vk, test)
    }

    /// Handle preserved hotkey event safely. Returns Ok(TRUE) if conversion is admitted and dispatched.
    pub fn on_preserved_key(&self, context: Option<&ITfContext>, key: &GUID) -> Result<BOOL> {
        if self.owner != thread::current().id() {
            return Err(RPC_E_WRONG_THREAD.into());
        }
        if *key != COMMAND_CONVERT || should_passthrough_ctrl_j() {
            return Ok(false.into());
        }
        self.kill_auto_timer();
        self.sink.cancel_auto_pending();

        let request_id = self.next_request_id.get().wrapping_add(1).max(1);
        self.next_request_id.set(request_id);
        self.state
            .record(Some(request_id), "ctrl_j", format_args!("received"));

        // 1. Consent gate: if not allowed, ignore key immediately (never read text!).
        // If allowed is true while connected is transiently false (IPC reconnect),
        // admit the command into CommandSlot so worker_loop executes it once connected.
        if !self.state.allowed.load(Ordering::Acquire) {
            self.state.record(
                Some(request_id),
                "hotkey_ignored",
                format_args!(
                    "connected={}, allowed={}",
                    self.state.is_connected(),
                    self.state.allowed.load(Ordering::Acquire)
                ),
            );
            debug_log("Preserved key ignored: host session is not allowed");
            return Ok(false.into());
        }

        let Some(context) = context else {
            self.state.record(
                Some(request_id),
                "hotkey_ignored",
                format_args!("no TSF context"),
            );
            debug_log("Preserved key ignored: TSF context is None");
            return Ok(false.into());
        };

        self.sink.selection.take();
        if self
            .sink
            .pending_ticket
            .borrow()
            .as_ref()
            .is_some_and(|pending| pending.additional)
        {
            self.state.record(
                Some(request_id),
                "hotkey_ignored",
                format_args!("additional candidates pending"),
            );
            return Ok(true.into());
        }
        if let Some(retained) = self.sink.last_conversion.take() {
            let token = context_token(context);
            if token != 0
                && token == context_token(&retained.context)
                && self.state.revision() == retained.revision
                && Instant::now() < retained.deadline
            {
                let policy = Rc::new(Cell::new(EditPolicy {
                    revision: retained.revision,
                    allowed: true,
                    profile: self.state.protection_profile(),
                }));
                match ManualEdit::capture_target(
                    &self.manager,
                    context,
                    self.client,
                    policy,
                    RequestId(request_id.into()),
                    request_id.into(),
                    retained.deadline,
                    Some(retained.current.encode_utf16().collect()),
                    Some(retained.anchor.clone()),
                ) {
                    Ok(ticket) => {
                        debug_log("Preserved key dispatching additional candidates");
                        return Ok(self
                            .dispatch(
                                request_id,
                                ConvertedText {
                                    source: retained.source.clone(),
                                    current: retained.current.clone(),
                                    ticket,
                                    retained: Some(retained),
                                },
                                true,
                            )
                            .into());
                    }
                    Err(error) => {
                        self.state.record(
                            Some(request_id),
                            "reconversion_capture_rejected",
                            format_args!("HRESULT 0x{:08x}", error.code().0 as u32),
                        );
                        debug_log(&format!(
                            "Preserved key reconversion capture rejected: HRESULT 0x{:08x}",
                            error.code().0 as u32
                        ));
                    }
                }
            } else {
                self.state.record(
                    Some(request_id),
                    "reconversion_target_stale",
                    format_args!("context, revision or deadline changed"),
                );
            }
        }

        // Log non-confidential TSF protection diagnostics for manual app verification
        if let Ok(status) = unsafe { context.GetStatus() } {
            let denial = crate::protection::input_status_denial_with_profile(
                status,
                self.state.protection_profile(),
            );
            self.state.record(
                Some(request_id),
                "input_status",
                format_args!(
                    "dyn=0x{:08x}, stat=0x{:08x}, denial={denial:?}",
                    status.dwDynamicFlags, status.dwStaticFlags
                ),
            );
            debug_log(&format!(
                "Preserved key status: dyn=0x{:08x}, stat=0x{:08x}, denial={:?}",
                status.dwDynamicFlags, status.dwStaticFlags, denial
            ));
        } else {
            self.state.record(
                Some(request_id),
                "input_status_unavailable",
                format_args!("TSF query failed"),
            );
            debug_log("Preserved key status query failed");
        }

        if let Ok(compartments) = context.cast::<ITfCompartmentMgr>() {
            let kbd_disabled =
                unsafe { compartments.GetCompartment(&GUID_COMPARTMENT_KEYBOARD_DISABLED) }
                    .and_then(|c| unsafe { c.GetValue() })
                    .map(|v| unsafe { v.Anonymous.Anonymous.Anonymous.lVal })
                    .unwrap_or(-1);
            let empty_ctx = unsafe { compartments.GetCompartment(&GUID_COMPARTMENT_EMPTYCONTEXT) }
                .and_then(|c| unsafe { c.GetValue() })
                .map(|v| unsafe { v.Anonymous.Anonymous.Anonymous.lVal })
                .unwrap_or(-1);
            self.state.record(
                Some(request_id),
                "input_compartments",
                format_args!("keyboard_disabled={kbd_disabled}, empty_context={empty_ctx}"),
            );
            debug_log(&format!(
                "Preserved key compartments: kbd_disabled={kbd_disabled}, empty_ctx={empty_ctx}"
            ));
        }

        // Retain the verified run without changing the application's caret.
        // An explicit selection takes precedence; the record is single-use.
        let recorded = self.run.borrow_mut().take(context_token(context));
        self.state.record(
            Some(request_id),
            "recorded_run",
            format_args!("utf16_units={:?}", recorded.as_ref().map(Vec::len)),
        );
        // 2. Capture selection and check protection inside an edit session
        let edit_policy = Rc::new(Cell::new(EditPolicy {
            revision: self.state.revision(),
            allowed: true,
            profile: self.state.protection_profile(),
        }));

        let deadline = Instant::now() + CONVERSION_TIMEOUT;
        let ticket = match ManualEdit::capture_with_run(
            &self.manager,
            context,
            self.client,
            edit_policy,
            RequestId(request_id.into()),
            request_id.into(),
            deadline,
            recorded,
        ) {
            Ok(ticket) => ticket,
            Err(error) => {
                self.state.record(
                    Some(request_id),
                    "capture_rejected",
                    format_args!("HRESULT 0x{:08x}", error.code().0 as u32),
                );
                debug_log(&format!(
                    "Preserved key capture rejected: HRESULT 0x{:08x}",
                    error.code().0 as u32
                ));
                return Ok(false.into());
            }
        };

        let text = match ticket.source() {
            Ok(source) => source,
            Err(error) => {
                self.state.record(
                    Some(request_id),
                    "source_rejected",
                    format_args!("HRESULT 0x{:08x}", error.code().0 as u32),
                );
                debug_log(&format!(
                    "Preserved key source rejected: HRESULT 0x{:08x}",
                    error.code().0 as u32
                ));
                return Ok(false.into());
            }
        };

        Ok(self
            .dispatch(
                request_id,
                ConvertedText {
                    source: text,
                    current: String::new(),
                    ticket,
                    retained: None,
                },
                false,
            )
            .into())
    }

    fn dispatch(&self, request_id: u64, target: ConvertedText, additional: bool) -> bool {
        if let Some(log) = &self.state.diagnostics {
            log.record(
                Some(request_id),
                "input_verified",
                format_args!("additional={additional}"),
                Some(&target.source),
            );
        }
        let command = WorkerCommand::Convert {
            request_id,
            revision: target.ticket.revision(),
            text: target.source.clone(),
            current_result: additional.then(|| target.current.clone()),
            auto_conversion: false,
            deadline: target
                .ticket
                .deadline()
                .min(Instant::now() + CONVERSION_TIMEOUT),
        };
        self.sink.pending_ticket.replace(Some(PendingEdit {
            id: request_id,
            target,
            additional,
            auto_conversion: false,
        }));
        if !self.command_slot.push(command) {
            self.state.record(
                Some(request_id),
                "dispatch_failed",
                format_args!("worker queue unavailable"),
            );
            self.sink.cancel_pending();
            return false;
        }
        self.state.record(
            Some(request_id),
            "dispatched",
            format_args!("additional={additional}"),
        );
        true
    }

    /// Drain completed conversion events on the STA thread and apply text replacement.
    pub fn drain(&self) -> Result<bool> {
        self.sink.drain()
    }

    /// Stop the session gracefully.
    pub fn close(&self) -> Result<()> {
        self.clear_run();
        let _ = self.unregister_preserved_key();
        if let Some(mut window) = self.drain_window.borrow_mut().take() {
            window.destroy();
        }
        self.sink.cancel_pending();
        self.command_slot.close();
        let _ = self.stop.cancel();
        if let Some(thread) = self.worker_thread.borrow_mut().take() {
            let _ = thread.join();
        }
        Ok(())
    }
}

impl Drop for TipHostSession {
    fn drop(&mut self) {
        let _ = self.close();
    }
}

fn notify_drain(hwnd: Option<isize>, request_id: u64) {
    if let Some(hwnd_val) = hwnd {
        unsafe {
            let _ = PostMessageW(
                Some(HWND(hwnd_val as *mut _)),
                WM_SUMIBI_DRAIN,
                WPARAM(request_id as usize),
                LPARAM(0),
            );
        }
    }
}

fn worker_loop(
    state: Arc<SharedSessionState>,
    stop: Stop,
    commands: Arc<CommandSlot>,
    event_sender: SyncSender<WorkerEvent>,
    drain_hwnd: Option<isize>,
    mut diagnostics: Writer,
) {
    let mut current_worker: Option<Worker> = None;
    let mut pending_command: Option<WorkerCommand> = None;
    let mut attempted = false;
    let mut consecutive_failures: u32 = 0;
    let mut protocol_mismatch = false;

    while !stop.is_cancelled().unwrap_or(true) {
        diagnostics.poll();
        // 1. Ensure worker connection
        if current_worker.is_none() || current_worker.as_ref().is_some_and(|w| w.is_closed()) {
            if pending_command.is_none() {
                state.connected.store(false, Ordering::Release);
            }
            current_worker = None;

            // Preparation failures also clear current_worker. Throttle every
            // retry, including failures before the first policy arrives, unless
            // we intentionally closed the worker to run a superseding command.
            if attempted && pending_command.is_none() {
                let wait = if protocol_mismatch {
                    Duration::from_secs(30)
                } else {
                    Duration::from_millis(500)
                        .saturating_mul(1u32 << consecutive_failures.min(4))
                        .min(Duration::from_secs(10))
                };
                let steps = (wait.as_millis() / 50).max(1) as usize;
                for _ in 0..steps {
                    if stop.is_cancelled().unwrap_or(true) {
                        return;
                    }
                    thread::sleep(Duration::from_millis(50));
                }
            }
            attempted = true;
            protocol_mismatch = false;

            match current_bootstrap_pipe_name() {
                Ok(pipe_name) => {
                    debug_log(&format!("bootstrap pipe name resolved: {pipe_name}"));
                    match Reservation::acquire() {
                        Ok(reservation) => {
                            let deadline = Instant::now() + Duration::from_secs(3);
                            match Worker::prepare_discovery(reservation, pipe_name, deadline) {
                                Ok(worker) => {
                                    debug_log("Worker::prepare_discovery succeeded");
                                    current_worker = Some(worker);
                                }
                                Err(err) => {
                                    debug_log(&format!(
                                        "Worker::prepare_discovery failed: {err:?}"
                                    ));
                                }
                            }
                        }
                        Err(err) => {
                            debug_log(&format!("Reservation::acquire failed: {err:?}"));
                        }
                    }
                }
                Err(err) => {
                    debug_log(&format!("current_bootstrap_pipe_name failed: {err:?}"));
                }
            }

            if current_worker.is_none() {
                for _ in 0..10 {
                    if stop.is_cancelled().unwrap_or(true) {
                        return;
                    }
                    thread::sleep(Duration::from_millis(50));
                }
                continue;
            }

            // Await initial policy preparation on the newly created worker
            let prep_deadline = Instant::now() + Duration::from_secs(3);
            let mut prep_ok = false;
            while Instant::now() < prep_deadline {
                diagnostics.poll();
                if stop.is_cancelled().unwrap_or(true) {
                    return;
                }
                match current_worker.as_ref().unwrap().prepared_policy() {
                    Ok(Some(policy)) => {
                        debug_log(&format!(
                            "Policy received: allowed={}, settings={}, auth={}",
                            policy.allowed, policy.settings, policy.authorization
                        ));
                        state.settings.store(policy.settings, Ordering::Release);
                        state
                            .authorization
                            .store(policy.authorization, Ordering::Release);
                        state.allowed.store(policy.allowed, Ordering::Release);
                        state
                            .auto_allowed
                            .store(policy.auto_allowed, Ordering::Release);
                        state.set_protection_profile(policy.protection_profile);
                        state.connected.store(true, Ordering::Release);
                        consecutive_failures = 0;
                        prep_ok = true;
                        break;
                    }
                    Ok(None) => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(err) => {
                        debug_log(&format!("prepared_policy failed: {err:?}"));
                        if matches!(err, sumibi_ipc::Error::InvalidMessage) {
                            protocol_mismatch = true;
                        }
                        break;
                    }
                }
            }

            if !prep_ok {
                state.connected.store(false, Ordering::Release);
                if protocol_mismatch {
                    state.allowed.store(false, Ordering::Release);
                    state.auto_allowed.store(false, Ordering::Release);
                }
                current_worker = None;
                consecutive_failures = consecutive_failures.saturating_add(1);
                continue;
            }
        }

        let worker = current_worker.as_mut().unwrap();

        // 2. Poll policy updates
        match worker.prepared_policy() {
            Ok(Some(policy)) => {
                state.settings.store(policy.settings, Ordering::Release);
                state
                    .authorization
                    .store(policy.authorization, Ordering::Release);
                state.allowed.store(policy.allowed, Ordering::Release);
                state
                    .auto_allowed
                    .store(policy.auto_allowed, Ordering::Release);
                state.set_protection_profile(policy.protection_profile);
                state.connected.store(true, Ordering::Release);
            }
            Ok(None) => {}
            Err(_) => {
                // Connection broken or revoked
                state.connected.store(false, Ordering::Release);
                current_worker = None;
                continue;
            }
        }

        // 3. Check for outgoing conversion commands
        let mut next_command = pending_command.take().or_else(|| commands.take());
        if next_command.is_none() {
            match commands.wait_timeout(Duration::from_millis(50)) {
                Ok(cmd) => next_command = cmd,
                Err(()) => break,
            }
        }
        if let Some(newer) = commands.take() {
            next_command = Some(newer);
        }
        match next_command {
            Some(WorkerCommand::Convert {
                request_id,
                revision,
                text,
                current_result,
                auto_conversion,
                deadline,
            }) => {
                // Reserve permit
                match worker.reserve(request_id) {
                    Ok(permit) => {
                        let request = Request {
                            id: request_id,
                            revision: sumibi_protocol::message::Revision {
                                input: revision.input,
                                settings: revision.settings,
                                authorization: revision.authorization,
                            },
                            text,
                            current_result,
                            auto_conversion,
                            deadline,
                            mode: Mode::Pinned,
                        };

                        if worker.submit(permit, request).is_err() {
                            state.record(
                                Some(request_id),
                                "worker_submit_failed",
                                format_args!("IPC submit failed"),
                            );
                            let _ = event_sender.send(WorkerEvent::Failed { request_id });
                            notify_drain(drain_hwnd, request_id);
                            continue;
                        }

                        // Wait for result, cancelling immediately if a newer command arrives.
                        loop {
                            diagnostics.poll();
                            if stop.is_cancelled().unwrap_or(true) {
                                break;
                            }
                            if let Some(newer) = commands.take() {
                                state.record(
                                    Some(request_id),
                                    "request_superseded",
                                    format_args!("cancelled by newer command"),
                                );
                                let _ = worker.cancel(request_id);
                                pending_command = Some(newer);
                                break;
                            }
                            match worker.try_result() {
                                Ok(Some(completion)) => {
                                    if completion.id == request_id {
                                        if let Some(renewal) = completion.channel_renewal() {
                                            state.record(
                                                Some(request_id),
                                                "channel_renewal",
                                                format_args!("{renewal:?}"),
                                            );
                                        }
                                        if let Some(timing) = completion.channel_timing() {
                                            state.record(
                                                Some(request_id),
                                                "channel_deadline_checked",
                                                format_args!(
                                                    concat!(
                                                        "opened_unix_ms={}, ready_unix_ms={}, expires_unix_ms={}, ",
                                                        "checked_unix_ms={}, connection_age_ms={}, request_remaining_ms={}, ",
                                                        "channel_remaining_ms={}, channel_expired={}"
                                                    ),
                                                    timing.opened_unix_ms,
                                                    timing.ready_unix_ms,
                                                    timing.expires_unix_ms,
                                                    timing.checked_unix_ms,
                                                    timing.connection_age_ms,
                                                    timing.request_remaining_ms,
                                                    timing.channel_remaining_ms,
                                                    timing.channel_expired,
                                                ),
                                            );
                                        }
                                        if completion.is_skipped() {
                                            state.record(
                                                Some(request_id),
                                                "worker_reply_skipped",
                                                format_args!("auto_conversion skipped"),
                                            );
                                            let _ = event_sender.send(WorkerEvent::Completed {
                                                request_id,
                                                text: String::new(),
                                                alternatives: None,
                                                skipped: true,
                                            });
                                            notify_drain(drain_hwnd, request_id);
                                        } else {
                                            match (completion.outcome(), completion.alternatives())
                                            {
                                                (Ok(result_text), Ok(alternatives)) => {
                                                    state.record(
                                                        Some(request_id),
                                                        "worker_reply",
                                                        format_args!(
                                                            "additional={}",
                                                            alternatives.is_some()
                                                        ),
                                                    );
                                                    let _ =
                                                        event_sender.send(WorkerEvent::Completed {
                                                            request_id,
                                                            text: result_text.to_owned(),
                                                            alternatives: alternatives
                                                                .map(<[_]>::to_vec),
                                                            skipped: false,
                                                        });
                                                    notify_drain(drain_hwnd, request_id);
                                                }
                                                (outcome, alternatives) => {
                                                    state.record(
                                                        Some(request_id),
                                                        "worker_reply_failed",
                                                        format_args!(
                                                            "text={:?}, alternatives={:?}",
                                                            outcome.as_ref().err(),
                                                            alternatives.err()
                                                        ),
                                                    );
                                                    debug_log(&format!(
                                                        "Worker completion failed: {:?}",
                                                        outcome.err()
                                                    ));
                                                    let _ = event_sender
                                                        .send(WorkerEvent::Failed { request_id });
                                                    notify_drain(drain_hwnd, request_id);
                                                }
                                            }
                                        }
                                    }
                                    break;
                                }
                                Ok(None) => {
                                    if Instant::now() >= deadline {
                                        state.record(
                                            Some(request_id),
                                            "worker_timeout",
                                            format_args!("deadline expired"),
                                        );
                                        let _ = worker.cancel(request_id);
                                        let _ =
                                            event_sender.send(WorkerEvent::Failed { request_id });
                                        notify_drain(drain_hwnd, request_id);
                                        break;
                                    }
                                    thread::sleep(Duration::from_millis(5));
                                }
                                Err(error) => {
                                    state.record(
                                        Some(request_id),
                                        "worker_poll_failed",
                                        format_args!("{error:?}"),
                                    );
                                    let _ = event_sender.send(WorkerEvent::Failed { request_id });
                                    notify_drain(drain_hwnd, request_id);
                                    break;
                                }
                            }
                        }
                    }
                    Err(error) => {
                        state.record(
                            Some(request_id),
                            "worker_reservation_failed",
                            format_args!("{error:?}"),
                        );
                        let _ = event_sender.send(WorkerEvent::Failed { request_id });
                        notify_drain(drain_hwnd, request_id);
                    }
                }
            }
            None => {}
        }
    }

    if let Some(mut worker) = current_worker {
        let _ = worker.shutdown(Duration::from_secs(1));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sumibi_host::host_control::HostControl;
    use sumibi_host::host_service::HostService;
    use sumibi_host::manual::{Credential, Destination, Scheme};
    use sumibi_host::policy::PolicyAuthority;

    static HOST_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn configured_authority() -> Arc<PolicyAuthority> {
        let authority = Arc::new(PolicyAuthority::new(
            Destination::for_chat_completions(Scheme::Https, "example.test", 443, "/").unwrap(),
        ));
        authority.set_model("test-model").unwrap();
        authority
            .replace_credential(Credential::new("synthetic-test-key".into()))
            .unwrap();
        authority
    }

    #[test]
    fn shared_session_state_reflects_atomic_updates() {
        let state = SharedSessionState::new();
        assert!(!state.is_ready());
        assert!(!state.is_connected());

        state.connected.store(true, Ordering::Release);
        assert!(!state.is_ready());
        assert!(state.is_connected());

        state.allowed.store(true, Ordering::Release);
        assert!(state.is_ready());

        state.settings.store(3, Ordering::Release);
        state.authorization.store(5, Ordering::Release);
        let rev = state.revision();
        assert_eq!(rev.input, 1);
        assert_eq!(rev.settings, 3);
        assert_eq!(rev.authorization, 5);

        state.allowed.store(false, Ordering::Release);
        assert!(!state.is_ready());
    }

    fn supported() -> bool {
        match sumibi_ipc::PinnedProcess::current() {
            Ok(_) => true,
            Err(
                sumibi_ipc::Error::UnsupportedAppContainer
                | sumibi_ipc::Error::UnsupportedElevation
                | sumibi_ipc::Error::UnsupportedIntegrity
                | sumibi_ipc::Error::UnsupportedToken(_),
            ) => false,
            Err(error) => panic!("cannot inspect fixture identity: {error:?}"),
        }
    }

    #[test]
    fn session_on_preserved_key_denies_when_not_ready() {
        if !supported() {
            return;
        }
        let manager = crate::mock::new_manager().to_interface::<ITfThreadMgr>();
        let session = TipHostSession::start(&manager, 7).expect("start session");

        // When state is not ready, on_preserved_key immediately returns FALSE without reading
        let result = session
            .on_preserved_key(None, &COMMAND_CONVERT)
            .expect("on_preserved_key");
        assert!(!result.as_bool());

        session.close().expect("close session");
    }

    #[test]
    fn session_autonomously_discovers_host_and_updates_policy() {
        if !supported() {
            return;
        }
        let _lock = HOST_TEST_LOCK.lock().unwrap();

        let authority = configured_authority();
        let control =
            Arc::new(HostControl::start_diagnostic(move || Ok((authority, false))).unwrap());
        let mut host_service =
            HostService::start_with_control(control).expect("start host service");

        let manager = crate::mock::new_manager().to_interface::<ITfThreadMgr>();
        let session = TipHostSession::start(&manager, 7).expect("start session");

        // 1. Initially without consent, TIP session is not ready and denies hotkey
        assert!(!session.state().is_ready());
        let res = session
            .on_preserved_key(None, &COMMAND_CONVERT)
            .expect("on_preserved_key unconsented");
        assert!(!res.as_bool());

        // 2. Grant consent via host control
        let offer_deadline = Instant::now() + Duration::from_secs(5);
        let offer = loop {
            if let Ok(Some(status)) = host_service.try_status() {
                if status.phase == sumibi_host::host_control::Phase::Ready {
                    if let Some(offer) = status.offer {
                        break offer;
                    }
                }
            }
            if Instant::now() >= offer_deadline {
                panic!("timed out waiting for host offer");
            }
            thread::sleep(Duration::from_millis(10));
        };
        host_service
            .control()
            .try_grant(offer)
            .expect("grant consent");

        // 3. Wait for background worker to discover host and achieve ready state
        let ready_deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if session.state().is_ready() {
                break;
            }
            if Instant::now() >= ready_deadline {
                panic!("timed out waiting for session to become ready");
            }
            thread::sleep(Duration::from_millis(20));
        }
        assert!(session.state().is_ready());
        assert!(session.state().is_connected());

        // 4. Revoke consent and confirm TIP observes revocation
        host_service.control().try_revoke().expect("revoke consent");
        let revoke_deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if !session.state().is_ready() {
                break;
            }
            if Instant::now() >= revoke_deadline {
                panic!("timed out waiting for session to observe revocation");
            }
            thread::sleep(Duration::from_millis(20));
        }
        assert!(!session.state().is_ready());

        session.close().expect("close session");
        host_service.stop().expect("stop host service");
    }

    #[test]
    fn session_reconnects_after_host_restart_and_recovers_ready() {
        if !supported() {
            return;
        }
        let _lock = HOST_TEST_LOCK.lock().unwrap();

        // 1. Start Host #1
        let authority1 = configured_authority();
        let control1 =
            Arc::new(HostControl::start_diagnostic(move || Ok((authority1, false))).unwrap());
        let mut host_service1 =
            HostService::start_with_control(control1).expect("start host service 1");

        let manager = crate::mock::new_manager().to_interface::<ITfThreadMgr>();
        let session = TipHostSession::start(&manager, 7).expect("start session");

        // Grant consent on Host #1
        let offer_deadline = Instant::now() + Duration::from_secs(5);
        let offer1 = loop {
            if let Ok(Some(status)) = host_service1.try_status() {
                if status.phase == sumibi_host::host_control::Phase::Ready {
                    if let Some(offer) = status.offer {
                        break offer;
                    }
                }
            }
            if Instant::now() >= offer_deadline {
                panic!("timed out waiting for host 1 offer");
            }
            thread::sleep(Duration::from_millis(10));
        };
        host_service1
            .control()
            .try_grant(offer1)
            .expect("grant consent 1");

        // Wait for TIP session to achieve ready
        let ready_deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if session.state().is_ready() {
                break;
            }
            if Instant::now() >= ready_deadline {
                panic!("timed out waiting for session ready with host 1");
            }
            thread::sleep(Duration::from_millis(20));
        }
        assert!(session.state().is_ready());

        // 2. Stop Host #1 (simulating host shutdown or crash)
        host_service1.stop().expect("stop host service 1");

        // Confirm TIP session observes disconnection and is no longer ready
        let disconnect_deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if !session.state().is_connected() && !session.state().is_ready() {
                break;
            }
            if Instant::now() >= disconnect_deadline {
                panic!("timed out waiting for session to disconnect after host 1 stop");
            }
            thread::sleep(Duration::from_millis(20));
        }
        assert!(!session.state().is_connected());
        assert!(!session.state().is_ready());

        // 3. Start Host #2 (simulating host restart)
        let authority2 = configured_authority();
        let control2 =
            Arc::new(HostControl::start_diagnostic(move || Ok((authority2, false))).unwrap());
        let mut host_service2 =
            HostService::start_with_control(control2).expect("start host service 2");

        // Grant consent on Host #2
        let offer_deadline2 = Instant::now() + Duration::from_secs(5);
        let offer2 = loop {
            if let Ok(Some(status)) = host_service2.try_status() {
                if status.phase == sumibi_host::host_control::Phase::Ready {
                    if let Some(offer) = status.offer {
                        break offer;
                    }
                }
            }
            if Instant::now() >= offer_deadline2 {
                panic!("timed out waiting for host 2 offer");
            }
            thread::sleep(Duration::from_millis(10));
        };
        host_service2
            .control()
            .try_grant(offer2)
            .expect("grant consent 2");

        // 4. Wait for TIP session to autonomously self-heal and reconnect to Host #2
        let recover_deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if session.state().is_ready() {
                break;
            }
            if Instant::now() >= recover_deadline {
                panic!("timed out waiting for session to recover ready with host 2");
            }
            thread::sleep(Duration::from_millis(20));
        }
        assert!(session.state().is_ready());
        assert!(session.state().is_connected());

        // Cleanup
        session.close().expect("close session");
        host_service2.stop().expect("stop host service 2");
    }

    #[test]
    fn drain_window_posts_and_processes_message_on_sta_thread() {
        use windows::Win32::UI::WindowsAndMessaging::{
            DispatchMessageW, PeekMessageW, MSG, PM_REMOVE,
        };

        let manager = crate::mock::new_manager().to_interface::<ITfThreadMgr>();
        let (evt_tx, evt_rx) = mpsc::sync_channel(4);
        let sink = Rc::new(DrainSink {
            owner: thread::current().id(),
            manager,
            client: 7,
            state: Arc::new(SharedSessionState::new()),
            event_receiver: evt_rx,
            pending_ticket: RefCell::new(None),
            last_conversion: RefCell::new(None),
            selection: RefCell::new(None),
            run: Rc::new(RefCell::new(crate::run_record::RunRecord::default())),
            auto_callback: RefCell::new(None),
        });

        let mut window = DrainWindow::create(Rc::as_ptr(&sink)).expect("create drain window");
        let hwnd_val = window.hwnd.0 as isize;

        // Push a completed event into the channel
        evt_tx
            .send(WorkerEvent::Completed {
                request_id: 100,
                text: "test".into(),
                alternatives: None,
                skipped: false,
            })
            .expect("send event");

        // Notify drain via PostMessage from another thread
        let join_handle = thread::spawn(move || {
            notify_drain(Some(hwnd_val), 100);
        });
        join_handle.join().expect("join worker thread");

        // Pump messages on this STA thread
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut msg = MSG::default();
        loop {
            unsafe {
                if PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    DispatchMessageW(&msg);
                    if msg.message == WM_SUMIBI_DRAIN {
                        break;
                    }
                }
            }
            if Instant::now() >= deadline {
                panic!("timed out waiting for WM_SUMIBI_DRAIN message");
            }
            thread::sleep(Duration::from_millis(5));
        }

        // WindowProc should have called sink.drain(), which consumed the event from event_receiver
        assert!(sink.event_receiver.try_recv().is_err());

        window.destroy();
    }

    #[test]
    fn shared_session_state_protection_profile_roundtrip() {
        let state = SharedSessionState::new();
        // Default must be Standard
        assert_eq!(state.protection_profile(), ProtectionProfile::Standard);

        // Dynamically switch to Strict
        state.set_protection_profile(ProtectionProfile::Strict);
        assert_eq!(state.protection_profile(), ProtectionProfile::Strict);

        // Switch back to Standard
        state.set_protection_profile(ProtectionProfile::Standard);
        assert_eq!(state.protection_profile(), ProtectionProfile::Standard);
    }

    #[test]
    fn drain_sink_cancels_ticket_on_worker_failure_and_leaves_state_clean() {
        let manager = crate::mock::new_manager().to_interface::<ITfThreadMgr>();
        let (evt_tx, evt_rx) = mpsc::sync_channel(4);
        let sink = Rc::new(DrainSink {
            owner: thread::current().id(),
            manager,
            client: 7,
            state: Arc::new(SharedSessionState::new()),
            event_receiver: evt_rx,
            pending_ticket: RefCell::new(None),
            last_conversion: RefCell::new(None),
            selection: RefCell::new(None),
            run: Rc::new(RefCell::new(crate::run_record::RunRecord::default())),
            auto_callback: RefCell::new(None),
        });

        // 1. Send Failed event
        evt_tx
            .send(WorkerEvent::Failed { request_id: 42 })
            .expect("send failed event");

        // 2. Drain should safely handle the Failed event even without a pending ticket
        assert!(!sink.drain().unwrap());
        assert!(sink.event_receiver.try_recv().is_err());
    }

    #[test]
    fn session_denies_conversion_hotkey_when_unconsented_or_missing_key() {
        if !supported() {
            return;
        }
        let manager = crate::mock::new_manager().to_interface::<ITfThreadMgr>();
        let session = TipHostSession::start(&manager, 7).expect("start session");

        // In default start state, connected is false and allowed is false
        assert!(!session.state().is_ready());
        assert!(!session.state().is_connected());

        // Pressing preserved key immediately returns FALSE (fail-closed)
        let res = session
            .on_preserved_key(None, &COMMAND_CONVERT)
            .expect("on_preserved_key unready");
        assert!(!res.as_bool());

        // Even if connected is true, without allowed (consent + credential), key is denied
        session.state().connected.store(true, Ordering::Release);
        assert!(!session.state().is_ready());
        let res2 = session
            .on_preserved_key(None, &COMMAND_CONVERT)
            .expect("on_preserved_key connected but unconsented");
        assert!(!res2.as_bool());

        session.close().expect("close session");
    }

    #[test]
    fn command_slot_overwrites_stale_command_and_never_drops_latest() {
        let slot = CommandSlot::default();
        for request_id in 1..=10_u64 {
            assert!(slot.push(WorkerCommand::Convert {
                current_result: None,
                auto_conversion: request_id < 10,
                request_id,
                revision: Revision {
                    input: request_id,
                    settings: 0,
                    authorization: 0,
                },
                text: format!("text-{request_id}"),
                deadline: Instant::now() + Duration::from_secs(5),
            }));
        }

        let Some(WorkerCommand::Convert {
            auto_conversion,
            request_id,
            text,
            ..
        }) = slot.take()
        else {
            panic!("expected latest command");
        };
        assert!(!auto_conversion);
        assert_eq!(request_id, 10);
        assert_eq!(text, "text-10");
        assert!(slot.take().is_none());

        slot.close();
        assert!(!slot.push(WorkerCommand::Convert {
            current_result: None,
            auto_conversion: false,
            request_id: 11,
            revision: Revision {
                input: 11,
                settings: 0,
                authorization: 0,
            },
            text: "after-close".to_owned(),
            deadline: Instant::now() + Duration::from_secs(5),
        }));
        assert!(slot.wait_timeout(Duration::from_millis(10)).is_err());
    }

    #[test]
    fn input_monitoring_survives_transient_disconnect_when_policy_allowed() {
        let state = SharedSessionState::new();
        assert!(!state.is_input_monitored());
        assert!(!state.is_ready());

        state.allowed.store(true, Ordering::Release);
        state.connected.store(true, Ordering::Release);
        assert!(state.is_input_monitored());
        assert!(state.is_ready());

        // Transient IPC disconnect drops readiness for conversion, but keeps
        // passive input monitoring active so RunRecord is not cleared mid-sentence.
        state.connected.store(false, Ordering::Release);
        assert!(!state.is_ready());
        assert!(!state.is_auto_allowed());
        assert!(state.is_input_monitored());

        // Explicit policy revocation stops input monitoring immediately.
        state.allowed.store(false, Ordering::Release);
        state.auto_allowed.store(false, Ordering::Release);
        assert!(!state.is_input_monitored());
    }

    #[test]
    fn emacs_executables_passthrough_ctrl_j() {
        assert!(is_emacs_executable_name("emacs.exe"));
        assert!(is_emacs_executable_name("EMACS.EXE"));
        assert!(is_emacs_executable_name("runemacs.exe"));
        assert!(is_emacs_executable_name("emacs-w32.exe"));
        assert!(!is_emacs_executable_name("Antigravity.exe"));
        assert!(!is_emacs_executable_name("ChatGPT.exe"));
        assert!(!is_emacs_executable_name("notepad.exe"));
    }
}
