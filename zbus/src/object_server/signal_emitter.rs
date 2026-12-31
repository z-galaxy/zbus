use super::ArcInterface;
use crate::{
    Connection, Error, Message, ObjectPath, Result,
    connection::is_properties_changed,
    names::{BusName, InterfaceName, MemberName},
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
        B: serde::ser::Serialize + crate::DynamicType,
    {
        let interface = interface.try_into().map_err(Into::into)?;
        let signal_name = signal_name.try_into().map_err(Into::into)?;
        let is_properties_changed = is_properties_changed(&interface, &signal_name);
        let signal = self
            .conn
            .signal_builder(
                self.destination.clone(),
                self.path.clone(),
                interface,
                signal_name,
            )
            .build(body)?;

        self.send(&signal, is_properties_changed).await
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

    /// Send `signal`.
    ///
    /// Kept non-generic so that it is compiled once.
    async fn send(&self, signal: &Message, is_properties_changed: bool) -> Result<()> {
        match self.only_for {
            Some((name, iface)) if is_properties_changed => {
                let only_for = Some((&self.path, name, iface));

                self.conn
                    .object_server()
                    .send_properties_changed(&self.conn, signal, only_for)
                    .await
            }
            _ => self.conn.send_signal(signal, is_properties_changed).await,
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
