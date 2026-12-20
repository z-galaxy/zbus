//! D-Bus address handling.
//!
//! Server addresses consist of a transport name followed by a colon, and then an optional,
//! comma-separated list of keys and values in the form key=value. Several addresses are
//! separated by semicolons ([`AddressList`]): as the D-Bus specification puts it, "a client
//! tries each address in order until one succeeds".
//!
//! See also:
//!
//! * [Server addresses] in the D-Bus specification.
//!
//! [Server addresses]: https://dbus.freedesktop.org/doc/dbus-specification.html#addresses

pub mod transport;

#[cfg(feature = "comms")]
use crate::runtime::Runtime;
use crate::{Error, Guid, OwnedGuid, Result};
use std::{collections::HashMap, env, str::FromStr};

use std::fmt::{Display, Formatter};

#[cfg(feature = "comms")]
use self::transport::Stream;
pub use self::transport::Transport;

/// A bus address.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Address {
    guid: Option<OwnedGuid>,
    transport: Transport,
}

impl Address {
    /// Create a new `Address` from a `Transport`.
    pub fn new(transport: Transport) -> Self {
        Self {
            transport,
            guid: None,
        }
    }

    /// Set the GUID for this address.
    pub fn set_guid<G>(mut self, guid: G) -> Result<Self>
    where
        G: TryInto<OwnedGuid>,
        G::Error: Into<crate::Error>,
    {
        self.guid = Some(guid.try_into().map_err(Into::into)?);

        Ok(self)
    }

    /// The transport details for this address.
    pub fn transport(&self) -> &Transport {
        &self.transport
    }

    #[cfg(feature = "comms")]
    pub(crate) async fn connect(&self, runtime: &Runtime) -> Result<Stream> {
        self.transport.connect(self, runtime).await
    }

    /// Get the address for the session socket respecting the `DBUS_SESSION_BUS_ADDRESS` environment
    /// variable. If we don't recognize the value (or it's not set) we fall back to
    /// `$XDG_RUNTIME_DIR/bus`.
    ///
    /// A value holding more than one address, separated by semicolons, is an error here: it
    /// is a list, so use [`session_list`](Self::session_list) for it.
    ///
    /// WASI has no unix-domain sockets, so there is nothing to fall back to there, and an unset
    /// variable is an error.
    pub fn session() -> Result<Self> {
        match env::var("DBUS_SESSION_BUS_ADDRESS") {
            Ok(val) => Self::from_str(&val),
            _ => {
                #[cfg(windows)]
                {
                    Self::from_str("autolaunch:")
                }

                #[cfg(all(unix, not(target_os = "macos")))]
                {
                    Ok(default_session_address(env::var("XDG_RUNTIME_DIR").ok()))
                }

                #[cfg(target_os = "macos")]
                {
                    Self::from_str("launchd:env=DBUS_LAUNCHD_SESSION_BUS_SOCKET")
                }

                #[cfg(target_os = "wasi")]
                {
                    Err(no_default_address("DBUS_SESSION_BUS_ADDRESS"))
                }
            }
        }
    }

    /// Get the addresses for the session socket respecting the `DBUS_SESSION_BUS_ADDRESS`
    /// environment variable, in the order to try them. If we don't recognize the value (or
    /// it's not set) we fall back to `$XDG_RUNTIME_DIR/bus`.
    ///
    /// WASI has no unix-domain sockets, so there is nothing to fall back to there, and an
    /// unset variable is an error.
    pub fn session_list() -> Result<AddressList> {
        match env::var("DBUS_SESSION_BUS_ADDRESS") {
            Ok(val) => AddressList::from_str(&val),
            _ => {
                #[cfg(windows)]
                {
                    Ok(AddressList::from(Self::from_str("autolaunch:")?))
                }

                #[cfg(all(unix, not(target_os = "macos")))]
                {
                    Ok(AddressList::from(default_session_address(
                        env::var("XDG_RUNTIME_DIR").ok(),
                    )))
                }

                #[cfg(target_os = "macos")]
                {
                    Ok(AddressList::from(Self::from_str(
                        "launchd:env=DBUS_LAUNCHD_SESSION_BUS_SOCKET",
                    )?))
                }

                #[cfg(target_os = "wasi")]
                {
                    Err(no_default_address("DBUS_SESSION_BUS_ADDRESS"))
                }
            }
        }
    }

