#![allow(unsafe_code)]

use std::panic::{catch_unwind, AssertUnwindSafe};
use std::ptr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::{self, JoinHandle};

use jhdesk_core::keymap::KeyMapConfig;
use jhdesk_core::protocol::InputEvent;
use tokio::sync::mpsc::UnboundedSender;
use windows::Win32::Foundation::{LPARAM, LRESULT, WPARAM};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, DispatchMessageW, GetForegroundWindow, GetMessageW, PeekMessageW,
    PostThreadMessageW, SetWindowsHookExW, TranslateMessage, UnhookWindowsHookEx, HC_ACTION,
    KBDLLHOOKSTRUCT, LLKHF_EXTENDED, MSG, PM_NOREMOVE, WH_KEYBOARD_LL, WM_KEYDOWN, WM_KEYUP,
    WM_QUIT, WM_SYSKEYDOWN, WM_SYSKEYUP,
};

use crate::input::{
    windows_vk_to_key_code, KeyboardCaptureController, PlatformKeyboardHook, SharedHookState,
};
use crate::store::UngrabChord;
use crate::ClientError;

static NEXT_HOOK_ID: AtomicU64 = AtomicU64::new(1);
static HOOK_STATE: Mutex<Option<(u64, Arc<SharedHookState>)>> = Mutex::new(None);

/// Windows `WH_KEYBOARD_LL` hook running on a dedicated Win32 message-loop thread.
///
/// Only `Send`-safe fields (`u64`, `Arc`, `u32`, `Option<JoinHandle<()>>`) are stored.
pub struct WindowsKeyboardHook {
    hook_id: u64,
    state: Arc<SharedHookState>,
    thread_id: u32,
    thread: Option<JoinHandle<()>>,
}

impl WindowsKeyboardHook {
    pub fn new(
        controller: KeyboardCaptureController,
        event_tx: UnboundedSender<InputEvent>,
    ) -> Result<Self, ClientError> {
        let state = Arc::new(SharedHookState::new(controller, event_tx));
        let hook_id = NEXT_HOOK_ID.fetch_add(1, Ordering::Relaxed);

        {
            let mut slot = HOOK_STATE
                .lock()
                .map_err(|_| ClientError::Input("Windows hook state lock poisoned".to_owned()))?;
            if slot.is_some() {
                return Err(ClientError::Input(
                    "Windows keyboard hook is already installed".to_owned(),
                ));
            }
            // Share state with the global C-ABI WH_KEYBOARD_LL callback for this hook's lifetime.
            *slot = Some((hook_id, Arc::clone(&state)));
        }

        let (ready_tx, ready_rx) = mpsc::channel::<Result<u32, ClientError>>();
        let thread = match thread::Builder::new()
            .name("jhdesk-win-keyhook".to_owned())
            .spawn(move || run_hook_thread(ready_tx))
        {
            Ok(handle) => handle,
            Err(err) => {
                clear_hook_state(hook_id);
                return Err(ClientError::Input(format!(
                    "failed to spawn Windows keyboard hook thread: {err}"
                )));
            }
        };

        let thread_id = match ready_rx.recv() {
            Ok(Ok(tid)) => tid,
            Ok(Err(err)) => {
                let _ = thread.join();
                clear_hook_state(hook_id);
                return Err(err);
            }
            Err(_) => {
                let _ = thread.join();
                clear_hook_state(hook_id);
                return Err(ClientError::Input(
                    "Windows keyboard hook thread terminated before initialization".to_owned(),
                ));
            }
        };

        Ok(Self {
            hook_id,
            state,
            thread_id,
            thread: Some(thread),
        })
    }
}

impl PlatformKeyboardHook for WindowsKeyboardHook {
    fn set_active(&self, active: bool) {
        self.state.set_active(active);
    }

    fn set_target_window_handle(&self, hwnd: usize) {
        self.state.set_target_window_handle(hwnd);
    }

    fn update_keymap(&self, keymap: KeyMapConfig) {
        self.state.update_keymap(keymap);
    }

    fn update_ungrab_chord(&self, chord: UngrabChord) {
        self.state.update_ungrab_chord(chord);
    }
}

impl Drop for WindowsKeyboardHook {
    fn drop(&mut self) {
        self.state.set_active(false);

        if self.thread_id != 0 {
            // SAFETY: The hook thread forced message-queue creation via `PeekMessageW` before
            // publishing `self.thread_id`. Posting `WM_QUIT` terminates `GetMessageW`.
            if let Err(err) =
                unsafe { PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0)) }
            {
                tracing::warn!(error = %err, "PostThreadMessageW(WM_QUIT) failed during hook drop");
            }
        }

        // The hook thread calls `UnhookWindowsHookEx` before exiting; wait for it to finish
        // before clearing `HOOK_STATE`.
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
        clear_hook_state(self.hook_id);
    }
}

fn clear_hook_state(hook_id: u64) {
    if let Ok(mut slot) = HOOK_STATE.lock() {
        if let Some((current_id, _)) = slot.as_ref() {
            if *current_id == hook_id {
                *slot = None;
            }
        }
    }
}

