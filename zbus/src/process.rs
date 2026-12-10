//! The effective IDs of the process, which connections authenticate as and give as their
//! credentials, and which the address of the session bus is built from where no environment
//! variable gives it.

/// The effective user ID of the process.
pub(crate) fn geteuid() -> u32 {
    // D-Bus has a user ID as a `u32`, which `Uid` is on most platforms.
    c::geteuid() as u32
}

/// The effective group ID of the process.
#[cfg(feature = "p2p")]
pub(crate) fn getegid() -> u32 {
    // SAFETY: The call has no preconditions, and always succeeds.
    let gid = unsafe { libc::getegid() };

    // As for `geteuid`, with a `gid_t`.
    gid as u32
}

// Declared here rather than taken from libc, which a build with only zbus's `core` cargo feature
// would need for nothing else.
mod c {
    // SAFETY: This is the signature of `geteuid` on these platforms, with `Uid` as their `uid_t`.
    // It takes no arguments and always succeeds, so it is safe to call.
    unsafe extern "C" {
        pub(super) safe fn geteuid() -> Uid;
    }

    // `uid_t`, the type of a user ID: a `u32` on most platforms, but 16 bits wide on some and
    // signed on QNX.
    #[cfg(any(
        target_os = "espidf",
        target_os = "horizon",
        target_os = "vita",
        target_os = "vxworks"
    ))]
    type Uid = std::ffi::c_ushort;
    #[cfg(any(target_os = "nto", target_os = "qnx"))]
    type Uid = std::ffi::c_int;
    #[cfg(not(any(
        target_os = "espidf",
        target_os = "horizon",
        target_os = "vita",
        target_os = "vxworks",
        target_os = "nto",
        target_os = "qnx"
    )))]
    type Uid = u32;
}

#[cfg(test)]
mod tests {
    /// The effective user ID that the C library gives is the one that the kernel has for the
    /// process.
    #[cfg(target_os = "linux")]
    #[test]
    fn effective_user_id() {
        // The kernel lists the real, effective, saved and filesystem user IDs of the process, in
        // that order, on the line of its status that starts with `Uid:`.
        let status = std::fs::read_to_string("/proc/self/status").unwrap();
        let ids = status
            .lines()
            .find_map(|line| line.strip_prefix("Uid:"))
            .expect("the status of the process has no user IDs");
        let effective = ids.split_whitespace().nth(1).unwrap();

        assert_eq!(super::geteuid(), effective.parse::<u32>().unwrap());
    }
}