    /// Get the address for the system bus respecting the `DBUS_SYSTEM_BUS_ADDRESS` environment
    /// variable. If we don't recognize the value (or it's not set) we fall back to
    /// `/var/run/dbus/system_bus_socket`.
    ///
    /// A value holding more than one address, separated by semicolons, is an error here: it
    /// is a list, so use [`system_list`](Self::system_list) for it.
    ///
    /// WASI has no unix-domain sockets, so there is nothing to fall back to there, and an unset
    /// variable is an error.
    pub fn system() -> Result<Self> {
        match env::var("DBUS_SYSTEM_BUS_ADDRESS") {
            Ok(val) => Self::from_str(&val),
            _ => {
                #[cfg(all(unix, not(target_os = "macos")))]
                return Self::from_str("unix:path=/var/run/dbus/system_bus_socket");

                #[cfg(windows)]
                return Self::from_str("autolaunch:");

                #[cfg(target_os = "macos")]
                return Self::from_str("launchd:env=DBUS_LAUNCHD_SESSION_BUS_SOCKET");

                #[cfg(target_os = "wasi")]
                return Err(no_default_address("DBUS_SYSTEM_BUS_ADDRESS"));
            }
        }
    }

    /// Get the addresses for the system bus respecting the `DBUS_SYSTEM_BUS_ADDRESS`
    /// environment variable, in the order to try them. If we don't recognize the value (or
    /// it's not set) we fall back to `/var/run/dbus/system_bus_socket`.
    ///
    /// WASI has no unix-domain sockets, so there is nothing to fall back to there, and an
    /// unset variable is an error.
    pub fn system_list() -> Result<AddressList> {
        match env::var("DBUS_SYSTEM_BUS_ADDRESS") {
            Ok(val) => AddressList::from_str(&val),
            _ => {
                #[cfg(all(unix, not(target_os = "macos")))]
                return Ok(AddressList::from(Self::from_str(
                    "unix:path=/var/run/dbus/system_bus_socket",
                )?));

                #[cfg(windows)]
                return Ok(AddressList::from(Self::from_str("autolaunch:")?));

                #[cfg(target_os = "macos")]
                return Ok(AddressList::from(Self::from_str(
                    "launchd:env=DBUS_LAUNCHD_SESSION_BUS_SOCKET",
                )?));

                #[cfg(target_os = "wasi")]
                return Err(no_default_address("DBUS_SYSTEM_BUS_ADDRESS"));
            }
        }
    }

    /// The GUID for this address, if known.
    pub fn guid(&self) -> Option<&Guid<'_>> {
        self.guid.as_ref().map(|guid| guid.inner())
    }
}

/// Constructs the default Unix session bus address directly from `XDG_RUNTIME_DIR` (or
/// `/run/user/<euid>`) so literal `%` characters in the filesystem path are not percent-decoded.
#[cfg(all(unix, not(target_os = "macos")))]
fn default_session_address(runtime_dir: Option<String>) -> Address {
    let runtime_dir =
        runtime_dir.unwrap_or_else(|| format!("/run/user/{}", crate::process::geteuid()));
    let path = format!("{runtime_dir}/bus");

    Address::new(Transport::Unix(transport::Unix::new(
        transport::UnixSocket::File(path.into()),
    )))
}

/// The error of a bus address looked up through the unset environment variable `variable` on WASI,
/// which has no default to fall back to.
#[cfg(target_os = "wasi")]
fn no_default_address(variable: &str) -> Error {
    Error::Address(format!(
        "`{variable}` is not set, and WASI has no default bus address: it has no unix-domain \
         sockets"
    ))
}

impl Display for Address {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        self.transport.fmt(f)?;

        if let Some(guid) = &self.guid {
            write!(f, ",guid={guid}")?;
        }

        Ok(())
    }
}

/// A list of bus addresses, separated by semicolons.
///
/// The D-Bus specification allows several addresses in one string — "Multiple addresses are
/// separated by semicolons; a client tries each address in order until one succeeds" — and a
/// bus daemon run with more than one listener exports exactly that, each listener with a GUID
/// of its own. Parse such a string with [`FromStr`] and hand the list to
/// [`Builder::addresses`](crate::connection::Builder::addresses) to have the connection try
/// each entry in order; or take the entries with [`into_addresses`](Self::into_addresses)
/// and connect to them yourself.
///
/// The list is parsed exactly as the reference implementation parses it: libdbus's
/// `dbus_parse_address` reads an entry up to the next semicolon (or the end of the string)
/// and then past that semicolon, so one trailing semicolon ends the list there rather
/// than starting an empty entry, while a leading semicolon or a doubled `;;` begins an
/// entry holding no address — which libdbus refuses for want of a colon — and an empty
/// string is refused outright. This type refuses the same strings, with an error naming
/// the empty entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AddressList {
    addresses: Vec<Address>,
}

impl AddressList {
    /// The addresses of the list, in the order to try them.
    pub fn as_slice(&self) -> &[Address] {
        &self.addresses
    }

    /// The addresses of the list, in the order to try them, consuming the list.
    pub fn into_addresses(self) -> Vec<Address> {
        self.addresses
    }
}

