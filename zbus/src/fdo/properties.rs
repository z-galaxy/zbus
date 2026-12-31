//! D-Bus standard interfaces.
//!
//! The D-Bus specification defines the message bus messages and some standard interfaces that may
//! be useful across various D-Bus applications. This module provides their proxy.

use std::{borrow::Cow, collections::HashMap};
use zbus_names::InterfaceName;
use zvariant::{OwnedValue, Value};

use super::{Error, Result};
use crate::{Connection, ObjectServer, interface, message::Header, object_server::SignalEmitter};

/// Service-side implementation for the `org.freedesktop.DBus.Properties` interface.
/// This interface is implemented automatically for any object registered to the
/// [ObjectServer].
pub struct Properties;

#[interface(
    name = "org.freedesktop.DBus.Properties",
    introspection_docs = false,
    proxy(visibility = "pub")
)]
impl Properties {
    /// Get a property value.
    async fn get(
        &self,
        interface_name: InterfaceName<'_>,
        property_name: &str,
        #[zbus(connection)] conn: &Connection,
        #[zbus(object_server)] server: &ObjectServer,
        #[zbus(header)] header: Header<'_>,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> Result<OwnedValue> {
        let path = header.path().ok_or(crate::Error::MissingField)?;
        for _ in 0..MAX_READS {
            let iface = server.interface_at(path, &interface_name)?;
            let instance = iface.instance.read().await;
            let value = instance
                .get(property_name, server, conn, Some(&header), &emitter)
                .await;
            // While this waited for the interface, another one can have taken its place. The value
            // is then out of date.
            if server.interface_at(path, &interface_name)? == iface {
                return value.unwrap_or_else(|| {
                    Err(Error::UnknownProperty(format!(
                        "Unknown property '{property_name}'"
                    )))
                });
            }
        }

        Err(replaced_too_often(&interface_name))
    }

    /// Set a property value.
    #[allow(clippy::too_many_arguments)]
    async fn set(
        &self,
        interface_name: InterfaceName<'_>,
        property_name: &str,
        value: Value<'_>,
        #[zbus(object_server)] server: &ObjectServer,
        #[zbus(connection)] connection: &Connection,
        #[zbus(header)] header: Header<'_>,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> Result<()> {
        let path = header.path().ok_or(crate::Error::MissingField)?;
        let iface = server.interface_at(path, &interface_name)?;
        // The interface can be unregistered or replaced before it has set the property. It still
        // handles the call then, like any method call that waits for its interface. But clients no
        // longer care for the new value. So the emitter then sends no signal about it.
        let emitter = emitter.only_for(&interface_name, &iface);

        match iface.instance.read().await.set(
            property_name,
            &value,
            server,
            connection,
            Some(&header),
            &emitter,
        ) {
            zbus::object_server::DispatchResult2::RequiresMut => {}
            zbus::object_server::DispatchResult2::NotFound => {
                return Err(Error::UnknownProperty(format!(
                    "Unknown property '{property_name}'"
                )));
            }
            zbus::object_server::DispatchResult2::Async(f) => {
                return f.await;
            }
        }
        let res = iface
            .instance
            .write()
            .await
            .set_mut(
                property_name,
                &value,
                server,
                connection,
                Some(&header),
                &emitter,
            )
            .await;
        res.unwrap_or_else(|| {
            Err(Error::UnknownProperty(format!(
                "Unknown property '{property_name}'"
            )))
        })
    }

    /// Get all properties.
    async fn get_all(
        &self,
        interface_name: InterfaceName<'_>,
        #[zbus(object_server)] server: &ObjectServer,
        #[zbus(connection)] connection: &Connection,
        #[zbus(header)] header: Header<'_>,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> Result<HashMap<String, OwnedValue>> {
        let path = header.path().ok_or(crate::Error::MissingField)?;
        for _ in 0..MAX_READS {
            let iface = server.interface_at(path, &interface_name)?;
            let instance = iface.instance.read().await;
            let values = instance
                .get_all(server, connection, Some(&header), &emitter)
                .await;
            // As in `get`, the values can be out of date.
            if server.interface_at(path, &interface_name)? == iface {
                return values;
            }
        }

        Err(replaced_too_often(&interface_name))
    }

    /// Emit the `org.freedesktop.DBus.Properties.PropertiesChanged` signal.
    #[zbus(signal)]
    #[rustfmt::skip]
    pub async fn properties_changed(
        emitter: &SignalEmitter<'_>,
        interface_name: InterfaceName<'_>,
        changed_properties: HashMap<&str, Value<'_>>,
        invalidated_properties: Cow<'_, [&str]>,
    ) -> zbus::Result<()>;
}

/// How often a call reads properties before it fails, if another interface takes the place of the
/// one that it read them from each time. A getter that replaces its own interface could otherwise
/// keep the call going forever.
const MAX_READS: usize = 10;

/// The error of a call if the interface `name` was replaced during each of its [`MAX_READS`].
fn replaced_too_often(name: &InterfaceName<'_>) -> Error {
    Error::Failed(format!("Interface '{name}' was replaced too often"))
}
