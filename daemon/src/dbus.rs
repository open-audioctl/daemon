//! D-Bus `v1` service (`io.github.open_audioctl.Daemon`) exporting `ObjectManager`, `Manager1`,
//! and dynamic `Device1` objects strictly matching `spec/dbus/v1/*.xml`.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use futures_util::StreamExt;
use open_audioctl_contract::{
    ActionInput, Confirmation, ContractError, ContractErrorCode, ControlValue, DBUS_ROOT_PATH,
    ReadMetricsResult, SCHEMA_VERSION_V1,
};
use tokio::sync::mpsc;
use zbus::fdo::ObjectManager;
use zbus::object_server::SignalEmitter;
use zbus::zvariant::OwnedObjectPath;
use zbus::{Connection, MatchRule, interface};

use crate::device::{DaemonDbusError, device_kind_wire_name, device_object_path};
use crate::supervisor::{ManagedDeviceInfo, Supervisor, SupervisorDelta};

/// `io.github.open_audioctl.Manager1` D-Bus interface hosted at `/io/github/open_audioctl`.
pub struct Manager1 {
    supervisor: Arc<Supervisor>,
}

impl Manager1 {
    /// Construct a `Manager1` interface backed by `supervisor`.
    #[must_use]
    pub fn new(supervisor: Arc<Supervisor>) -> Self {
        Self { supervisor }
    }
}

#[interface(name = "io.github.open_audioctl.Manager1")]
impl Manager1 {
    #[expect(
        clippy::unused_self,
        reason = "zbus #[interface] property requires &self receiver"
    )]
    #[zbus(property)]
    fn api_version(&self) -> String {
        SCHEMA_VERSION_V1.to_owned()
    }

    #[zbus(property)]
    async fn installed_drivers(&self) -> Vec<String> {
        self.supervisor.installed_driver_ids().await
    }

    #[zbus(property)]
    async fn device_paths(&self) -> Vec<OwnedObjectPath> {
        self.supervisor
            .list_devices()
            .await
            .into_iter()
            .map(|d| device_object_path(&d.descriptor.id))
            .collect()
    }

    #[zbus(property)]
    async fn proxy(&self) -> String {
        self.supervisor.redacted_proxy().await
    }

    async fn refresh(&self) -> Result<(), DaemonDbusError> {
        self.supervisor.refresh_and_sync().await;
        Ok(())
    }

    async fn set_proxy(
        &self,
        proxy_url: &str,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> Result<(), DaemonDbusError> {
        self.supervisor.set_proxy(proxy_url).await?;
        if let Err(err) = self.proxy_changed(&emitter).await {
            eprintln!("open-audioctld: failed emitting Manager1.Proxy PropertiesChanged: {err}");
        }
        Ok(())
    }

    async fn get_asset(&self, asset_id: &str) -> Result<(String, Vec<u8>), DaemonDbusError> {
        let asset = self.supervisor.get_asset(asset_id).await?;
        Ok((asset.mime_type, asset.bytes))
    }

    #[zbus(signal)]
    async fn drivers_reloaded(
        emitter: &SignalEmitter<'_>,
        driver_ids: Vec<String>,
    ) -> zbus::Result<()>;
}

struct Recommendations1 {
    supervisor: Arc<Supervisor>,
}

#[interface(name = "io.github.open_audioctl.Recommendations1")]
impl Recommendations1 {
    async fn get_recommendations(&self) -> Result<String, DaemonDbusError> {
        serde_json::to_string(&self.supervisor.recommendations().await).map_err(|err| {
            DaemonDbusError::new(
                ContractErrorCode::InternalError,
                format!("failed serializing recommendations: {err}"),
            )
        })
    }

    #[zbus(signal)]
    async fn recommendations_changed(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;
}

/// `io.github.open_audioctl.Device1` D-Bus interface hosted at `/io/github/open_audioctl/devices/d<hex>`.
pub struct Device1 {
    device_id: String,
    supervisor: Arc<Supervisor>,
}

impl Device1 {
    /// Construct a `Device1` interface bound to `device_id`.
    #[must_use]
    pub fn new(device_id: String, supervisor: Arc<Supervisor>) -> Self {
        Self {
            device_id,
            supervisor,
        }
    }