impl From<Address> for AddressList {
    fn from(address: Address) -> Self {
        Self {
            addresses: vec![address],
        }
    }
}

impl TryFrom<Vec<Address>> for AddressList {
    type Error = Error;

    fn try_from(addresses: Vec<Address>) -> Result<Self> {
        if addresses.is_empty() {
            return Err(Error::Address(
                "Invalid address list: it holds no address. \
                See https://dbus.freedesktop.org/doc/dbus-specification.html#addresses"
                    .to_string(),
            ));
        }

        Ok(Self { addresses })
    }
}

impl FromStr for AddressList {
    type Err = Error;

    fn from_str(list: &str) -> Result<Self> {
        // Parse exactly as libdbus's `dbus_parse_address` does: each entry runs to the
        // next `;` (or the end of the string), and the parser resumes just past that
        // `;`. One trailing `;` therefore ends the list, because the resume position is
        // at the end; but a leading `;` or a doubled `;;` makes an empty entry, which
        // libdbus refuses for want of a colon and which is refused here as such. An
        // empty string is refused before the loop, as libdbus refuses it.
        if list.is_empty() {
            return Err(Error::Address(
                "Invalid address list: it holds no address. \
                See https://dbus.freedesktop.org/doc/dbus-specification.html#addresses"
                    .to_string(),
            ));
        }
        let body = list.strip_suffix(';').unwrap_or(list);
        let mut addresses = Vec::new();
        for entry in body.split(';') {
            if entry.is_empty() {
                return Err(Error::Address(
                    "Invalid address list: it holds an empty entry, from a leading or \
                    doubled `;`. \
                    See https://dbus.freedesktop.org/doc/dbus-specification.html#addresses"
                        .to_string(),
                ));
            }
            addresses.push(Address::from_str(entry)?);
        }

        Ok(Self { addresses })
    }
}

impl Display for AddressList {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        for (index, address) in self.addresses.iter().enumerate() {
            if index > 0 {
                write!(f, ";")?;
            }
            write!(f, "{address}")?;
        }

        Ok(())
    }
}

impl FromStr for Address {
    type Err = Error;

    /// Parse the transport part of a D-Bus address into a `Transport`.
    ///
    /// A string holding more than one address, separated by semicolons, is an error here:
    /// it is a list, so parse it as an [`AddressList`] instead.
    fn from_str(address: &str) -> Result<Self> {
        // `;` separates the entries of an address list and never occurs unescaped in one
        // address: a semicolon in a value is escaped as `%3b` on the wire. Refuse a
        // multi-entry string here, rather than merging the keys of every entry into one
        // address, as the second entry's `guid=` used to overwrite the first's.
        if address.contains(';') {
            return Err(Error::Address(
                "Invalid address: it holds more than one address, separated by semicolons. \
                Parse it as an `AddressList` instead. \
                See https://dbus.freedesktop.org/doc/dbus-specification.html#addresses"
                    .to_string(),
            ));
        }

        use std::str::from_utf8_unchecked;
        use winnow::{
            Parser,
            ascii::alphanumeric1,
            combinator::separated,
            token::{take_until, take_while},
        };

        // All currently defined keys are alphanumber only. Change the paser when/if this changes.
        let key = alphanumeric1::<_, ()>;
        let value = take_while(1.., |b| b != b',');
        let kv = (key, b'=', value).map(|(k, _, v)| {
            // SAFETY: We got the bytes off a `&str` so they're guaranteed to be UTF-8 only.
            unsafe { (from_utf8_unchecked(k), from_utf8_unchecked(v)) }
        });
        let options_parse = separated(0.., kv, b',');

        let transport_parse = take_until(1.., b':').map(|bytes| {
            // SAFETY: We got the bytes off a `&str` so they're guaranteed to be UTF-8 only.
            unsafe { from_utf8_unchecked(bytes) }
        });

        (transport_parse, b':', options_parse)
            .parse(address.as_bytes())
            .map_err(|_| {
                Error::Address(
                    "Invalid address. \
                    See https://dbus.freedesktop.org/doc/dbus-specification.html#addresses"
                        .to_string(),
                )
            })
            .and_then(|(transport, _, opts): (_, _, HashMap<_, _>)| {
                let guid = opts
                    .get("guid")
                    .map(|s| Guid::from_str(s).map(|guid| OwnedGuid::from(guid).to_owned()))
                    .transpose()?;
                let transport = Transport::from_options(transport, opts)?;

                Ok(Address { guid, transport })
            })
    }
}

impl TryFrom<&str> for Address {
    type Error = Error;

    fn try_from(value: &str) -> Result<Self> {
        Self::from_str(value)
    }
}

impl From<Transport> for Address {
    fn from(transport: Transport) -> Self {
        Self::new(transport)
    }
}

