#![allow(unsafe_code)]

use std::ffi::c_void;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicPtr, Ordering};
use std::sync::{mpsc, Arc};
use std::thread::{self, JoinHandle};

use jhdesk_core::keymap::KeyMapConfig;
use jhdesk_core::protocol::{InputEvent, KeyCode};
use tokio::sync::mpsc::UnboundedSender;

use crate::input::{
    macos_vk_to_key_code, KeyboardCaptureController, PlatformKeyboardHook, SharedHookState,
};
use crate::store::UngrabChord;
use crate::ClientError;

type CFIndex = isize;
type CFTimeInterval = f64;
type Boolean = u8;
type CFAllocatorRef = *const c_void;
type CFTypeRef = *const c_void;
type CFStringRef = *const c_void;
type CFMachPortRef = *mut c_void;
type CFRunLoopRef = *mut c_void;
type CFRunLoopSourceRef = *mut c_void;
type CGEventTapProxy = *mut c_void;
type CGEventRef = *mut c_void;
type CGEventType = u32;
type CGEventMask = u64;
type CGEventField = u32;
type CGEventFlags = u64;

type CGEventTapCallBack = Option<
    extern "C" fn(
        proxy: CGEventTapProxy,
        event_type: CGEventType,
        event: CGEventRef,
        user_info: *mut c_void,
    ) -> CGEventRef,
>;

// CoreGraphics event tap constants (CGEventTypes.h / IOLLEvent.h).
const K_CG_SESSION_EVENT_TAP: u32 = 1;
const K_CG_HEAD_INSERT_EVENT_TAP: u32 = 0;
const K_CG_EVENT_TAP_OPTION_DEFAULT: u32 = 0;

const K_CG_EVENT_KEY_DOWN: CGEventType = 10;
const K_CG_EVENT_KEY_UP: CGEventType = 11;
const K_CG_EVENT_FLAGS_CHANGED: CGEventType = 12;
const K_CG_EVENT_TAP_DISABLED_BY_TIMEOUT: CGEventType = 0xFFFF_FFFE;
const K_CG_EVENT_TAP_DISABLED_BY_USER_INPUT: CGEventType = 0xFFFF_FFFF;

const K_CG_KEYBOARD_EVENT_KEYCODE: CGEventField = 9;

const NX_ALPHASHIFTMASK: CGEventFlags = 0x0001_0000;
const NX_DEVICELCTLKEYMASK: CGEventFlags = 0x0000_0001;
const NX_DEVICELSHIFTKEYMASK: CGEventFlags = 0x0000_0002;
const NX_DEVICERSHIFTKEYMASK: CGEventFlags = 0x0000_0004;
const NX_DEVICELCMDKEYMASK: CGEventFlags = 0x0000_0008;
const NX_DEVICERCMDKEYMASK: CGEventFlags = 0x0000_0010;
const NX_DEVICELALTKEYMASK: CGEventFlags = 0x0000_0020;
const NX_DEVICERALTKEYMASK: CGEventFlags = 0x0000_0040;
const NX_DEVICERCTLKEYMASK: CGEventFlags = 0x0000_2000;

const RUN_LOOP_POLL_SECONDS: CFTimeInterval = 0.1;

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    static kCFRunLoopCommonModes: CFStringRef;
    static kCFRunLoopDefaultMode: CFStringRef;

    fn CFRetain(cf: CFTypeRef) -> CFTypeRef;
    fn CFRelease(cf: CFTypeRef);
    fn CFMachPortCreateRunLoopSource(
        allocator: CFAllocatorRef,
        port: CFMachPortRef,
        order: CFIndex,
    ) -> CFRunLoopSourceRef;
    fn CFMachPortInvalidate(port: CFMachPortRef);
    fn CFRunLoopGetCurrent() -> CFRunLoopRef;
    fn CFRunLoopAddSource(rl: CFRunLoopRef, source: CFRunLoopSourceRef, mode: CFStringRef);
    fn CFRunLoopRemoveSource(rl: CFRunLoopRef, source: CFRunLoopSourceRef, mode: CFStringRef);
    fn CFRunLoopRunInMode(
        mode: CFStringRef,
        seconds: CFTimeInterval,
        return_after_source_handled: Boolean,
    ) -> i32;
    fn CFRunLoopStop(rl: CFRunLoopRef);
}

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGEventTapCreate(
        tap: u32,
        place: u32,
        options: u32,
        events_of_interest: CGEventMask,
        callback: CGEventTapCallBack,
        user_info: *mut c_void,
    ) -> CFMachPortRef;
    fn CGEventTapEnable(tap: CFMachPortRef, enable: bool);
    fn CGEventGetIntegerValueField(event: CGEventRef, field: CGEventField) -> i64;
    fn CGEventGetFlags(event: CGEventRef) -> CGEventFlags;
}

