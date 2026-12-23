#![allow(unsafe_code)]

use objc2_service_management::{SMAppService, SMAppServiceStatus};

use crate::HostError;

pub fn is_login_item_enabled() -> Result<bool, HostError> {
    // SAFETY: `SMAppService::mainAppService` targets the valid `SMAppService` class from
    // Apple's ServiceManagement framework and returns a retained main-app login item handle.
    let service = unsafe { SMAppService::mainAppService() };
    // SAFETY: `service` is a valid retained `SMAppService` instance.
    let status = unsafe { service.status() };
    Ok(matches!(status, SMAppServiceStatus::Enabled))
}

pub fn set_login_item_enabled(enabled: bool) -> Result<(), HostError> {
    // SAFETY: `SMAppService::mainAppService` targets the valid `SMAppService` class from
    // Apple's ServiceManagement framework and returns a retained main-app login item handle.
    let service = unsafe { SMAppService::mainAppService() };
    // SAFETY: `service` is a valid retained `SMAppService` instance.
    let current_status = unsafe { service.status() };

    if enabled {
        if matches!(current_status, SMAppServiceStatus::Enabled) {
            return Ok(());
        }
        // SAFETY: `registerAndReturnError` is invoked on a valid `SMAppService` instance;
        // `objc2` initializes the `NSError` out-pointer and converts any error into `Err`.
        unsafe { service.registerAndReturnError() }.map_err(|err| {
            HostError::LoginItem(format!(
                "failed to register login item: {}",
                err.localizedDescription()
            ))
        })
    } else {
        if matches!(current_status, SMAppServiceStatus::NotRegistered) {
            return Ok(());
        }
        // SAFETY: `unregisterAndReturnError` is invoked on a valid `SMAppService` instance;
        // `objc2` initializes the `NSError` out-pointer and converts any error into `Err`.
        unsafe { service.unregisterAndReturnError() }.map_err(|err| {
            HostError::LoginItem(format!(
                "failed to unregister login item: {}",
                err.localizedDescription()
            ))
        })
    }
}
