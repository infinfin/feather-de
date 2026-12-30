use std::collections::HashMap;
use std::sync::{Arc, Mutex, RwLock};
use zbus::message::Header;
use zbus::{fdo, ObjectServer, object_server::SignalEmitter};
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};

type Options = HashMap<String, OwnedValue>;
type Reply = (u32, Options);

fn get<T: TryFrom<OwnedValue>>(o: &Options, key: &str) -> Option<T> {
    T::try_from(o.get(key)?.try_clone().ok()?).ok()
}

pub fn value(v: impl Into<Value<'static>>) -> OwnedValue {
    v.into().try_into().expect("owned portal value")
}

pub struct SettingsPortal {
    pub font_name: Arc<RwLock<String>>,
    /// 0 = No preference, 1 = Prefer dark, 2 = Prefer light (XDG Settings spec)
    pub color_scheme: Arc<RwLock<u32>>,
}

fn matches_namespace(namespaces: &[String], target: &str) -> bool {
    namespaces.is_empty()
        || namespaces.iter().any(|ns| {
            ns.is_empty()
                || ns == target
                || (ns.ends_with('*') && target.starts_with(ns.trim_end_matches('*')))
        })
}

fn gnome_color_scheme_str(scheme: u32) -> &'static str {
    match scheme {
        1 => "prefer-dark",
        2 => "prefer-light",
        _ => "default",
    }
}

#[zbus::interface(name = "org.freedesktop.impl.portal.Settings")]
impl SettingsPortal {
    #[zbus(property, name = "version")]
    fn settings_version(&self) -> u32 {
        2
    }

    /*
    todo file-watcher snippet
    org.gnome.desktop.interface	cursor-theme / cursor-size
    org.gnome.desktop.interface	text-scaling-factor
    org.gnome.desktop.interface	color-scheme
    org.freedesktop.appearance	color-scheme
     */
    /*
    async fn read_all(
        &self,
        namespaces: Vec<String>,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] conn: &zbus::Connection,
    ) -> fdo::Result<HashMap<String, HashMap<String, OwnedValue>>> {
        crate::dbus_auth::verify_xdg_portal_frontend(conn, &header).await?;

        let mut out = HashMap::new();
        let target_ns = "org.gnome.desktop.interface";

        // Match empty slice, wildcard, or exact namespace
        let matches = namespaces.is_empty()
            || namespaces.iter().any(|ns| {
            ns.is_empty()
                || ns == target_ns
                || (ns.ends_with('*') && target_ns.starts_with(ns.trim_end_matches('*')))
        });

        if matches {
            let font = self.font_name.read().unwrap().clone();
            let mut keys = HashMap::new();
            // or OwnedValue::from(Str::from(font))
            keys.insert("font-name".to_string(), value(font));
            out.insert(target_ns.to_string(), keys);
        }

        Ok(out)
    }

    async fn read(&self, namespace: String, key: String) -> fdo::Result<OwnedValue> {
        self.read_one(namespace, key).await
    }

    async fn read_one(&self, namespace: String, key: String) -> fdo::Result<OwnedValue> {
        if namespace == "org.gnome.desktop.interface" && key == "font-name" {
            let font = self.font_name.read().unwrap().clone();
            return Ok(value(font));
        }
        Err(fdo::Error::Failed("Requested setting not found".into()))
    }
     */

    /// Deprecated in the portal spec but still called by older clients.
    async fn read(&self, namespace: String, key: String,
                  #[zbus(header)] header: Header<'_>,
                  #[zbus(connection)] conn: &zbus::Connection,
    ) -> fdo::Result<OwnedValue> {
        self.read_one(namespace, key, header, conn).await
    }