struct CallbackContext {
    state: Arc<SharedHookState>,
    tap_port: AtomicPtr<c_void>,
    stop_requested: AtomicBool,
}

struct InitHandles {
    run_loop: usize,
    tap: usize,
    source: usize,
}

/// macOS `CGEventTap` keyboard hook running on a dedicated `CFRunLoop` thread.
///
/// Only `Send`-safe fields (`Arc`, `usize`, `Option<JoinHandle<()>>`) are stored on the handle.
pub struct CGEventTapHook {
    state: Arc<SharedHookState>,
    context: Arc<CallbackContext>,
    context_ptr: usize,
    run_loop: usize,
    tap: usize,
    source: usize,
    thread: Option<JoinHandle<()>>,
}

impl CGEventTapHook {
    pub fn new(
        controller: KeyboardCaptureController,
        event_tx: UnboundedSender<InputEvent>,
    ) -> Result<Self, ClientError> {
        let state = Arc::new(SharedHookState::new(controller, event_tx));
        let context = Arc::new(CallbackContext {
            // Share state between the public hook handle and the event-tap callback context.
            state: Arc::clone(&state),
            tap_port: AtomicPtr::new(ptr::null_mut()),
            stop_requested: AtomicBool::new(false),
        });
        // Retain an extra Arc count owned by the C callback until Drop joins the run-loop thread.
        let context_ptr = Arc::into_raw(Arc::clone(&context)) as usize;
        let (ready_tx, ready_rx) = mpsc::channel::<Result<InitHandles, ClientError>>();

        let thread = thread::Builder::new()
            .name("jhdesk-macos-keyhook".to_owned())
            .spawn(move || run_event_tap_thread(context_ptr, ready_tx))
            .map_err(|err| {
                // SAFETY: Thread was never spawned, so the callback can never access `context_ptr`.
                unsafe {
                    drop(Arc::from_raw(context_ptr as *const CallbackContext));
                }
                ClientError::Input(format!("failed to spawn macOS keyboard hook thread: {err}"))
            })?;

        let handles = match ready_rx.recv() {
            Ok(Ok(handles)) => handles,
            Ok(Err(err)) => {
                context.stop_requested.store(true, Ordering::Release);
                let _ = thread.join();
                // SAFETY: Thread exited before releasing `context_ptr`; reclaim the extra Arc ref.
                unsafe {
                    drop(Arc::from_raw(context_ptr as *const CallbackContext));
                }
                return Err(err);
            }
            Err(_) => {
                context.stop_requested.store(true, Ordering::Release);
                let _ = thread.join();
                // SAFETY: Thread exited before releasing `context_ptr`; reclaim the extra Arc ref.
                unsafe {
                    drop(Arc::from_raw(context_ptr as *const CallbackContext));
                }
                return Err(ClientError::Input(
                    "macOS keyboard hook thread terminated before initialization".to_owned(),
                ));
            }
        };

        Ok(Self {
            state,
            context,
            context_ptr,
            run_loop: handles.run_loop,
            tap: handles.tap,
            source: handles.source,
            thread: Some(thread),
        })
    }
}

impl PlatformKeyboardHook for CGEventTapHook {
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

impl Drop for CGEventTapHook {
    fn drop(&mut self) {
        self.state.set_active(false);
        self.context.stop_requested.store(true, Ordering::Release);

        if self.run_loop != 0 {
            // SAFETY: `self.run_loop` was retained with `CFRetain` on the hook thread and has not
            // yet been released. `CFRunLoopStop` is documented thread-safe.
            unsafe {
                CFRunLoopStop(self.run_loop as CFRunLoopRef);
            }
        }

        // Join the background thread FIRST so the C callback can never execute again before
        // invalidating/releasing CF objects and reclaiming the Arc callback context.
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }

