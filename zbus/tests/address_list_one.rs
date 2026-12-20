// This file holds exactly one test, run as its own process: it sets
// `DBUS_SESSION_BUS_ADDRESS` / `DBUS_SYSTEM_BUS_ADDRESS`, which a unit test in the library
// binary cannot do without racing every other bus-address test in the same process.
// It needs no connection, only address parsing, so no runtime feature is required.
#![cfg(feature = "core")]

use std::str::FromStr;

use zbus::Address;

/// A list-valued variable is an error for the one-address lookups, and a list for the
/// `_list` ones: `session`/`system` parse the variable as one address, which refuses a
/// list, while `session_list`/`system_list` parse it as a list.
#[test]
fn a_list_valued_variable_is_refused_for_one_address() {
    const LIST: &str = "unix:path=/tmp/dbus-A;unix:path=/tmp/dbus-B";
    // SAFETY: this test binary holds exactly this one test (see the crate docs above),
    // so no other test in this process reads the variables concurrently.
    unsafe {
        std::env::set_var("DBUS_SESSION_BUS_ADDRESS", LIST);
        std::env::set_var("DBUS_SYSTEM_BUS_ADDRESS", LIST);
    }
    let session = Address::session();
    let system = Address::system();
    let session_list = Address::session_list();
    let system_list = Address::system_list();
    // SAFETY: as above; nothing else in this process is running.
    unsafe {
        std::env::remove_var("DBUS_SESSION_BUS_ADDRESS");
        std::env::remove_var("DBUS_SYSTEM_BUS_ADDRESS");
    }

    for result in [session, system] {
        let error = result.unwrap_err();
        assert!(
            matches!(&error, zbus::Error::Address(message)
                if message.contains("more than one address")),
            "a list-valued variable errors for one address: {error}",
        );
    }
    assert_eq!(session_list.unwrap().as_slice().len(), 2);
    assert_eq!(system_list.unwrap().as_slice().len(), 2);
    // The refusal is the one `Address::from_str` gives the same string.
    assert!(matches!(
        &Address::from_str(LIST).unwrap_err(),
        zbus::Error::Address(message) if message.contains("more than one address")
            && message.contains("AddressList")
    ));
}