    async fn read_one(
        &self,
        namespace: String,
        key: String,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] conn: &zbus::Connection,
    ) -> fdo::Result<OwnedValue> {
        crate::dbus_auth::verify_xdg_portal_frontend(conn, &header).await?;

        match (namespace.as_str(), key.as_str()) {
            ("org.gnome.desktop.interface", "font-name") => {
                let font = self.font_name.read().unwrap().clone();
                Ok(value(font))
            }
            ("org.gnome.desktop.interface", "color-scheme") => {
                let scheme = *self.color_scheme.read().unwrap();
                Ok(value(gnome_color_scheme_str(scheme)))
            }
            ("org.freedesktop.appearance", "color-scheme") => {
                let scheme = *self.color_scheme.read().unwrap();
                Ok(value(scheme))
            }
            _ => Err(fdo::Error::Failed("Requested setting not found".into())),
        }
    }

    async fn read_all(
        &self,
        namespaces: Vec<String>,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] conn: &zbus::Connection,
    ) -> fdo::Result<HashMap<String, HashMap<String, OwnedValue>>> {
        crate::dbus_auth::verify_xdg_portal_frontend(conn, &header).await?;

        let mut out = HashMap::new();
        let scheme = *self.color_scheme.read().unwrap();

        let gnome_ns = "org.gnome.desktop.interface";
        if matches_namespace(&namespaces, gnome_ns) {
            let font = self.font_name.read().unwrap().clone();
            let mut keys = HashMap::new();
            keys.insert("font-name".to_string(), value(font));
            keys.insert(
                "color-scheme".to_string(),
                value(gnome_color_scheme_str(scheme)),
            );
            out.insert(gnome_ns.to_string(), keys);
        }

        let xdg_ns = "org.freedesktop.appearance";
        if matches_namespace(&namespaces, xdg_ns) {
            let mut keys = HashMap::new();
            keys.insert("color-scheme".to_string(), value(scheme));
            out.insert(xdg_ns.to_string(), keys);
        }

        Ok(out)
    }

    #[zbus(signal)]
    async fn setting_changed(
        emitter: &SignalEmitter<'_>,
        namespace: &str,
        key: &str,
        value: Value<'_>,
    ) -> zbus::Result<()>;

    async fn notify_setting(
        &self,
        namespace: String,
        key: String,
        val: OwnedValue,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] conn: &zbus::Connection,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> fdo::Result<()> {
        if let Some(sender) = header.sender() {
            let dbus = zbus::fdo::DBusProxy::new(conn).await?;
            let uid = dbus.get_connection_unix_user(sender.clone().into()).await?;
            if uid != unsafe { libc::geteuid() } {
                return Err(fdo::Error::AccessDenied("same user only".into()));
            }
        }

        match (namespace.as_str(), key.as_str()) {
            ("org.gnome.desktop.interface", "font-name") => {
                if let Ok(font) = String::try_from(&*val) {
                    *self.font_name.write().unwrap() = font;
                }
            }
            ("org.freedesktop.appearance", "color-scheme") => {
                if let Ok(scheme) = u32::try_from(&*val) {
                    *self.color_scheme.write().unwrap() = scheme;
                    let _ = Self::setting_changed(
                        &emitter,
                        "org.gnome.desktop.interface",
                        "color-scheme",
                        Value::from(gnome_color_scheme_str(scheme)),
                    )
                        .await;
                }
            }
            _ => return Ok(()),
        }

        let _ = Self::setting_changed(&emitter, &namespace, &key, Value::from(val)).await;
        Ok(())
    }
}

/*
To stop feather-de from sleeping while Zen Browser plays media, implement org.freedesktop.impl.portal.Inhibit so it takes a systemd-logind inhibitor lock (sleep / idle) and holds that file descriptor until org.freedesktop.impl.portal.Request::Close is called.
 */

// Using a dedicated InhibitRequest holds the zvariant::OwnedFd returned by logind (org.freedesktop.login1.Manager.Inhibit),
// automatically releasing the lock if the request closes or the portal process exits:
struct InhibitRequest {
    sender: String,
    _lock_fd: Mutex<Option<zbus::zvariant::OwnedFd>>,
}

#[zbus::interface(name = "org.freedesktop.impl.portal.Request")]
impl InhibitRequest {
    async fn close(
        &self,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] conn: &zbus::Connection,
        #[zbus(object_server)] server: &ObjectServer,
        #[zbus(signal_emitter)] emitter: zbus::object_server::SignalEmitter<'_>,
    ) -> zbus::fdo::Result<()> {
        let sender = crate::dbus_auth::verify_xdg_portal_frontend(conn, &header).await?;
        if sender != self.sender {
            return Err(zbus::fdo::Error::AccessDenied("request owner only".into()));
        }
        // Dropping the OwnedFd immediately releases the systemd-logind inhibitor lock
        let _ = self._lock_fd.lock().unwrap().take();
        let _ = server.remove::<Self, _>(emitter.path()).await;
        Ok(())
    }
}

