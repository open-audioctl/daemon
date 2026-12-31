//! Per-device RPC execution (`get_overview`, `read_metrics`, `read_section`, `set_control`,
//! `invoke_action`, `get_asset`) and snapshot enrichment.

use std::sync::Arc;

use base64::Engine;
use open_audioctl_contract::{
    ActionInput, AssetData, Confirmation, ContractError, ContractErrorCode, ControlValue,
    DeviceSnapshot, DiscoveredDevice, Locale, Metric, RpcCall, RpcResult, SYSTEM_DRIVER_ID,
    SectionSnapshot, Snapshot, validate,
};

use super::process::NORMAL_RPC_TIMEOUT;
use super::validation::{
    validate_driver_overview, validate_driver_overview_identity, validate_driver_section,
    validate_driver_section_identity, validate_driver_snapshot, validate_driver_snapshot_identity,
    validate_vendor_write, validation_to_protocol_err,
};
use super::{SYSTEM_PREFIX, Supervisor, SupervisorDelta};
use crate::audio::{self, SYSTEM_AUDIO_SECTION_ID};

const MAX_ASSET_BYTES: usize = 2 * 1024 * 1024;

impl Supervisor {
    /// Read localized [`DeviceSnapshot`] for `device_id`, merging `system.audio` metadata,
    /// output/input node names, TWS battery cache, and endpoint conflict warnings.
    ///
    /// # Errors
    ///
    /// Returns [`ContractError`] if the device is unknown, driver RPC fails, or driver snapshot is invalid.
    pub async fn get_overview(
        &self,
        device_id: &str,
        raw_locale: &str,
        client_name: Option<&str>,
    ) -> Result<DeviceSnapshot, ContractError> {
        self.record_client(device_id, client_name).await;
        let locale = parse_request_locale(raw_locale);
        let queue = self.queue_for(device_id).await;
        let _permit = queue.acquire().await?;

        let (info, candidates, proc_opt) = self.lookup_device(device_id).await?;
        let pw_index = self.audio_cache.snapshot().await;
        let audio_state =
            pw_index.merged_state_for_candidates(&info.descriptor.address, &candidates);

        if info.descriptor.driver_id == SYSTEM_DRIVER_ID || (proc_opt.is_none() && info.degraded) {
            let metrics = self
                .build_system_metrics(device_id, &info.descriptor.address, &candidates, &locale)
                .await;
            let snap = if info.descriptor.driver_id == SYSTEM_DRIVER_ID {
                audio::build_system_device_snapshot(
                    &info.descriptor,
                    &audio_state,
                    metrics,
                    &locale,
                )
            } else {
                audio::build_degraded_device_snapshot(
                    &info.descriptor,
                    &audio_state,
                    metrics,
                    &locale,
                )
            };
            validate::validate_device_snapshot(&snap)
                .map_err(|v| validation_to_protocol_err(&v))?;
            return Ok(snap);
        }

        let Some(proc) = proc_opt else {
            return Err(ContractError::new(
                ContractErrorCode::TransportError,
                format!("driver {} is not running", info.descriptor.driver_id),
            ));
        };
        let res = proc
            .call(
                &RpcCall::GetOverview(open_audioctl_contract::DeviceLocaleParams {
                    device_id: device_id.to_owned(),
                    locale: locale.canonical_tag(),
                }),
                NORMAL_RPC_TIMEOUT,
            )
            .await?;

        let RpcResult::Overview(mut snap) = res else {
            return Err(ContractError::new(
                ContractErrorCode::ProtocolError,
                "unexpected get_overview payload",
            ));
        };
        validate_driver_overview_identity(&snap, device_id, &info.descriptor.driver_id)?;
        validate_driver_overview(&snap)?;
        self.merge_vendor_tws_metrics(
            device_id,
            &info.descriptor.address,
            &candidates,
            &locale,
            &mut snap.metrics,
        )
        .await;
        self.record_controls_metadata(device_id, &snap.quick_controls)
            .await;
        self.update_active_job_from_controls(device_id, None, snap.quick_controls.iter())
            .await;

        apply_overview_audio_overlay(&mut snap, &audio_state, &info.conflicting_drivers, &locale);

        validate::validate_device_snapshot(&snap).map_err(|v| validation_to_protocol_err(&v))?;
        Ok(*snap)
    }