    async fn info(&self) -> Option<ManagedDeviceInfo> {
        self.supervisor.device_info(&self.device_id).await
    }
}

#[interface(name = "io.github.open_audioctl.Device1")]
impl Device1 {
    #[zbus(property)]
    fn id(&self) -> String {
        self.device_id.clone()
    }

    #[zbus(property)]
    async fn driver_id(&self) -> String {
        self.info()
            .await
            .map_or_else(String::new, |i| i.descriptor.driver_id)
    }

    #[zbus(property)]
    async fn kind(&self) -> String {
        self.info().await.map_or_else(
            || "headphones".to_owned(),
            |i| device_kind_wire_name(i.descriptor.kind).to_owned(),
        )
    }

    #[zbus(property)]
    async fn vendor(&self) -> String {
        self.info()
            .await
            .map_or_else(String::new, |i| i.descriptor.vendor)
    }

    #[zbus(property)]
    async fn model(&self) -> String {
        self.info()
            .await
            .map_or_else(String::new, |i| i.descriptor.model)
    }

    #[zbus(property)]
    async fn display_name(&self) -> String {
        self.info()
            .await
            .map_or_else(String::new, |i| i.descriptor.display_name)
    }

    #[zbus(property)]
    async fn address(&self) -> String {
        self.info()
            .await
            .map_or_else(String::new, |i| i.descriptor.address)
    }

    #[zbus(property)]
    async fn connected(&self) -> bool {
        self.info().await.is_some_and(|i| i.connected)
    }

    #[zbus(property)]
    async fn writable(&self) -> bool {
        self.info().await.is_some_and(|i| i.writable)
    }

    #[zbus(property)]
    async fn theme_icon(&self) -> String {
        self.info().await.map_or_else(
            || "audio-headphones".to_owned(),
            |i| i.descriptor.visual.theme_icon,
        )
    }

    #[zbus(property)]
    async fn asset_id(&self) -> String {
        self.info()
            .await
            .and_then(|i| i.descriptor.visual.asset_id)
            .unwrap_or_default()
    }

    #[zbus(property)]
    async fn revision(&self) -> u64 {
        self.info().await.map_or(0, |i| i.revision)
    }

