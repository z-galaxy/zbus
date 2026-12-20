// This file holds exactly one test, run as its own process: it sets
// `DBUS_SESSION_BUS_ADDRESS`, which a unit test in the library binary cannot do without
// racing every other `Connection::session()` test in the same process.
// Everything here talks to a bus address over a socket, which needs one of the backends.
#![cfg(all(feature = "comms", any(feature = "default-rt", feature = "tokio")))]

use std::str::FromStr;

use zbus::{Address, Error, block_on, connection::Builder};

const ADDRESS: &str = "unix:path=/tmp/zbus-address-list-session-test";

/// A one-address list taken from `DBUS_SESSION_BUS_ADDRESS` fails exactly as
/// `Builder::address` of that one address does: variant and message unchanged.
#[test]
fn a_session_variable_holding_one_address_fails_as_the_address_does() {
    // SAFETY: this test binary holds exactly this one test (see the crate docs above),
    // so no other test in this process reads the variable concurrently.
    unsafe {
        std::env::set_var("DBUS_SESSION_BUS_ADDRESS", ADDRESS);
    }
    let via_session = block_on(Builder::session().build()).unwrap_err();
    let single = Address::from_str(ADDRESS).unwrap();
    let direct = block_on(Builder::address(single).build()).unwrap_err();
    // SAFETY: as above; nothing else in this process is running.
    unsafe {
        std::env::remove_var("DBUS_SESSION_BUS_ADDRESS");
    }
    assert_eq!(via_session, direct);
    assert_eq!(via_session.to_string(), direct.to_string());
    #[cfg(all(windows, feature = "tokio"))]
    assert!(matches!(via_session, Error::Unsupported), "{via_session:?}");
    #[cfg(not(all(windows, feature = "tokio")))]
    assert!(
        matches!(via_session, Error::Connection(..)),
        "{via_session:?}"
    );
}