    /// Read lightweight localized [`Metric`] list for `device_id`.
    ///
    /// # Errors
    ///
    /// Returns [`ContractError`] if the device is unknown, driver RPC fails, or metrics are invalid.
    pub async fn read_metrics(
        &self,
        device_id: &str,
        raw_locale: &str,
        client_name: Option<&str>,
    ) -> Result<Vec<Metric>, ContractError> {
        self.record_client(device_id, client_name).await;
        let locale = parse_request_locale(raw_locale);
        let queue = self.queue_for(device_id).await;
        let _permit = queue.acquire().await?;

        let (info, candidates, proc_opt) = self.lookup_device(device_id).await?;
        if info.descriptor.driver_id == SYSTEM_DRIVER_ID || (proc_opt.is_none() && info.degraded) {
            let metrics = self
                .build_system_metrics(device_id, &info.descriptor.address, &candidates, &locale)
                .await;
            validate::validate_metrics(&metrics).map_err(|v| validation_to_protocol_err(&v))?;
            return Ok(metrics);
        }

        let Some(proc) = proc_opt else {
            return Err(ContractError::new(
                ContractErrorCode::TransportError,
                format!("driver {} is not running", info.descriptor.driver_id),
            ));
        };
        let res = proc
            .call(
                &RpcCall::ReadMetrics(open_audioctl_contract::DeviceLocaleParams {
                    device_id: device_id.to_owned(),
                    locale: locale.canonical_tag(),
                }),
                NORMAL_RPC_TIMEOUT,
            )
            .await?;
        let RpcResult::Metrics(mut metrics_res) = res else {
            return Err(ContractError::new(
                ContractErrorCode::ProtocolError,
                "unexpected read_metrics payload",
            ));
        };
        self.merge_vendor_tws_metrics(
            device_id,
            &info.descriptor.address,
            &candidates,
            &locale,
            &mut metrics_res.metrics,
        )
        .await;
        validate::validate_metrics(&metrics_res.metrics)
            .map_err(|v| validation_to_protocol_err(&v))?;
        Ok(metrics_res.metrics)
    }

    /// Read localized [`SectionSnapshot`] for `device_id` and `section_id`.
    ///
    /// # Errors
    ///
    /// Returns [`ContractError`] if device/section is unknown, driver RPC fails, or snapshot is invalid.
    pub async fn read_section(
        &self,
        device_id: &str,
        section_id: &str,
        raw_locale: &str,
        client_name: Option<&str>,
    ) -> Result<SectionSnapshot, ContractError> {
        self.record_client(device_id, client_name).await;
        let locale = parse_request_locale(raw_locale);
        let queue = self.queue_for(device_id).await;
        let _permit = queue.acquire().await?;

        let (info, candidates, proc_opt) = self.lookup_device(device_id).await?;
        if section_id == SYSTEM_AUDIO_SECTION_ID {
            let pw_index = self.audio_cache.snapshot().await;
            let audio_state =
                pw_index.merged_state_for_candidates(&info.descriptor.address, &candidates);
            if !audio_state.has_audio() {
                return Err(ContractError::new(
                    ContractErrorCode::UnknownSection,
                    format!("section {section_id:?} not available for {device_id}"),
                ));
            }
            let sec = audio::build_system_audio_section(device_id, &audio_state, &locale);
            validate::validate_section_snapshot(&sec)
                .map_err(|v| validation_to_protocol_err(&v))?;
            return Ok(sec);
        }

        if info.descriptor.driver_id == SYSTEM_DRIVER_ID {
            return Err(ContractError::new(
                ContractErrorCode::UnknownSection,
                format!("unknown section {section_id:?}"),
            ));
        }

        let proc = proc_opt.ok_or_else(|| {
            ContractError::new(
                ContractErrorCode::TransportError,
                format!("driver {} is not running", info.descriptor.driver_id),
            )
        })?;
        let res = proc
            .call(
                &RpcCall::ReadSection(open_audioctl_contract::ReadSectionParams {
                    device_id: device_id.to_owned(),
                    section_id: section_id.to_owned(),
                    locale: locale.canonical_tag(),
                }),
                NORMAL_RPC_TIMEOUT,
            )
            .await?;
        let RpcResult::Section(sec) = res else {
            return Err(ContractError::new(
                ContractErrorCode::ProtocolError,
                "unexpected read_section payload",
            ));
        };
        validate_driver_section_identity(&sec, device_id, Some(section_id))?;
        validate_driver_section(&sec)?;
        self.record_section_metadata(device_id, &sec).await;
        self.update_active_job_from_controls(
            device_id,
            Some(&sec.section_id),
            sec.groups.iter().flat_map(|g| &g.controls),
        )
        .await;
        Ok(sec)
    }