#[cfg(test)]
mod tests {
    use super::{
        Address, AddressList,
        transport::{Tcp, TcpTransportFamily, Transport},
    };
    #[cfg(target_os = "macos")]
    use crate::address::transport::Launchd;
    #[cfg(all(unix, feature = "unixexec"))]
    use crate::address::transport::Unixexec;
    #[cfg(windows)]
    use crate::address::transport::{Autolaunch, AutolaunchScope};
    use crate::address::transport::{Unix, UnixSocket};
    #[cfg(feature = "comms")]
    use crate::runtime::test_runtime::under_every_runtime;
    use std::str::FromStr;
    use test_log::test;

    #[test]
    fn parse_dbus_addresses() {
        assert!(Address::from_str("").is_err());
        assert!(Address::from_str("foo").is_err());
        assert!(Address::from_str("foo:opt").is_err());
        assert!(Address::from_str("foo:opt=1,opt=2").is_err());
        assert!(Address::from_str("tcp:host=localhost").is_err());
        assert!(Address::from_str("tcp:host=localhost,port=32f").is_err());
        assert!(Address::from_str("tcp:host=localhost,port=123,family=ipv7").is_err());
        assert!(Address::from_str("unix:foo=blah").is_err());
        #[cfg(target_os = "linux")]
        assert!(Address::from_str("unix:path=/tmp,abstract=foo").is_err());
        #[cfg(unix)]
        assert!(Address::from_str("unixexec:foo=blah").is_err());
        assert_eq!(
            Address::from_str("unix:path=/tmp/dbus-foo").unwrap(),
            Transport::Unix(Unix::new(UnixSocket::File("/tmp/dbus-foo".into()))).into(),
        );
        #[cfg(target_os = "linux")]
        assert_eq!(
            Address::from_str("unix:abstract=/tmp/dbus-foo").unwrap(),
            Transport::Unix(Unix::new(UnixSocket::Abstract("/tmp/dbus-foo".into()))).into(),
        );
        #[cfg(feature = "core-p2p")]
        {
            let guid = crate::Guid::generate();
            assert_eq!(
                Address::from_str(&format!("unix:path=/tmp/dbus-foo,guid={guid}")).unwrap(),
                Address::from(Transport::Unix(Unix::new(UnixSocket::File(
                    "/tmp/dbus-foo".into()
                ))))
                .set_guid(guid.clone())
                .unwrap(),
            );
        }
        #[cfg(all(unix, feature = "unixexec"))]
        assert_eq!(
            Address::from_str("unixexec:path=/tmp/dbus-foo").unwrap(),
            Transport::Unixexec(Unixexec::new("/tmp/dbus-foo".into(), None, Vec::new())).into(),
        );
        assert_eq!(
            Address::from_str("tcp:host=localhost,port=4142").unwrap(),
            Transport::Tcp(Tcp::new("localhost", 4142)).into(),
        );
        assert_eq!(
            Address::from_str("tcp:host=localhost,port=4142,family=ipv4").unwrap(),
            Transport::Tcp(Tcp::new("localhost", 4142).set_family(Some(TcpTransportFamily::Ipv4)))
                .into(),
        );
        assert_eq!(
            Address::from_str("tcp:host=localhost,port=4142,family=ipv6").unwrap(),
            Transport::Tcp(Tcp::new("localhost", 4142).set_family(Some(TcpTransportFamily::Ipv6)))
                .into(),
        );
        assert_eq!(
            Address::from_str("tcp:host=localhost,port=4142,family=ipv6,noncefile=/a/file/path")
                .unwrap(),
            Transport::Tcp(
                Tcp::new("localhost", 4142)
                    .set_family(Some(TcpTransportFamily::Ipv6))
                    .set_nonce_file(Some(b"/a/file/path".to_vec()))
            )
            .into(),
        );
        assert_eq!(
            Address::from_str(
                "nonce-tcp:host=localhost,port=4142,family=ipv6,noncefile=/a/file/path%20to%20file%201234"
            )
            .unwrap(),
            Transport::Tcp(
                Tcp::new("localhost", 4142)
                    .set_family(Some(TcpTransportFamily::Ipv6))
                    .set_nonce_file(Some(b"/a/file/path to file 1234".to_vec()))
            ).into()
        );
        #[cfg(windows)]
        assert_eq!(
            Address::from_str("autolaunch:").unwrap(),
            Transport::Autolaunch(Autolaunch::new()).into(),
        );
        #[cfg(windows)]
        assert_eq!(
            Address::from_str("autolaunch:scope=*my_cool_scope*").unwrap(),
            Transport::Autolaunch(
                Autolaunch::new()
                    .set_scope(Some(AutolaunchScope::Other("*my_cool_scope*".to_string())))
            )
            .into(),
        );
        #[cfg(target_os = "macos")]
        assert_eq!(
            Address::from_str("launchd:env=my_cool_env_key").unwrap(),
            Transport::Launchd(Launchd::new("my_cool_env_key")).into(),
        );
        #[cfg(all(unix, feature = "ibus"))]
        assert_eq!(
            Address::from_str("ibus:").unwrap(),
            Transport::Ibus(crate::address::transport::Ibus::new()).into(),
        );
        assert_eq!(
            Address::from_str("unix:dir=/some/dir").unwrap(),
            Transport::Unix(Unix::new(UnixSocket::Dir("/some/dir".into()))).into(),
        );
        assert_eq!(
            Address::from_str("unix:tmpdir=/some/dir").unwrap(),
            Transport::Unix(Unix::new(UnixSocket::TmpDir("/some/dir".into()))).into(),
        );
    }