    async fn get_overview(
        &self,
        locale: &str,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> Result<String, DaemonDbusError> {
        let sender = header.sender().map(zbus::names::UniqueName::as_str);
        let snap = self
            .supervisor
            .get_overview(&self.device_id, locale, sender)
            .await?;
        serde_json::to_string(&snap).map_err(|err| {
            DaemonDbusError::new(
                ContractErrorCode::InternalError,
                format!("failed serializing overview: {err}"),
            )
        })
    }

    async fn read_metrics(
        &self,
        locale: &str,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> Result<String, DaemonDbusError> {
        let sender = header.sender().map(zbus::names::UniqueName::as_str);
        let metrics = self
            .supervisor
            .read_metrics(&self.device_id, locale, sender)
            .await?;
        let payload = ReadMetricsResult { metrics };
        serde_json::to_string(&payload).map_err(|err| {
            DaemonDbusError::new(
                ContractErrorCode::InternalError,
                format!("failed serializing metrics: {err}"),
            )
        })
    }

    async fn read_section(
        &self,
        section_id: &str,
        locale: &str,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> Result<String, DaemonDbusError> {
        let sender = header.sender().map(zbus::names::UniqueName::as_str);
        let section = self
            .supervisor
            .read_section(&self.device_id, section_id, locale, sender)
            .await?;
        serde_json::to_string(&section).map_err(|err| {
            DaemonDbusError::new(
                ContractErrorCode::InternalError,
                format!("failed serializing section: {err}"),
            )
        })
    }

    async fn set_control(
        &self,
        control_id: &str,
        value_json: &str,
        confirmed: bool,
        locale: &str,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> Result<String, DaemonDbusError> {
        let value: ControlValue = serde_json::from_str(value_json).map_err(|err| {
            DaemonDbusError::from(ContractError::invalid_args(format!(
                "invalid value_json: {err}"
            )))
        })?;
        let confirmation = if confirmed {
            Confirmation::Confirmed
        } else {
            Confirmation::Unconfirmed
        };
        let sender = header.sender().map(zbus::names::UniqueName::as_str);
        let updated = self
            .supervisor
            .set_control(
                &self.device_id,
                control_id,
                value,
                confirmation,
                locale,
                sender,
            )
            .await?;
        serde_json::to_string(&updated).map_err(|err| {
            DaemonDbusError::new(
                ContractErrorCode::InternalError,
                format!("failed serializing set_control result: {err}"),
            )
        })
    }

    async fn invoke_action(
        &self,
        action_id: &str,
        args_json: &str,
        confirmed: bool,
        locale: &str,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> Result<String, DaemonDbusError> {
        let args: ActionInput = if args_json.trim().is_empty() {
            ActionInput::default()
        } else {
            serde_json::from_str(args_json).map_err(|err| {
                DaemonDbusError::from(ContractError::invalid_args(format!(
                    "invalid args_json: {err}"
                )))
            })?
        };
        let confirmation = if confirmed {
            Confirmation::Confirmed
        } else {
            Confirmation::Unconfirmed
        };
        let sender = header.sender().map(zbus::names::UniqueName::as_str);
        let updated = self
            .supervisor
            .invoke_action(
                &self.device_id,
                action_id,
                args,
                confirmation,
                locale,
                sender,
            )
            .await?;
        serde_json::to_string(&updated).map_err(|err| {
            DaemonDbusError::new(
                ContractErrorCode::InternalError,
                format!("failed serializing invoke_action result: {err}"),
            )
        })
    }

    async fn close_session(
        &self,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> Result<(), DaemonDbusError> {
        let sender = header.sender().map(zbus::names::UniqueName::as_str);
        self.supervisor.close_session(&self.device_id, sender).await;
        Ok(())
    }

    #[zbus(signal)]
    async fn overview_changed(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn section_changed(emitter: &SignalEmitter<'_>, section_id: &str) -> zbus::Result<()>;
}

/// Register root `ObjectManager` and `Manager1` on `conn`.
///
/// # Errors
///
/// Returns [`zbus::Error`] if interface registration fails.
pub async fn register_root_interfaces(
    conn: &Connection,
    supervisor: Arc<Supervisor>,
) -> zbus::Result<()> {
    let server = conn.object_server();
    server.at(DBUS_ROOT_PATH, ObjectManager).await?;
    server
        .at(DBUS_ROOT_PATH, Manager1::new(Arc::clone(&supervisor)))
        .await?;
    server
        .at(DBUS_ROOT_PATH, Recommendations1 { supervisor })
        .await?;
    Ok(())
}

/// Keeps `Device1` objects on `conn`'s [`zbus::ObjectServer`] synchronized with [`SupervisorDelta`].
pub struct DbusSynchronizer {
    conn: Connection,
    supervisor: Arc<Supervisor>,
    exported: BTreeMap<String, OwnedObjectPath>,
}

impl DbusSynchronizer {
    /// Create a synchronizer bound to `conn` and `supervisor`.
    #[must_use]
    pub fn new(conn: Connection, supervisor: Arc<Supervisor>) -> Self {
        Self {
            conn,
            supervisor,
            exported: BTreeMap::new(),
        }
    }

    /// Reconcile exported `Device1` objects with the current device roster.
    pub async fn sync_devices(&mut self) {
        let devices = self.supervisor.list_devices().await;
        let target_ids: BTreeSet<String> =
            devices.iter().map(|d| d.descriptor.id.clone()).collect();

        let to_remove: Vec<String> = self
            .exported
            .keys()
            .filter(|id| !target_ids.contains(*id))
            .cloned()
            .collect();

        let server = self.conn.object_server();
        let mut topology_changed = false;

        for id in to_remove {
            if let Some(path) = self.exported.remove(&id) {
                if let Err(err) = server.remove::<Device1, _>(&path).await {
                    eprintln!("open-audioctld: failed removing Device1 {path}: {err}");
                }
                topology_changed = true;
            }
        }

        for dev in &devices {
            let dev_id = &dev.descriptor.id;
            if let Some(path) = self.exported.get(dev_id) {
                // Emit property invalidations for existing device in case connected/writable/revision changed.
                if let Ok(iface_ref) = server.interface::<_, Device1>(path).await {
                    let emitter = iface_ref.signal_emitter();
                    let _ = iface_ref.get().await.connected_changed(emitter).await;
                    let _ = iface_ref.get().await.writable_changed(emitter).await;
                    let _ = iface_ref.get().await.revision_changed(emitter).await;
                }
            } else {
                let path = device_object_path(dev_id);
                let iface = Device1::new(dev_id.clone(), Arc::clone(&self.supervisor));
                match server.at(&path, iface).await {
                    Ok(_) => {
                        self.exported.insert(dev_id.clone(), path);
                        topology_changed = true;
                    }
                    Err(err) => {
                        eprintln!("open-audioctld: failed exporting Device1 {path}: {err}");
                    }
                }
            }
        }

        if topology_changed
            && let Ok(mgr_ref) = server.interface::<_, Manager1>(DBUS_ROOT_PATH).await
        {
            let emitter = mgr_ref.signal_emitter();
            let _ = mgr_ref.get().await.device_paths_changed(emitter).await;
        }
    }

    /// Apply one [`SupervisorDelta`] to D-Bus objects, signals, and properties.
    pub async fn apply_delta(&mut self, delta: SupervisorDelta) {
        let server = self.conn.object_server();
        match delta {
            SupervisorDelta::RecommendationsChanged => {
                if let Ok(iface) = server
                    .interface::<_, Recommendations1>(DBUS_ROOT_PATH)
                    .await
                    && let Err(err) =
                        Recommendations1::recommendations_changed(iface.signal_emitter()).await
                {
                    eprintln!("open-audioctld: failed emitting RecommendationsChanged: {err}");
                }
            }
            SupervisorDelta::DriversReloaded(driver_ids) => {
                if let Ok(mgr_ref) = server.interface::<_, Manager1>(DBUS_ROOT_PATH).await {
                    let emitter = mgr_ref.signal_emitter();
                    let _ = mgr_ref.get().await.installed_drivers_changed(emitter).await;
                    let _ = Manager1::drivers_reloaded(emitter, driver_ids).await;
                }
            }
            SupervisorDelta::DevicesChanged(ack) => {
                self.sync_devices().await;
                if let Some(tx) = ack
                    && tx.send(()).is_err()
                {
                    eprintln!("open-audioctld: refresh caller dropped before D-Bus sync ack");
                }
            }
            SupervisorDelta::OverviewChanged { device_id, .. } => {
                if let Some(path) = self.exported.get(&device_id)
                    && let Ok(iface_ref) = server.interface::<_, Device1>(path).await
                {
                    let emitter = iface_ref.signal_emitter();
                    let _ = iface_ref.get().await.revision_changed(emitter).await;
                    let _ = Device1::overview_changed(emitter).await;
                }
            }
            SupervisorDelta::SectionChanged {
                device_id,
                section_id,
                ..
            } => {
                if let Some(path) = self.exported.get(&device_id)
                    && let Ok(iface_ref) = server.interface::<_, Device1>(path).await
                {
                    let emitter = iface_ref.signal_emitter();
                    let _ = iface_ref.get().await.revision_changed(emitter).await;
                    let _ = Device1::section_changed(emitter, &section_id).await;
                }
            }
            SupervisorDelta::RefreshRequested => {}
        }
    }
}

/// Spawn a session-bus `NameOwnerChanged` watcher forwarding vanished unique client names.
#[must_use]
pub fn spawn_client_disconnect_watcher(
    conn: Connection,
    tx_vanished: mpsc::Sender<String>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let Ok(dbus_proxy) = zbus::fdo::DBusProxy::new(&conn).await else {
            return;
        };
        let Ok(rule) = MatchRule::builder()
            .msg_type(zbus::message::Type::Signal)
            .sender("org.freedesktop.DBus")
            .and_then(|b| b.interface("org.freedesktop.DBus"))
            .and_then(|b| b.member("NameOwnerChanged"))
            .map(zbus::match_rule::Builder::build)
        else {
            return;
        };
        if let Err(err) = dbus_proxy.add_match_rule(rule).await {
            eprintln!("open-audioctld: failed watching NameOwnerChanged: {err}");
            return;
        }
        let mut stream = zbus::MessageStream::from(&conn);
        while let Some(Ok(msg)) = stream.next().await {
            let hdr = msg.header();
            if hdr.member().is_some_and(|m| m == "NameOwnerChanged")
                && let Ok((name, old_owner, new_owner)) =
                    msg.body().deserialize::<(String, String, String)>()
                && name.starts_with(':')
                && !old_owner.is_empty()
                && new_owner.is_empty()
                && tx_vanished.send(name).await.is_err()
            {
                break;
            }
        }
    })
}
