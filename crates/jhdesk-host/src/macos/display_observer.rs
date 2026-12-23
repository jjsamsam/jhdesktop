#![allow(unsafe_code)]

use std::ffi::c_void;
use std::sync::Arc;

use tokio::sync::mpsc;

use crate::HostError;

type CGDirectDisplayID = u32;
type CGDisplayChangeSummaryFlags = u32;
type CGError = i32;

const K_CG_ERROR_SUCCESS: CGError = 0;

pub const K_CG_DISPLAY_BEGIN_CONFIGURATION_FLAG: u32 = 1 << 0;
pub const K_CG_DISPLAY_SET_MODE_FLAG: u32 = 1 << 3;
pub const K_CG_DISPLAY_ADD_FLAG: u32 = 1 << 4;
pub const K_CG_DISPLAY_REMOVE_FLAG: u32 = 1 << 5;
pub const K_CG_DISPLAY_ENABLED_FLAG: u32 = 1 << 8;
pub const K_CG_DISPLAY_DISABLED_FLAG: u32 = 1 << 9;
pub const K_CG_DISPLAY_DESKTOP_SHAPE_CHANGED_FLAG: u32 = 1 << 12;

type CGDisplayReconfigurationCallBack = extern "C" fn(
    display: CGDirectDisplayID,
    flags: CGDisplayChangeSummaryFlags,
    user_info: *mut c_void,
);

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGDisplayRegisterReconfigurationCallback(
        callback: CGDisplayReconfigurationCallBack,
        user_info: *mut c_void,
    ) -> CGError;
    fn CGDisplayRemoveReconfigurationCallback(
        callback: CGDisplayReconfigurationCallBack,
        user_info: *mut c_void,
    ) -> CGError;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DisplayReconfigEvent {
    pub display_id: u32,
    pub flags: u32,
}

pub fn flags_require_restart(flags: u32) -> bool {
    if (flags & K_CG_DISPLAY_BEGIN_CONFIGURATION_FLAG) != 0 {
        return false;
    }
    const RESTART_MASK: u32 = K_CG_DISPLAY_SET_MODE_FLAG
        | K_CG_DISPLAY_ADD_FLAG
        | K_CG_DISPLAY_REMOVE_FLAG
        | K_CG_DISPLAY_ENABLED_FLAG
        | K_CG_DISPLAY_DISABLED_FLAG
        | K_CG_DISPLAY_DESKTOP_SHAPE_CHANGED_FLAG;
    (flags & RESTART_MASK) != 0
}

extern "C" fn reconfig_callback(
    display: CGDirectDisplayID,
    flags: CGDisplayChangeSummaryFlags,
    user_info: *mut c_void,
) {
    if user_info.is_null() {
        return;
    }
    let _ = std::panic::catch_unwind(|| {
        // SAFETY: `user_info` was created via `Arc::into_raw` in `DisplayObserver::register`
        // and stays valid until `DisplayObserver::drop` calls
        // `CGDisplayRemoveReconfigurationCallback` before reclaiming the `Arc`.
        // `UnboundedSender::send` is non-blocking and thread-safe.
        let tx = unsafe { &*(user_info as *const mpsc::UnboundedSender<DisplayReconfigEvent>) };
        let _ = tx.send(DisplayReconfigEvent {
            display_id: display,
            flags,
        });
    });
}

pub struct DisplayObserver {
    tx_ptr: *const mpsc::UnboundedSender<DisplayReconfigEvent>,
}

// SAFETY: `UnboundedSender<DisplayReconfigEvent>` is `Send + Sync` and CoreGraphics allows
// removing a registered callback with the same function pointer and `user_info` value.
unsafe impl Send for DisplayObserver {}

impl DisplayObserver {
    pub fn register() -> Result<(Self, mpsc::UnboundedReceiver<DisplayReconfigEvent>), HostError> {
        let (tx, rx) = mpsc::unbounded_channel();
        let tx_ptr = Arc::into_raw(Arc::new(tx));

        // SAFETY: `reconfig_callback` matches `CGDisplayReconfigurationCallBack` ABI and
        // `tx_ptr` stays valid until `CGDisplayRemoveReconfigurationCallback` completes in `Drop`
        // (or is immediately reclaimed on registration failure below).
        let status = unsafe {
            CGDisplayRegisterReconfigurationCallback(reconfig_callback, tx_ptr as *mut c_void)
        };
        if status != K_CG_ERROR_SUCCESS {
            // SAFETY: Registration failed so CoreGraphics does not retain `tx_ptr`.
            unsafe {
                drop(Arc::from_raw(tx_ptr));
            }
            return Err(HostError::Capture(format!(
                "CGDisplayRegisterReconfigurationCallback failed with CGError {status}"
            )));
        }

        Ok((Self { tx_ptr }, rx))
    }
}

impl Drop for DisplayObserver {
    fn drop(&mut self) {
        // SAFETY: Removing the callback BEFORE reclaiming `self.tx_ptr` guarantees CoreGraphics
        // will not invoke `reconfig_callback` with a dangling pointer.
        unsafe {
            let _ = CGDisplayRemoveReconfigurationCallback(
                reconfig_callback,
                self.tx_ptr as *mut c_void,
            );
            drop(Arc::from_raw(self.tx_ptr));
        }
    }
}