    #[test]
    fn stringify_dbus_addresses() {
        assert_eq!(
            Address::from(Transport::Unix(Unix::new(UnixSocket::File(
                "/tmp/dbus-foo".into()
            ))))
            .to_string(),
            "unix:path=/tmp/dbus-foo",
        );
        assert_eq!(
            Address::from(Transport::Unix(Unix::new(UnixSocket::Dir(
                "/tmp/dbus-foo".into()
            ))))
            .to_string(),
            "unix:dir=/tmp/dbus-foo",
        );
        assert_eq!(
            Address::from(Transport::Unix(Unix::new(UnixSocket::TmpDir(
                "/tmp/dbus-foo".into()
            ))))
            .to_string(),
            "unix:tmpdir=/tmp/dbus-foo"
        );
        // FIXME: figure out how to handle abstract on Windows
        #[cfg(target_os = "linux")]
        assert_eq!(
            Address::from(Transport::Unix(Unix::new(UnixSocket::Abstract(
                "/tmp/dbus-foo".into()
            ))))
            .to_string(),
            "unix:abstract=/tmp/dbus-foo"
        );
        assert_eq!(
            Address::from(Transport::Tcp(Tcp::new("localhost", 4142))).to_string(),
            "tcp:host=localhost,port=4142"
        );
        assert_eq!(
            Address::from(Transport::Tcp(
                Tcp::new("localhost", 4142).set_family(Some(TcpTransportFamily::Ipv4))
            ))
            .to_string(),
            "tcp:host=localhost,port=4142,family=ipv4"
        );
        assert_eq!(
            Address::from(Transport::Tcp(
                Tcp::new("localhost", 4142).set_family(Some(TcpTransportFamily::Ipv6))
            ))
            .to_string(),
            "tcp:host=localhost,port=4142,family=ipv6"
        );
        assert_eq!(
            Address::from(Transport::Tcp(
                Tcp::new("localhost", 4142)
                    .set_family(Some(TcpTransportFamily::Ipv6))
                    .set_nonce_file(Some(b"/a/file/path to file 1234".to_vec()))
            ))
            .to_string(),
            "nonce-tcp:noncefile=/a/file/path%20to%20file%201234,host=localhost,port=4142,family=ipv6"
        );
        #[cfg(windows)]
        assert_eq!(
            Address::from(Transport::Autolaunch(Autolaunch::new())).to_string(),
            "autolaunch:"
        );
        #[cfg(windows)]
        assert_eq!(
            Address::from(Transport::Autolaunch(Autolaunch::new().set_scope(Some(
                AutolaunchScope::Other("*my_cool_scope*".to_string())
            ))))
            .to_string(),
            "autolaunch:scope=*my_cool_scope*"
        );
        #[cfg(target_os = "macos")]
        assert_eq!(
            Address::from(Transport::Launchd(Launchd::new("my_cool_key"))).to_string(),
            "launchd:env=my_cool_key"
        );
        #[cfg(all(unix, feature = "ibus"))]
        assert_eq!(
            Address::from(Transport::Ibus(crate::address::transport::Ibus::new())).to_string(),
            "ibus:"
        );
    }

