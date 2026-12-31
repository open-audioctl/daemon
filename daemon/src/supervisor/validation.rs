//! Contract validation and write-guard helpers for driver RPC payloads.

use open_audioctl_contract::{
    ContractError, ContractErrorCode, DeviceSnapshot, SectionSnapshot, Snapshot, validate,
};

use super::{ManagedDeviceInfo, SYSTEM_PREFIX};

pub(super) fn validation_to_protocol_err(violations: &[String]) -> ContractError {
    ContractError::new(
        ContractErrorCode::ProtocolError,
        format!("contract validation failed: {}", violations.join("; ")),
    )
}

pub(super) fn validate_vendor_write(
    info: &ManagedDeviceInfo,
    device_id: &str,
    active_action: bool,
) -> Result<(), ContractError> {
    if !info.conflicting_drivers.is_empty() {
        return Err(ContractError::new(
            ContractErrorCode::PreconditionFailed,
            format!(
                "endpoint disputed between drivers: {}",
                info.conflicting_drivers.join(", ")
            ),
        ));
    }
    if info.degraded {
        return Err(ContractError::new(
            ContractErrorCode::PreconditionFailed,
            format!(
                "driver {} is degraded; refresh devices to reconnect",
                info.descriptor.driver_id
            ),
        ));
    }
    if !active_action {
        if !info.connected {
            return Err(ContractError::new(
                ContractErrorCode::PreconditionFailed,
                format!("device {device_id:?} is disconnected"),
            ));
        }
        if !info.writable {
            return Err(ContractError::new(
                ContractErrorCode::ReadOnly,
                format!("device {device_id:?} is read-only"),
            ));
        }
    }
    Ok(())
}

pub(super) fn validate_driver_overview(snap: &DeviceSnapshot) -> Result<(), ContractError> {
    validate::validate_device_snapshot(snap).map_err(|v| validation_to_protocol_err(&v))?;
    for s in &snap.sections {
        if s.id.starts_with(SYSTEM_PREFIX) {
            return Err(ContractError::new(
                ContractErrorCode::ProtocolError,
                format!("driver must not declare reserved section id {:?}", s.id),
            ));
        }
    }
    for c in &snap.quick_controls {
        if c.id.starts_with(SYSTEM_PREFIX) {
            return Err(ContractError::new(
                ContractErrorCode::ProtocolError,
                format!("driver must not declare reserved control id {:?}", c.id),
            ));
        }
    }
    Ok(())
}

pub(super) fn validate_driver_section(sec: &SectionSnapshot) -> Result<(), ContractError> {
    validate::validate_section_snapshot(sec).map_err(|v| validation_to_protocol_err(&v))?;
    if sec.section_id.starts_with(SYSTEM_PREFIX) {
        return Err(ContractError::new(
            ContractErrorCode::ProtocolError,
            format!(
                "driver must not declare reserved section id {:?}",
                sec.section_id
            ),
        ));
    }
    for g in &sec.groups {
        for c in &g.controls {
            if c.id.starts_with(SYSTEM_PREFIX) {
                return Err(ContractError::new(
                    ContractErrorCode::ProtocolError,
                    format!("driver must not declare reserved control id {:?}", c.id),
                ));
            }
        }
    }
    Ok(())
}

pub(super) fn validate_driver_overview_identity(
    snap: &DeviceSnapshot,
    expected_device_id: &str,
    expected_driver_id: &str,
) -> Result<(), ContractError> {
    if snap.device.id != expected_device_id {
        return Err(ContractError::new(
            ContractErrorCode::ProtocolError,
            format!(
                "driver returned overview for device {:?}, expected {:?}",
                snap.device.id, expected_device_id
            ),
        ));
    }
    if snap.device.driver_id != expected_driver_id {
        return Err(ContractError::new(
            ContractErrorCode::ProtocolError,
            format!(
                "driver returned overview with driverId {:?}, expected {:?}",
                snap.device.driver_id, expected_driver_id
            ),
        ));
    }
    Ok(())
}

pub(super) fn validate_driver_section_identity(
    sec: &SectionSnapshot,
    expected_device_id: &str,
    expected_section_id: Option<&str>,
) -> Result<(), ContractError> {
    if sec.device_id != expected_device_id {
        return Err(ContractError::new(
            ContractErrorCode::ProtocolError,
            format!(
                "driver returned section for device {:?}, expected {:?}",
                sec.device_id, expected_device_id
            ),
        ));
    }
    if let Some(expected_sec) = expected_section_id
        && sec.section_id != expected_sec
    {
        return Err(ContractError::new(
            ContractErrorCode::ProtocolError,
            format!(
                "driver returned section {:?}, expected {:?}",
                sec.section_id, expected_sec
            ),
        ));
    }
    Ok(())
}

pub(super) fn validate_driver_snapshot_identity(
    snap: &Snapshot,
    expected_device_id: &str,
    expected_driver_id: &str,
) -> Result<(), ContractError> {
    match snap {
        Snapshot::Overview(ov) => {
            validate_driver_overview_identity(ov, expected_device_id, expected_driver_id)
        }
        Snapshot::Section(sec) => validate_driver_section_identity(sec, expected_device_id, None),
    }
}

pub(super) fn validate_driver_snapshot(snap: &Snapshot) -> Result<(), ContractError> {
    match snap {
        Snapshot::Overview(ov) => validate_driver_overview(ov),
        Snapshot::Section(sec) => validate_driver_section(sec),
    }
}