fn run_hook_thread(ready_tx: mpsc::Sender<Result<u32, ClientError>>) {
    // Force Win32 message queue creation so `PostThreadMessageW(WM_QUIT)` succeeds immediately.
    let mut msg = MSG::default();
    // SAFETY: `msg` is a valid stack-allocated `MSG`; `PeekMessageW` with `PM_NOREMOVE` creates
    // the thread message queue without removing any messages.
    unsafe {
        let _ = PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE);
    }

    // SAFETY: Pre-Approval Registry (`windows_hook.rs`): installs a thread-pumped
    // `WH_KEYBOARD_LL` hook whose C-ABI callback never panics and is removed via
    // `UnhookWindowsHookEx` on this exact thread before returning.
    let hook = match unsafe { SetWindowsHookExW(WH_KEYBOARD_LL, Some(low_level_keyboard_proc), None, 0) }
    {
        Ok(hook) => hook,
        Err(err) => {
            let _ = ready_tx.send(Err(ClientError::Input(format!(
                "SetWindowsHookExW(WH_KEYBOARD_LL) failed: {err}"
            ))));
            return;
        }
    };

    // SAFETY: `GetCurrentThreadId` has no preconditions and returns the Win32 ID of this thread.
    let thread_id = unsafe { GetCurrentThreadId() };
    if ready_tx.send(Ok(thread_id)).is_err() {
        // SAFETY: Unhook immediately on the installing thread if the parent dropped early.
        unsafe {
            let _ = UnhookWindowsHookEx(hook);
        }
        return;
    }

    loop {
        // SAFETY: Pumps this thread's own message queue until `WM_QUIT` (`0`) or error (`-1`).
        let status = unsafe { GetMessageW(&mut msg, None, 0, 0) };
        if status.0 == 0 {
            break;
        }
        if status.0 < 0 {
            tracing::warn!("GetMessageW returned error in Windows keyboard hook loop");
            break;
        }
        // SAFETY: `msg` was populated by a successful `GetMessageW` call.
        unsafe {
            let _ = TranslateMessage(&msg);
            let _ = DispatchMessageW(&msg);
        }
    }

    // SAFETY: Pre-Approval Registry (`windows_hook.rs`): uninstall `HHOOK` on the same thread
    // that installed it before the thread exits.
    if let Err(err) = unsafe { UnhookWindowsHookEx(hook) } {
        tracing::warn!(error = %err, "UnhookWindowsHookEx failed on hook thread exit");
    }
}

unsafe extern "system" fn low_level_keyboard_proc(
    n_code: i32,
    w_param: WPARAM,
    l_param: LPARAM,
) -> LRESULT {
    catch_unwind(AssertUnwindSafe(|| {
        if n_code < 0 || n_code != HC_ACTION as i32 || l_param.0 == 0 {
            // SAFETY: Forwarding unhandled hook events via `CallNextHookEx` is required by Win32.
            return unsafe { CallNextHookEx(None, n_code, w_param, l_param) };
        }

        let pressed = match u32::try_from(w_param.0) {
            Ok(WM_KEYDOWN) | Ok(WM_SYSKEYDOWN) => true,
            Ok(WM_KEYUP) | Ok(WM_SYSKEYUP) => false,
            _ => {
                // SAFETY: Pass non-key-transition messages down the hook chain.
                return unsafe { CallNextHookEx(None, n_code, w_param, l_param) };
            }
        };

        let state = match HOOK_STATE.lock() {
            // Clone the Arc to drop the global mutex immediately before running controller logic.
            Ok(guard) => guard.as_ref().map(|(_, s)| Arc::clone(s)),
            Err(_) => None,
        };
        let Some(state) = state else {
            // SAFETY: No active hook state; pass event through to Windows.
            return unsafe { CallNextHookEx(None, n_code, w_param, l_param) };
        };

        if !state.is_active_fast() {
            // SAFETY: Capture inactive; pass event through to Windows.
            return unsafe { CallNextHookEx(None, n_code, w_param, l_param) };
        }

        let target_hwnd = state.target_window_handle();
        // SAFETY: `GetForegroundWindow` has no preconditions and returns the active window handle.
        let foreground_hwnd = unsafe { GetForegroundWindow() };
        if target_hwnd == 0 || foreground_hwnd.is_invalid() || (foreground_hwnd.0 as usize) != target_hwnd
        {
            // SAFETY: Client window is not the foreground window; pass event through to Windows.
            return unsafe { CallNextHookEx(None, n_code, w_param, l_param) };
        }

        let kb_ptr = l_param.0 as *const KBDLLHOOKSTRUCT;
        if kb_ptr.is_null() {
            // SAFETY: Null `l_param`; pass event through to Windows.
            return unsafe { CallNextHookEx(None, n_code, w_param, l_param) };
        }
        // SAFETY: For `WH_KEYBOARD_LL` with `n_code == HC_ACTION` and non-null `l_param`, Win32
        // guarantees `l_param` points to a readable `KBDLLHOOKSTRUCT` for the callback duration.
        let kb = unsafe { ptr::read_unaligned(kb_ptr) };

        let extended = kb.flags.contains(LLKHF_EXTENDED);
        let Some(code) = windows_vk_to_key_code(kb.vkCode, extended) else {
            // SAFETY: Unmapped virtual keycode; pass event through to Windows.
            return unsafe { CallNextHookEx(None, n_code, w_param, l_param) };
        };

        if state.handle_key_event(code, pressed) {
            LRESULT(1)
        } else {
            // SAFETY: Controller declined to consume this key; pass it down the hook chain.
            unsafe { CallNextHookEx(None, n_code, w_param, l_param) }
        }
    }))
    .unwrap_or_else(|_| {
        // SAFETY: On caught panic, fail open by forwarding the event to Windows.
        unsafe { CallNextHookEx(None, n_code, w_param, l_param) }
    })
}