    /// Percent-escapes in address values are decoded, and displaying an address then parsing that
    /// display gives the same address. See <https://github.com/z-galaxy/zbus/issues/2140>.
    #[test]
    fn percent_decoded_address_values_round_trip() {
        let parsed = Address::from_str("unix:path=/tmp/dbus%3dfoo").unwrap();
        assert_eq!(
            parsed,
            Transport::Unix(Unix::new(UnixSocket::File("/tmp/dbus=foo".into()))).into(),
        );
        assert_eq!(parsed.to_string(), "unix:path=/tmp/dbus%3dfoo");
        assert_eq!(Address::from_str(&parsed.to_string()).unwrap(), parsed);

        #[cfg(target_os = "linux")]
        {
            let parsed = Address::from_str("unix:abstract=/tmp/a%20b").unwrap();
            assert_eq!(
                parsed,
                Transport::Unix(Unix::new(UnixSocket::Abstract("/tmp/a b".into()))).into(),
            );
            assert_eq!(parsed.to_string(), "unix:abstract=/tmp/a%20b");
            assert_eq!(Address::from_str(&parsed.to_string()).unwrap(), parsed);
        }

        let parsed = Address::from_str("unix:dir=/tmp/dbus%3dfoo").unwrap();
        assert_eq!(
            parsed,
            Transport::Unix(Unix::new(UnixSocket::Dir("/tmp/dbus=foo".into()))).into(),
        );
        assert_eq!(parsed.to_string(), "unix:dir=/tmp/dbus%3dfoo");
        assert_eq!(Address::from_str(&parsed.to_string()).unwrap(), parsed);

        let parsed = Address::from_str("unix:tmpdir=/tmp/a%20b").unwrap();
        assert_eq!(
            parsed,
            Transport::Unix(Unix::new(UnixSocket::TmpDir("/tmp/a b".into()))).into(),
        );
        assert_eq!(parsed.to_string(), "unix:tmpdir=/tmp/a%20b");
        assert_eq!(Address::from_str(&parsed.to_string()).unwrap(), parsed);

        // A drive letter's `:` is escaped on every platform, including Windows and WASI, where the
        // path used to be written raw.
        let parsed = Address::from_str(r"unix:path=C:\dbus%3dfoo").unwrap();
        assert_eq!(
            parsed,
            Transport::Unix(Unix::new(UnixSocket::File(r"C:\dbus=foo".into()))).into(),
        );
        assert_eq!(parsed.to_string(), r"unix:path=C%3a\dbus%3dfoo");
        assert_eq!(Address::from_str(&parsed.to_string()).unwrap(), parsed);
        assert_eq!(
            Address::from_str(r"unix:path=C:\dbus").unwrap(),
            Transport::Unix(Unix::new(UnixSocket::File(r"C:\dbus".into()))).into(),
        );

        #[cfg(all(unix, feature = "unixexec"))]
        {
            let parsed = Address::from_str("unixexec:path=echo,argv1=a%20b").unwrap();
            assert_eq!(
                parsed,
                Transport::Unixexec(Unixexec::new("echo".into(), None, vec!["a b".into()])).into(),
            );
            assert_eq!(parsed.to_string(), "unixexec:path=echo,argv1=a%20b");
            assert_eq!(Address::from_str(&parsed.to_string()).unwrap(), parsed);

            let parsed =
                Address::from_str("unixexec:path=/bin/my%20prog,argv0=prog%3d0,argv1=a%3db")
                    .unwrap();
            assert_eq!(
                parsed,
                Transport::Unixexec(Unixexec::new(
                    "/bin/my prog".into(),
                    Some("prog=0".into()),
                    vec!["a=b".into()],
                ))
                .into(),
            );
            assert_eq!(
                parsed.to_string(),
                "unixexec:path=/bin/my%20prog,argv0=prog%3d0,argv1=a%3db"
            );
            assert_eq!(Address::from_str(&parsed.to_string()).unwrap(), parsed);
        }

        // An IPv6 host is written with `:` unescaped, as it always has been, and escaped when
        // displayed. Parsing that display gives the same host.
        let parsed = Address::from_str("tcp:host=::1,port=4142").unwrap();
        assert_eq!(parsed, Transport::Tcp(Tcp::new("::1", 4142)).into());
        assert_eq!(parsed.to_string(), "tcp:host=%3a%3a1,port=4142");
        assert_eq!(Address::from_str(&parsed.to_string()).unwrap(), parsed);
        assert_eq!(
            Address::from_str("tcp:host=%3a%3a1,port=4142").unwrap(),
            parsed,
        );
        assert_eq!(
            Address::from_str("tcp:host=localhost,port=4142,family=%69pv4").unwrap(),
            Transport::Tcp(Tcp::new("localhost", 4142).set_family(Some(TcpTransportFamily::Ipv4)))
                .into(),
        );

        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;

            // A path may hold a byte that is not UTF-8, the same as a nonce file path.
            let parsed = Address::from_str("unix:path=/tmp/dbus-%ff-foo").unwrap();
            let Transport::Unix(unix) = parsed.transport() else {
                panic!("unix address");
            };
            let UnixSocket::File(path) = unix.path() else {
                panic!("file socket");
            };
            assert_eq!(path.as_os_str().as_bytes(), b"/tmp/dbus-\xff-foo");
            assert_eq!(parsed.to_string(), "unix:path=/tmp/dbus-%ff-foo");
            assert_eq!(Address::from_str(&parsed.to_string()).unwrap(), parsed);
        }