    /// Write a typed [`ControlValue`] to `control_id` on `device_id`.
    ///
    /// # Errors
    ///
    /// Returns [`ContractError`] on conflict block, invalid value, missing confirmation, or RPC error.
    pub async fn set_control(
        &self,
        device_id: &str,
        control_id: &str,
        value: ControlValue,
        confirmation: Confirmation,
        raw_locale: &str,
        client_name: Option<&str>,
    ) -> Result<Snapshot, ContractError> {
        self.record_client(device_id, client_name).await;
        let locale = parse_request_locale(raw_locale);
        let queue = self.queue_for(device_id).await;
        let _permit = queue.acquire().await?;

        let (info, candidates, proc_opt) = self.lookup_device(device_id).await?;

        if control_id.starts_with(SYSTEM_PREFIX) {
            return self
                .set_system_audio_control(
                    device_id,
                    &info.descriptor.address,
                    &candidates,
                    control_id,
                    &value,
                    confirmation,
                    &locale,
                )
                .await;
        }

        validate_vendor_write(&info, device_id, false)?;

        let proc = proc_opt.ok_or_else(|| {
            ContractError::new(
                ContractErrorCode::TransportError,
                format!("driver {} is not running", info.descriptor.driver_id),
            )
        })?;

        let expects_reconnect = self
            .state
            .read()
            .await
            .expects_reconnect_controls
            .get(&(device_id.to_owned(), control_id.to_owned()))
            .copied()
            .unwrap_or(false);
        let captured = if expects_reconnect {
            audio::capture_playback_for_reconnect(
                self.audio_cache.runner(),
                &info.descriptor.address,
            )
            .await
        } else {
            None
        };

        let res = proc
            .call(
                &RpcCall::SetControl(open_audioctl_contract::SetControlParams {
                    device_id: device_id.to_owned(),
                    locale: locale.canonical_tag(),
                    confirmed: confirmation,
                    control_id: control_id.to_owned(),
                    value,
                }),
                NORMAL_RPC_TIMEOUT,
            )
            .await?;

        let RpcResult::Snapshot(mut snap) = res else {
            return Err(ContractError::new(
                ContractErrorCode::ProtocolError,
                "unexpected set_control payload",
            ));
        };
        validate_driver_snapshot_identity(&snap, device_id, &info.descriptor.driver_id)?;
        validate_driver_snapshot(&snap)?;

        if let Some(captured_playback) = captured {
            let runner = self.audio_cache.runner().clone();
            let addr = info.descriptor.address.clone();
            tokio::spawn(async move {
                audio::resume_playback_after_reconnect(runner, addr, captured_playback).await;
            });
        }

        self.enrich_and_notify_snapshot(
            device_id,
            &info.descriptor.address,
            &candidates,
            &locale,
            &mut snap,
        )
        .await?;
        Ok(snap)
    }

    /// Invoke a declarative action or notice action on `device_id`.
    ///
    /// # Errors
    ///
    /// Returns [`ContractError`] on conflict block, invalid args, missing confirmation, or RPC error.
    pub async fn invoke_action(
        &self,
        device_id: &str,
        action_id: &str,
        args: ActionInput,
        confirmation: Confirmation,
        raw_locale: &str,
        client_name: Option<&str>,
    ) -> Result<Snapshot, ContractError> {
        self.record_client(device_id, client_name).await;
        let locale = parse_request_locale(raw_locale);
        let queue = self.queue_for(device_id).await;
        let _permit = queue.acquire().await?;

        let (info, candidates, proc_opt) = self.lookup_device(device_id).await?;
        let has_active_job = (!info.connected || !info.writable)
            && self.state.read().await.active_jobs.contains(device_id);
        validate_vendor_write(&info, device_id, has_active_job)?;
        let proc = proc_opt.ok_or_else(|| {
            ContractError::new(
                ContractErrorCode::TransportError,
                format!("driver {} is not running", info.descriptor.driver_id),
            )
        })?;

        let res = proc
            .call(
                &RpcCall::InvokeAction(open_audioctl_contract::InvokeActionParams {
                    device_id: device_id.to_owned(),
                    locale: locale.canonical_tag(),
                    confirmed: confirmation,
                    action_id: action_id.to_owned(),
                    args,
                }),
                NORMAL_RPC_TIMEOUT,
            )
            .await?;
        let RpcResult::Snapshot(mut snap) = res else {
            return Err(ContractError::new(
                ContractErrorCode::ProtocolError,
                "unexpected invoke_action payload",
            ));
        };
        validate_driver_snapshot_identity(&snap, device_id, &info.descriptor.driver_id)?;
        validate_driver_snapshot(&snap)?;
        self.enrich_and_notify_snapshot(
            device_id,
            &info.descriptor.address,
            &candidates,
            &locale,
            &mut snap,
        )
        .await?;
        Ok(snap)
    }

