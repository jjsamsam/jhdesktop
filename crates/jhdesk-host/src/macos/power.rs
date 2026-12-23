#![allow(unsafe_code)]

use std::ffi::c_void;

use core_foundation::base::TCFType;
use core_foundation::string::CFString;

use crate::HostError;

type IOPMAssertionID = u32;
type IOPMAssertionLevel = u32;
type IOPMUserActiveType = u32;
type IOReturn = i32;
type CFStringRef = *const c_void;

const K_IO_RETURN_SUCCESS: IOReturn = 0;
const K_IO_PM_ASSERTION_LEVEL_ON: IOPMAssertionLevel = 255;
const K_IO_PM_USER_ACTIVE_LOCAL: IOPMUserActiveType = 0;

const ASSERTION_PREVENT_USER_IDLE_SYSTEM_SLEEP: &str = "PreventUserIdleSystemSleep";
const ASSERTION_PREVENT_USER_IDLE_DISPLAY_SLEEP: &str = "PreventUserIdleDisplaySleep";

#[link(name = "IOKit", kind = "framework")]
extern "C" {
    fn IOPMAssertionCreateWithName(
        assertion_type: CFStringRef,
        assertion_level: IOPMAssertionLevel,
        assertion_name: CFStringRef,
        assertion_id: *mut IOPMAssertionID,
    ) -> IOReturn;
    fn IOPMAssertionRelease(assertion_id: IOPMAssertionID) -> IOReturn;
    fn IOPMAssertionDeclareUserActivity(
        assertion_name: CFStringRef,
        user_type: IOPMUserActiveType,
        assertion_id: *mut IOPMAssertionID,
    ) -> IOReturn;
}

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGPreflightScreenCaptureAccess() -> bool;
}

#[link(name = "ApplicationServices", kind = "framework")]
extern "C" {
    fn AXIsProcessTrusted() -> u8;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PermissionStatus {
    pub screen_recording: bool,
    pub accessibility: bool,
}

impl PermissionStatus {
    pub fn all_granted(&self) -> bool {
        self.screen_recording && self.accessibility
    }
}

pub fn check_macos_permissions() -> PermissionStatus {
    // SAFETY: `CGPreflightScreenCaptureAccess` is a thread-safe zero-argument CoreGraphics
    // query returning C `_Bool` (`bool`).
    let screen_recording = unsafe { CGPreflightScreenCaptureAccess() };
    // SAFETY: `AXIsProcessTrusted` is a thread-safe zero-argument ApplicationServices query
    // returning Carbon `Boolean` (`unsigned char` / `u8`, not C `_Bool`); convert via `!= 0`.
    let accessibility = unsafe { AXIsProcessTrusted() } != 0;
    PermissionStatus {
        screen_recording,
        accessibility,
    }
}

#[must_use = "dropping PowerAssertion immediately releases the power assertion"]
pub struct PowerAssertion {
    id: IOPMAssertionID,
}

impl PowerAssertion {
    fn create(assertion_type: &str, name: &str) -> Result<Self, HostError> {
        let cf_type = CFString::new(assertion_type);
        let cf_name = CFString::new(name);
        let mut assertion_id: IOPMAssertionID = 0;

        // SAFETY: `cf_type` and `cf_name` are valid live `CFString` values created via safe
        // `core-foundation` wrappers, and `assertion_id` points to initialized stack storage.
        // Return code is checked against `kIOReturnSuccess` before wrapping the ID in RAII.
        let status = unsafe {
            IOPMAssertionCreateWithName(
                cf_type.as_concrete_TypeRef() as CFStringRef,
                K_IO_PM_ASSERTION_LEVEL_ON,
                cf_name.as_concrete_TypeRef() as CFStringRef,
                &mut assertion_id,
            )
        };
        if status != K_IO_RETURN_SUCCESS {
            return Err(HostError::Power(format!(
                "IOPMAssertionCreateWithName({assertion_type}) failed with IOReturn {status}"
            )));
        }
        if assertion_id == 0 {
            return Err(HostError::Power(format!(
                "IOPMAssertionCreateWithName({assertion_type}) returned null assertion ID"
            )));
        }

        Ok(Self { id: assertion_id })
    }
}

impl Drop for PowerAssertion {
    fn drop(&mut self) {
        // SAFETY: `self.id` was returned by a successful `IOPMAssertionCreateWithName` or
        // `IOPMAssertionDeclareUserActivity` call, and `Drop` runs exactly once.
        let status = unsafe { IOPMAssertionRelease(self.id) };
        if status != K_IO_RETURN_SUCCESS {
            tracing::warn!(
                assertion_id = self.id,
                io_return = status,
                "IOPMAssertionRelease failed"
            );
        }
    }
}

#[derive(Default)]
pub struct PowerManager {
    idle_sleep_assertion: Option<PowerAssertion>,
    last_wake_assertion: Option<PowerAssertion>,
}

impl PowerManager {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_idle_sleep_prevented(&self) -> bool {
        self.idle_sleep_assertion.is_some()
    }

    pub fn set_idle_sleep_prevention(&mut self, enabled: bool) -> Result<(), HostError> {
        if enabled {
            if self.idle_sleep_assertion.is_none() {
                let assertion = PowerAssertion::create(
                    ASSERTION_PREVENT_USER_IDLE_SYSTEM_SLEEP,
                    "jhdesk remote host active",
                )?;
                self.idle_sleep_assertion = Some(assertion);
            }
        } else {
            self.idle_sleep_assertion = None;
        }
        Ok(())
    }

    pub fn wake_display_for_session(&mut self) -> Result<(), HostError> {
        let cf_name = CFString::new("jhdesk remote session connected");
        let mut assertion_id: IOPMAssertionID = 0;

        // SAFETY: `cf_name` is a valid non-null `CFString` created via `core-foundation`, and
        // `assertion_id` is initialized stack storage. Return code is checked against
        // `kIOReturnSuccess`, and any non-zero returned assertion ID is wrapped in RAII
        // `PowerAssertion` so `IOPMAssertionRelease` runs exactly once on replacement or drop.
        let status = unsafe {
            IOPMAssertionDeclareUserActivity(
                cf_name.as_concrete_TypeRef() as CFStringRef,
                K_IO_PM_USER_ACTIVE_LOCAL,
                &mut assertion_id,
            )
        };
        if status != K_IO_RETURN_SUCCESS {
            return Err(HostError::Power(format!(
                "IOPMAssertionDeclareUserActivity failed with IOReturn {status}"
            )));
        }

        if assertion_id != 0 {
            self.last_wake_assertion = Some(PowerAssertion { id: assertion_id });
        }
        Ok(())
    }

    pub fn acquire_active_session_display_awake(&self) -> Result<PowerAssertion, HostError> {
        PowerAssertion::create(
            ASSERTION_PREVENT_USER_IDLE_DISPLAY_SLEEP,
            "jhdesk active remote session",
        )
    }
}