        assert!(Address::from_str("tcp:host=%ff,port=1").is_err());
        assert!(Address::from_str("unix:path=/tmp/%2").is_err());
        assert!(Address::from_str("unix:path=/tmp/%zz").is_err());
        assert!(Address::from_str("nonce-tcp:host=localhost,port=1,noncefile=/tmp/a b").is_err());
        assert!(Address::from_str("nonce-tcp:host=localhost,port=1,noncefile=/tmp/%2").is_err());
        assert!(Address::from_str("nonce-tcp:host=localhost,port=1,noncefile=/tmp/%zz").is_err());
    }

    /// A bus daemon with two listeners exports two addresses, each with a GUID of its own.
    /// The list keeps each entry's keys its own, so the first entry's path is not paired
    /// with the second entry's GUID.
    #[test]
    fn an_address_list_keeps_each_entry_its_own_guid() {
        const LIST: &str = "unix:path=/tmp/dbus-A,guid=80b6c450d5f90758b3e9bb156b273b99;\
                            unix:path=/tmp/dbus-B,guid=c77eca0931dee4162eff51646b273b99";

        let list = AddressList::from_str(LIST).unwrap();
        let addresses = list.as_slice();
        assert_eq!(addresses.len(), 2);
        assert_eq!(
            addresses[0].to_string(),
            "unix:path=/tmp/dbus-A,guid=80b6c450d5f90758b3e9bb156b273b99",
        );
        assert_eq!(
            addresses[1].to_string(),
            "unix:path=/tmp/dbus-B,guid=c77eca0931dee4162eff51646b273b99",
        );
        assert_eq!(
            addresses[0].guid().map(|guid| guid.as_str()),
            Some("80b6c450d5f90758b3e9bb156b273b99"),
        );
        assert_eq!(
            addresses[1].guid().map(|guid| guid.as_str()),
            Some("c77eca0931dee4162eff51646b273b99"),
        );
        assert_eq!(list.to_string(), LIST);
        assert_eq!(AddressList::from_str(&list.to_string()).unwrap(), list);
        assert_eq!(list.into_addresses().len(), 2);

        // The list is parsed exactly as libdbus's `dbus_parse_address` parses it: one
        // trailing `;` ends the list there, accepted as the one entry before it.
        let one = AddressList::from_str("unix:path=/tmp/dbus-A;").unwrap();
        assert_eq!(one.as_slice().len(), 1);
        assert_eq!(one.to_string(), "unix:path=/tmp/dbus-A");
        // A leading `;` and a doubled `;;` each begin an empty entry, refused as
        // libdbus refuses them, and so is the empty string.
        for refused in [
            ";unix:path=/tmp/dbus-A",
            "unix:path=/tmp/dbus-A;;unix:path=/tmp/dbus-B",
            "unix:path=/tmp/dbus-A;;",
            "",
            ";",
            ";;",
        ] {
            let error = AddressList::from_str(refused).unwrap_err();
            assert!(
                matches!(&error, crate::Error::Address(message) if message.contains("empty")
                    || message.contains("no address")),
                "refused as libdbus refuses it: {refused:?}: {error}",
            );
        }
        // An empty vector is refused too: a list is non-empty by type.
        assert!(AddressList::try_from(vec![]).is_err());
        assert_eq!(
            AddressList::try_from(vec![Address::from_str("unix:path=/tmp/dbus-A").unwrap()])
                .unwrap(),
            AddressList::from_str("unix:path=/tmp/dbus-A").unwrap(),
        );
        assert!(
            AddressList::from_str("unix:path=/tmp/dbus-A;not-an-address").is_err(),
            "an invalid entry fails the whole list",
        );

        // A single address is a list of one, in either spelling.
        let list = AddressList::from_str("unix:path=/tmp/dbus-foo").unwrap();
        assert_eq!(list.as_slice().len(), 1);
        assert_eq!(list.to_string(), "unix:path=/tmp/dbus-foo");
        let single: Address = "unix:path=/tmp/dbus-foo".parse().unwrap();
        assert_eq!(AddressList::from(single.clone()), list);
        assert_eq!(single.guid(), None);
        // An escaped semicolon is part of a value, not a separator.
        let parsed = AddressList::from_str("unix:path=/tmp/dbus%3bfoo").unwrap();
        assert_eq!(parsed.as_slice().len(), 1);
        assert_eq!(parsed.to_string(), "unix:path=/tmp/dbus%3bfoo");
    }

    /// One address refuses a string holding more than one entry, pointing at the list
    /// type, rather than merging the entries: until now the first entry's path was
    /// paired with the second entry's GUID.
    #[test]
    fn a_single_address_refuses_a_list() {
        const LIST: &str = "unix:path=/tmp/dbus-A,guid=80b6c450d5f90758b3e9bb156b273b99;\
                            unix:path=/tmp/dbus-B,guid=c77eca0931dee4162eff51646b273b99";

        let error = Address::from_str(LIST).unwrap_err();
        assert!(
            matches!(&error, crate::Error::Address(message)
                if message.contains("more than one address")
                    && message.contains("AddressList")),
            "{error}",
        );
        assert_eq!(
            Address::try_from(LIST).unwrap_err(),
            error,
            "TryFrom<&str> refuses as FromStr does",
        );

        // An escaped semicolon is part of a value, not a separator, and still parses.
        let parsed = Address::from_str("unix:path=/tmp/dbus%3bfoo").unwrap();
        assert_eq!(parsed.to_string(), "unix:path=/tmp/dbus%3bfoo");
        assert_eq!(AddressList::from_str(LIST).unwrap().as_slice().len(), 2);
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn default_session_address_preserves_literal_percent() {
        for (runtime_dir, expected_path, expected_display) in [
            (
                "/tmp/runtime%20dir",
                "/tmp/runtime%20dir/bus",
                "unix:path=/tmp/runtime%2520dir/bus",
            ),
            (
                "/tmp/runtime%dir",
                "/tmp/runtime%dir/bus",
                "unix:path=/tmp/runtime%25dir/bus",
            ),
            ("", "/bus", "unix:path=/bus"),
        ] {
            let addr = super::default_session_address(Some(runtime_dir.into()));
            assert_eq!(
                addr,
                Transport::Unix(Unix::new(UnixSocket::File(expected_path.into()))).into(),
            );
            assert_eq!(addr.to_string(), expected_display);
            assert_eq!(Address::from_str(&addr.to_string()).unwrap(), addr);
        }

        let default_addr = super::default_session_address(None);
        assert_eq!(
            default_addr,
            Transport::Unix(Unix::new(UnixSocket::File(
                format!("/run/user/{}/bus", crate::process::geteuid()).into()
            )))
            .into(),
        );
    }

    #[cfg(feature = "comms")]
    #[test]
    #[ntest::timeout(15000)]
    fn connect_tcp() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let addr = Address::from_str(&format!("tcp:host=localhost,port={port}")).unwrap();

        under_every_runtime(|runtime| {
            let addr = &addr;

            async move {
                addr.connect(&runtime).await.unwrap();
            }
        });
    }

    #[cfg(all(target_os = "linux", feature = "comms"))]
    #[test]
    #[ntest::timeout(15000)]
    fn connect_abstract_unix() {
        use std::os::{
            linux::net::SocketAddrExt,
            unix::net::{SocketAddr, UnixListener},
        };

        let name = format!("zbus-abstract-{}", std::process::id());
        // The listener is bound through the standard library, so the name in the `abstract=`
        // address is interpreted by something other than the code under test.
        let listener =
            UnixListener::bind_addr(&SocketAddr::from_abstract_name(&name).unwrap()).unwrap();
        let addr = Address::from_str(&format!("unix:abstract={name}")).unwrap();

        under_every_runtime(|runtime| {
            let addr = &addr;
            let listener = &listener;

            async move {
                addr.connect(&runtime).await.unwrap();
                listener.accept().unwrap();
            }
        });
    }

    #[cfg(feature = "comms")]
    #[test]
    #[ntest::timeout(15000)]
    fn connect_nonce_tcp() {
        struct PercentEncoded<'a>(&'a [u8]);

        impl std::fmt::Display for PercentEncoded<'_> {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                super::transport::encode_percents(f, self.0)
            }
        }

        use std::io::{Read, Write};

        const TEST_COOKIE: &[u8] = b"VERILY SECRETIVE";

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();

        let mut cookie = tempfile::NamedTempFile::new().unwrap();
        cookie.as_file_mut().write_all(TEST_COOKIE).unwrap();

        let encoded_path = format!(
            "{}",
            PercentEncoded(cookie.path().to_str().unwrap().as_ref())
        );

        let addr = Address::from_str(&format!(
            "nonce-tcp:host=localhost,port={port},noncefile={encoded_path}"
        ))
        .unwrap();

        under_every_runtime(|runtime| {
            let addr = &addr;
            let listener = &listener;

            async move {
                // The nonce is on its way by the time the connection is handed over, so both
                // calls below find what they are after without waiting for it.
                addr.connect(&runtime).await.unwrap();

                let mut client = listener.accept().unwrap().0;
                let mut nonce = [0u8; 16];
                client.read_exact(&mut nonce).unwrap();

                assert_eq!(&nonce[..], TEST_COOKIE, "the server saw a different nonce");
            }
        });
    }
}