#[derive(Default)]
pub struct InhibitPortal;

/*
Note: org.freedesktop.impl.portal.Inhibit also specifies CreateMonitor / QueryEndResponse for session logout monitoring,
which browsers do not use for media playback, though you can add stub methods later if needed.
Because this approach delegates the lock to systemd-logind ("block" mode for "sleep" and "idle"),
make sure feather-de's idle timer in power.rs checks org.freedesktop.login1.Manager's BlockInhibited property
(e.g., skipping auto-sleep if BlockInhibited contains "sleep" or "idle") before triggering suspend.

• Version 1: Basic Inhibit method (flags 1=Logout, 2=User Switch, 4=Suspend, 8=Idle).
• Version 2: Added CreateMonitor and QueryEndResponse (used by session managers/apps to listen for logout/shutdown events via the StateChanged signal).
• Version 3: Added the "session-state" key to the StateChanged signal payload (distinguishing Running, Query End, and Ending).
 */
#[zbus::interface(name = "org.freedesktop.impl.portal.Inhibit")]
impl InhibitPortal {
    #[zbus(property, name = "version")]
    fn version(&self) -> u32 {
        3
    }

    #[allow(clippy::too_many_arguments)]
    async fn inhibit(
        &self,
        handle: OwnedObjectPath,
        app_id: String,
        window: String,
        flags: u32,
        options: Options,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] conn: &zbus::Connection,
        #[zbus(object_server)] server: &ObjectServer,
    ) -> zbus::fdo::Result<()> {
        let sender = crate::dbus_auth::verify_xdg_portal_frontend(conn, &header).await?;
        let _ = window;
        if !handle
            .as_str()
            .starts_with("/org/freedesktop/portal/desktop/request/")
        {
            return Err(zbus::fdo::Error::InvalidArgs("invalid request handle".into()));
        }

        // Portal flags: 1 = Logout, 2 = User Switch, 4 = Suspend, 8 = Idle
        let mut what = Vec::new();
        if (flags & 4) != 0 {
            what.push("sleep");
        }
        if (flags & 8) != 0 {
            what.push("idle");
        }
        // Fallback if an app passes an unexpected flag mask
        if what.is_empty() {
            what.push("idle");
        }

        let who = if app_id.is_empty() {
            "feather-portal"
        } else {
            app_id.as_str()
        };
        let reason = get::<String>(&options, "reason")
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "Application requested inhibit".to_string());

        let sys_conn = zbus::Connection::system()
            .await
            .map_err(|e| zbus::fdo::Error::Failed(format!("system bus unavailable: {e}")))?;

        let reply = sys_conn
            .call_method(
                Some("org.freedesktop.login1"),
                "/org/freedesktop/login1",
                Some("org.freedesktop.login1.Manager"),
                "Inhibit",
                &(what.join(":"), who, reason.as_str(), "block"),
            )
            .await
            .map_err(|e| zbus::fdo::Error::Failed(format!("logind Inhibit failed: {e}")))?;

        let lock_fd: zbus::zvariant::OwnedFd = reply
            .body()
            .deserialize()
            .map_err(|e| zbus::fdo::Error::Failed(format!("invalid logind fd: {e}")))?;

        let req = InhibitRequest {
            sender,
            _lock_fd: Mutex::new(Some(lock_fd)),
        };

        server
            .at(handle, req)
            .await
            .map_err(|e| zbus::fdo::Error::Failed(format!("failed to export request: {e}")))?;

        Ok(())
    }
}

pub fn notify_setting_async(namespace: &'static str, key: &'static str, val: OwnedValue) {
    let _ = std::thread::Builder::new()
        .name("feather-portal-notify".into())
        .stack_size(256 * 1024)
        .spawn(move || {
            let _ = futures_lite::future::block_on(async move {
                let conn = zbus::Connection::session().await?;
                conn.call_method(
                    Some(crate::file_portal::NAME),
                    crate::file_portal::OBJECT,
                    Some("org.freedesktop.impl.portal.Settings"),
                    "NotifySetting",
                    &(namespace, key, val),
                )
                    .await
            });
        });
}