    /// Fetch binary artwork for `asset_id` (PNG, bounded to 2 MiB).
    ///
    /// # Errors
    ///
    /// Returns [`ContractErrorCode::InvalidArgs`] if `asset_id` is unknown or invalid.
    pub async fn get_asset(&self, asset_id: &str) -> Result<AssetData, ContractError> {
        if asset_id.trim().is_empty() {
            return Err(ContractError::invalid_args("assetId must not be empty"));
        }
        if asset_id.starts_with("system:") {
            return audio::load_local_system_asset(asset_id)
                .ok_or_else(|| ContractError::invalid_args(format!("unknown asset {asset_id:?}")));
        }
        let proc = {
            let st = self.state.read().await;
            let owner_driver = st.devices.values().find_map(|d| {
                (d.info.descriptor.visual.asset_id.as_deref() == Some(asset_id))
                    .then(|| d.info.descriptor.driver_id.clone())
            });
            let Some(driver_id) = owner_driver else {
                return Err(ContractError::invalid_args(format!(
                    "unknown asset {asset_id:?}"
                )));
            };
            st.running_drivers
                .get(&driver_id)
                .map(|r| Arc::clone(&r.process))
        };
        let Some(proc) = proc else {
            return Err(ContractError::invalid_args(format!(
                "driver for asset {asset_id:?} is not running"
            )));
        };

        let res = proc
            .call(
                &RpcCall::GetAsset(open_audioctl_contract::GetAssetParams {
                    asset_id: asset_id.to_owned(),
                }),
                NORMAL_RPC_TIMEOUT,
            )
            .await?;
        let RpcResult::Asset(asset) = res else {
            return Err(ContractError::new(
                ContractErrorCode::ProtocolError,
                "unexpected get_asset payload",
            ));
        };
        if asset.mime_type != "image/png" {
            return Err(ContractError::new(
                ContractErrorCode::ProtocolError,
                format!("unsupported asset mimeType {:?}", asset.mime_type),
            ));
        }
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(asset.data.as_bytes())
            .map_err(|err| {
                ContractError::new(
                    ContractErrorCode::ProtocolError,
                    format!("invalid base64 asset data: {err}"),
                )
            })?;
        if bytes.is_empty() || bytes.len() > MAX_ASSET_BYTES {
            return Err(ContractError::new(
                ContractErrorCode::ProtocolError,
                "asset payload size out of bounds",
            ));
        }
        Ok(AssetData {
            mime_type: asset.mime_type,
            bytes,
        })
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "forwards already-resolved device lookup and validated request inputs to system.audio write path"
    )]
    async fn set_system_audio_control(
        &self,
        device_id: &str,
        descriptor_address: &str,
        candidates: &[DiscoveredDevice],
        control_id: &str,
        value: &ControlValue,
        confirmation: Confirmation,
        locale: &Locale,
    ) -> Result<Snapshot, ContractError> {
        let pw_index = self.audio_cache.snapshot().await;
        let audio_state = pw_index.merged_state_for_candidates(descriptor_address, candidates);
        let target_addr = if audio_state.address.is_empty() {
            descriptor_address
        } else {
            audio_state.address.as_str()
        };
        let updated_state = audio::apply_system_audio_control(
            &self.audio_cache,
            target_addr,
            control_id,
            value,
            confirmation,
        )
        .await?;
        let section = audio::build_system_audio_section(device_id, &updated_state, locale);
        validate::validate_section_snapshot(&section)
            .map_err(|v| validation_to_protocol_err(&v))?;
        {
            let mut st = self.state.write().await;
            if let Some(dev) = st.devices.get_mut(device_id) {
                dev.last_audio_state = updated_state;
            }
        }
        let rev = self.bump_revision(device_id).await;
        self.emit_delta(SupervisorDelta::SectionChanged {
            device_id: device_id.to_owned(),
            section_id: SYSTEM_AUDIO_SECTION_ID.to_owned(),
            revision: rev,
        })
        .await;
        self.emit_delta(SupervisorDelta::OverviewChanged {
            device_id: device_id.to_owned(),
            revision: rev,
        })
        .await;
        Ok(Snapshot::Section(section))
    }

    async fn enrich_and_notify_snapshot(
        &self,
        device_id: &str,
        descriptor_address: &str,
        candidates: &[DiscoveredDevice],
        locale: &Locale,
        snap: &mut Snapshot,
    ) -> Result<(), ContractError> {
        self.clear_coalesced_device_events(device_id).await;
        let rev = self.bump_revision(device_id).await;
        match snap {
            Snapshot::Overview(ov) => {
                self.merge_vendor_tws_metrics(
                    device_id,
                    descriptor_address,
                    candidates,
                    locale,
                    &mut ov.metrics,
                )
                .await;
                let pw_index = self.audio_cache.snapshot().await;
                let audio_state =
                    pw_index.merged_state_for_candidates(&ov.device.address, candidates);
                apply_overview_audio_overlay(ov, &audio_state, &[], locale);
                self.record_controls_metadata(device_id, &ov.quick_controls)
                    .await;
                self.update_active_job_from_controls(device_id, None, ov.quick_controls.iter())
                    .await;
                validate::validate_device_snapshot(ov)
                    .map_err(|v| validation_to_protocol_err(&v))?;
                self.emit_delta(SupervisorDelta::OverviewChanged {
                    device_id: device_id.to_owned(),
                    revision: rev,
                })
                .await;
            }
            Snapshot::Section(sec) => {
                self.record_section_metadata(device_id, sec).await;
                self.update_active_job_from_controls(
                    device_id,
                    Some(&sec.section_id),
                    sec.groups.iter().flat_map(|g| &g.controls),
                )
                .await;
                self.emit_delta(SupervisorDelta::SectionChanged {
                    device_id: device_id.to_owned(),
                    section_id: sec.section_id.clone(),
                    revision: rev,
                })
                .await;
                self.emit_delta(SupervisorDelta::OverviewChanged {
                    device_id: device_id.to_owned(),
                    revision: rev,
                })
                .await;
            }
        }
        Ok(())
    }
}