        if self.tap != 0 {
            // SAFETY: Background thread has exited; invalidate and release the owned CFMachPort.
            unsafe {
                CFMachPortInvalidate(self.tap as CFMachPortRef);
                CFRelease(self.tap as CFTypeRef);
            }
            self.tap = 0;
        }
        if self.source != 0 {
            // SAFETY: Background thread removed this source from its run loop before exiting.
            unsafe {
                CFRelease(self.source as CFTypeRef);
            }
            self.source = 0;
        }
        if self.run_loop != 0 {
            // SAFETY: Matches the `CFRetain` performed on the hook thread during initialization.
            unsafe {
                CFRelease(self.run_loop as CFTypeRef);
            }
            self.run_loop = 0;
        }
        if self.context_ptr != 0 {
            // SAFETY: Background thread has exited and CFMachPort is invalidated/released, so no
            // callback holds or can obtain `context_ptr` again.
            unsafe {
                drop(Arc::from_raw(self.context_ptr as *const CallbackContext));
            }
            self.context_ptr = 0;
        }
    }
}

fn run_event_tap_thread(context_ptr: usize, ready_tx: mpsc::Sender<Result<InitHandles, ClientError>>) {
    let event_mask: CGEventMask = (1u64 << K_CG_EVENT_KEY_DOWN)
        | (1u64 << K_CG_EVENT_KEY_UP)
        | (1u64 << K_CG_EVENT_FLAGS_CHANGED);

    // SAFETY: `context_ptr` points to a live `Arc<CallbackContext>` whose refcount is held until
    // the parent joins this thread after `CFMachPortInvalidate`.
    let tap = unsafe {
        CGEventTapCreate(
            K_CG_SESSION_EVENT_TAP,
            K_CG_HEAD_INSERT_EVENT_TAP,
            K_CG_EVENT_TAP_OPTION_DEFAULT,
            event_mask,
            Some(event_tap_callback),
            context_ptr as *mut c_void,
        )
    };

    if tap.is_null() {
        let _ = ready_tx.send(Err(ClientError::Input(
            "failed to create CGEventTap (grant Accessibility permission in System Settings)"
                .to_owned(),
        )));
        return;
    }

    // SAFETY: `context_ptr` stays alive until parent joins this thread.
    let context = unsafe { &*(context_ptr as *const CallbackContext) };
    context.tap_port.store(tap, Ordering::Release);

    // SAFETY: `tap` is verified non-null above.
    let source = unsafe { CFMachPortCreateRunLoopSource(ptr::null(), tap, 0) };
    if source.is_null() {
        context.tap_port.store(ptr::null_mut(), Ordering::Release);
        // SAFETY: `tap` is owned exclusively by this thread on error exit.
        unsafe {
            CFMachPortInvalidate(tap);
            CFRelease(tap as CFTypeRef);
        }
        let _ = ready_tx.send(Err(ClientError::Input(
            "failed to create CFRunLoopSource for CGEventTap".to_owned(),
        )));
        return;
    }

    // SAFETY: Calling `CFRunLoopGetCurrent` on the dedicated run-loop thread returns its run loop.
    let run_loop = unsafe { CFRunLoopGetCurrent() };
    if run_loop.is_null() {
        context.tap_port.store(ptr::null_mut(), Ordering::Release);
        // SAFETY: Both `source` and `tap` are owned exclusively by this thread on error exit.
        unsafe {
            CFRelease(source as CFTypeRef);
            CFMachPortInvalidate(tap);
            CFRelease(tap as CFTypeRef);
        }
        let _ = ready_tx.send(Err(ClientError::Input(
            "failed to get current CFRunLoop for CGEventTap".to_owned(),
        )));
        return;
    }

    // SAFETY: Retain `run_loop` so the parent handle can safely call `CFRunLoopStop` until Drop
    // releases it after joining this thread.
    unsafe {
        let _ = CFRetain(run_loop as CFTypeRef);
        CFRunLoopAddSource(run_loop, source, kCFRunLoopCommonModes);
        CGEventTapEnable(tap, true);
    }

    if ready_tx
        .send(Ok(InitHandles {
            run_loop: run_loop as usize,
            tap: tap as usize,
            source: source as usize,
        }))
        .is_err()
    {
        context.stop_requested.store(true, Ordering::Release);
    }

    // Using `CFRunLoopRunInMode` with a short timeout prevents a startup race where `Drop` calls
    // `CFRunLoopStop` just before the thread enters the run loop.
    while !context.stop_requested.load(Ordering::Acquire) {
        // SAFETY: Runs this thread's own run loop in the default mode (included in common modes).
        unsafe {
            let _ = CFRunLoopRunInMode(kCFRunLoopDefaultMode, RUN_LOOP_POLL_SECONDS, 0);
        }
    }

    // SAFETY: Detach the run-loop source and clear `tap_port` before exiting the thread so the
    // parent can safely invalidate and release CF objects after `join()`.
    unsafe {
        CFRunLoopRemoveSource(run_loop, source, kCFRunLoopCommonModes);
    }
    context.tap_port.store(ptr::null_mut(), Ordering::Release);
}

