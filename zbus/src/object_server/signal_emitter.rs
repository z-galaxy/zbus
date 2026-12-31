use zbus_names::{BusName, InterfaceName, MemberName};

use super::{ArcInterface, Interface, Records};
use crate::{
    Connection, Error, Result, connection::acquire_serial_num_semaphore, fdo, message::Message,
    zvariant::ObjectPath,
};

/// A signal emitter.
///
/// For signal emission using the high-level API, you'll need instances of this type.
///
/// See [`crate::object_server::InterfaceRef::signal_emitter`] and [`crate::interface`]
/// documentation for details and examples of this type in use.
#[derive(Debug)]
pub struct SignalEmitter<'s> {
    conn: Connection,
    path: ObjectPath<'s>,
    destination: Option<BusName<'s>>,
    /// If set, `PropertiesChanged` signals are only sent while this interface serves the path
    /// under this name.
    ///
    /// Clones don't have this.
    only_for: Option<(&'s InterfaceName<'s>, &'s ArcInterface)>,
}

impl<'s> SignalEmitter<'s> {
    /// Create a new signal context for the given connection and object path.
    pub fn new<P>(conn: &Connection, path: P) -> Result<Self>
    where
        P: TryInto<ObjectPath<'s>>,
        P::Error: Into<Error>,
    {
        path.try_into()
            .map(|p| Self::from_parts(conn.clone(), p))
            .map_err(Into::into)
    }

    /// Create a new signal context for the given connection and object path.
    pub fn from_parts(conn: Connection, path: ObjectPath<'s>) -> Self {
        Self {
            conn,
            path,
            destination: None,
            only_for: None,
        }
    }

    /// Emit a signal on the given interface with the given signal name and body.
    pub async fn emit<'i, 'm, I, M, B>(&self, interface: I, signal_name: M, body: &B) -> Result<()>
    where
        I: TryInto<InterfaceName<'i>>,
        I::Error: Into<Error>,
        M: TryInto<MemberName<'m>>,
        M::Error: Into<Error>,
        B: serde::ser::Serialize + zvariant::DynamicType,
    {
        let interface = interface.try_into().map_err(Into::into)?;
        let signal_name = signal_name.try_into().map_err(Into::into)?;
        let is_properties_changed =
            interface == fdo::Properties::name() && signal_name == "PropertiesChanged";
        let server = self
            .conn
            .existing_object_server()
            .filter(|_| is_properties_changed);
        // This comes before anything that the signal waits for. A message that is started meanwhile
        // can read newer values than the signal has.
        let records = server.map(|server| server.records.current());
        let _turn = match server {
            Some(server) => Some(server.turn().await),
            None => None,
        };
        if let (Some(server), Some((name, iface))) = (server, self.only_for) {
            let is_there = server.root().interface_at(&self.path, name).as_ref() == Some(iface);
            if !is_there {
                return Ok(());
            }
        }

        // Whoever has a turn can wait for the permit. So this waits for the turn first.
        let _permit = acquire_serial_num_semaphore().await;
        let mut builder = Message::signal(&self.path, interface, signal_name)?;
        if let Some(sender) = self.conn.unique_name() {
            builder = builder.sender(sender)?;
        }
        if let Some(destination) = &self.destination {
            builder = builder.destination(destination)?;
        }
        let signal = builder.build(body)?;

        // No client gets a signal that is cancelled before its turn. So it's only recorded now.
        if let Some(records) = &records {
            Records::properties_changed(records, &signal, false);
        }
        self.conn.send(&signal).await?;
        if let Some(records) = &records {
            Records::properties_changed(records, &signal, true);
        }

        Ok(())
    }

    /// Set the destination for the signal emission.
    ///
    /// Signals are typically broadcasted and thus don't have a destination. However, there are
    /// cases where you need to unicast signals to specific peers. This method allows you to set the
    /// destination for the signals emitted with this context.
    pub fn set_destination(mut self, destination: BusName<'s>) -> Self {
        self.destination = Some(destination);

        self
    }

    /// Get a reference to the associated connection.
    pub fn connection(&self) -> &Connection {
        &self.conn
    }

    /// Get a reference to the associated object path.
    pub fn path(&self) -> &ObjectPath<'s> {
        &self.path
    }

    /// Get a reference to the associated destination (if any).
    pub fn destination(&self) -> Option<&BusName<'s>> {
        self.destination.as_ref()
    }

    /// Create an owned clone of `self`.
    pub fn to_owned(&self) -> SignalEmitter<'static> {
        SignalEmitter {
            conn: self.conn.clone(),
            path: self.path.to_owned(),
            destination: self.destination.as_ref().map(|d| d.to_owned()),
            only_for: None,
        }
    }

    /// Convert into an owned clone of `self`.
    pub fn into_owned(self) -> SignalEmitter<'static> {
        SignalEmitter {
            conn: self.conn,
            path: self.path.into_owned(),
            destination: self.destination.map(|d| d.into_owned()),
            only_for: None,
        }
    }

    /// The same emitter, but one that only sends `PropertiesChanged` signals while `iface` serves
    /// the path as `name`.
    pub(crate) fn only_for(&'s self, name: &'s InterfaceName<'s>, iface: &'s ArcInterface) -> Self {
        Self {
            only_for: Some((name, iface)),
            ..self.clone()
        }
    }
}

impl Clone for SignalEmitter<'_> {
    fn clone(&self) -> Self {
        Self {
            conn: self.conn.clone(),
            path: self.path.clone(),
            destination: self.destination.clone(),
            only_for: None,
        }
    }
}