fn apply_overview_audio_overlay(
    snap: &mut DeviceSnapshot,
    audio_state: &audio::AudioState,
    conflicting_drivers: &[String],
    locale: &Locale,
) {
    if !audio_state.output_names.is_empty() {
        snap.output_names = Some(audio_state.output_names.clone());
    }
    if !audio_state.input_names.is_empty() {
        snap.input_names = Some(audio_state.input_names.clone());
    }
    if audio_state.has_audio() {
        if !snap
            .sections
            .iter()
            .any(|s| s.id == SYSTEM_AUDIO_SECTION_ID)
        {
            snap.sections
                .push(audio::build_system_audio_section_descriptor(locale));
        }
        if snap.subtitle.is_none() {
            snap.subtitle = audio::build_audio_subtitle(audio_state, locale);
            snap.subtitle_section_id = Some(SYSTEM_AUDIO_SECTION_ID.to_owned());
        }
    }
    if !conflicting_drivers.is_empty() {
        snap.writable = false;
        snap.notices
            .push(audio::build_disputed_notice(conflicting_drivers, locale));
    }
}

fn parse_request_locale(raw: &str) -> Locale {
    let session_fallback = std::env::var("LC_ALL")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            std::env::var("LC_MESSAGES")
                .ok()
                .filter(|s| !s.trim().is_empty())
        })
        .or_else(|| std::env::var("LANG").ok().filter(|s| !s.trim().is_empty()))
        .unwrap_or_else(|| "en".to_owned());
    Locale::parse_or_session(raw, &session_fallback)
}