extern "C" fn event_tap_callback(
    _proxy: CGEventTapProxy,
    event_type: CGEventType,
    event: CGEventRef,
    user_info: *mut c_void,
) -> CGEventRef {
    catch_unwind(AssertUnwindSafe(|| {
        if user_info.is_null() || event.is_null() {
            return event;
        }

        // SAFETY: `user_info` was created via `Arc::into_raw` and remains valid until the parent
        // joins this thread after `CFMachPortInvalidate`.
        let context = unsafe { &*(user_info as *const CallbackContext) };

        if event_type == K_CG_EVENT_TAP_DISABLED_BY_TIMEOUT {
            let tap = context.tap_port.load(Ordering::Acquire);
            if !tap.is_null() {
                // SAFETY: `tap` is valid while non-null on the run-loop thread.
                unsafe {
                    CGEventTapEnable(tap, true);
                }
            }
            return event;
        }

        if event_type == K_CG_EVENT_TAP_DISABLED_BY_USER_INPUT {
            context.state.set_active(false);
            return event;
        }

        if !context.state.is_active_fast() {
            return event;
        }

        // SAFETY: `event` is checked non-null above.
        let raw_vk = unsafe { CGEventGetIntegerValueField(event, K_CG_KEYBOARD_EVENT_KEYCODE) };
        let Ok(vk) = u16::try_from(raw_vk) else {
            return event;
        };
        let Some(code) = macos_vk_to_key_code(vk) else {
            return event;
        };

        let pressed = match event_type {
            K_CG_EVENT_KEY_DOWN => true,
            K_CG_EVENT_KEY_UP => false,
            K_CG_EVENT_FLAGS_CHANGED => {
                // SAFETY: `event` is checked non-null above.
                let flags = unsafe { CGEventGetFlags(event) };
                let Some(is_down) = macos_modifier_pressed(code, flags) else {
                    return event;
                };
                is_down
            }
            _ => return event,
        };

        if context.state.handle_key_event(code, pressed) {
            ptr::null_mut()
        } else {
            event
        }
    }))
    .unwrap_or(event)
}

fn macos_modifier_pressed(code: KeyCode, flags: CGEventFlags) -> Option<bool> {
    let mask = match code {
        KeyCode::ControlLeft => NX_DEVICELCTLKEYMASK,
        KeyCode::ControlRight => NX_DEVICERCTLKEYMASK,
        KeyCode::ShiftLeft => NX_DEVICELSHIFTKEYMASK,
        KeyCode::ShiftRight => NX_DEVICERSHIFTKEYMASK,
        KeyCode::AltLeft => NX_DEVICELALTKEYMASK,
        KeyCode::AltRight => NX_DEVICERALTKEYMASK,
        KeyCode::MetaLeft => NX_DEVICELCMDKEYMASK,
        KeyCode::MetaRight => NX_DEVICERCMDKEYMASK,
        KeyCode::CapsLock => NX_ALPHASHIFTMASK,
        _ => return None,
    };
    Some((flags & mask) != 0)
}
