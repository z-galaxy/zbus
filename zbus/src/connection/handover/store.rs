//! The file descriptor store of systemd, through which a connection goes to the next instance of
//! the program: [`Store`].

use std::{env, io, os::fd::OwnedFd, sync::Arc};

use super::Handover;
use crate::{Error, Result, log::warn};

/// The file descriptor store that systemd keeps for a service across its restarts, through which
/// the service hands its connection over to its next instance, under a key of its own.
///
/// [`Connection::hand_over`] hands the connection over to the store as the service stops, and
/// [`Builder::take_over`] goes on with it in the next instance, which takes it out of the store.
/// [The module of the hand-over](super#a-service-that-restarts) shows a D-Bus service that
/// restarts through these, and the units that it needs. A hand-over needs a store of 2 file
/// descriptors at least, which `FileDescriptorStoreMax=` sets in the unit of the service, and
/// systemd 254 or later, which tells the service the size of its store, in `$FDSTORE`.
///
/// This type is only available on Linux, with the `handover` feature.
///
/// [`Builder::take_over`]: crate::connection::Builder::take_over
/// [`Connection::hand_over`]: crate::Connection::hand_over
#[derive(Debug)]
pub struct Store {
    store: zoter::Store,
    /// What systemd passed under the key, the hand-over of the previous instance if any, until
    /// the connection takes it over.
    passed: zoter::Passed,
}

impl Store {
    /// The store that systemd keeps for the service under `key`, with what the previous instance
    /// of the service handed over to it, if anything, or `None` where no service manager takes
    /// notifications from the process.
    ///
    /// The store is reached through the socket that `$NOTIFY_SOCKET` names, and takes as many file
    /// descriptors as `$FDSTORE` tells, both of which systemd sets for a service whose unit has a
    /// `FileDescriptorStoreMax=` above 0, `$FDSTORE` from systemd 254 on. Where `$NOTIFY_SOCKET` is
    /// unset or empty, as where systemd doesn't run the program, this gives `None` and does nothing
    /// else, and the program goes on without a store, as on a start with nothing handed over.
    ///
    /// Otherwise, this takes the file descriptors that systemd passed to the process, as
    /// `sd_listen_fds(3)` does, and removes `$LISTEN_PID`, `$LISTEN_PIDFDID`, `$LISTEN_FDS` and
    /// `$LISTEN_FDNAMES` from the environment, whatever comes of it. Like `sd_listen_fds(3)`, it
    /// takes none where `$LISTEN_PID` isn't the ID of the process, but unlike it from systemd 259
    /// on, it doesn't check `$LISTEN_PIDFDID`, which tells the process apart from an earlier one
    /// with the same ID (see "Safety" below). Of the file descriptors that it takes, it keeps those
    /// of the hand-over, whose names start with the key and a `/`, for [`Builder::take_over`], and
    /// closes the others, such as the sockets of socket units. A service that systemd passes file
    /// descriptors of its own takes them itself, and gives them to [`Store::from_passed`] instead.
    ///
    /// Before it opens the store, it also raises the soft limit of the file descriptors that the
    /// process may have open to the hard one, which `LimitNOFILE=` of the service sets, even where
    /// it then fails to open the store. The soft limit that systemd sets, 1024, can be too low,
    /// both for the file descriptors that the store opens of its own, where the program has used
    /// up its limit, and for those of a hand-over, which the next instance takes under it, and
    /// connects afresh where they don't fit. Where it fails to raise the limit, it logs a warning.
    /// Code of the program that waits on file descriptors with `select(2)` can't wait on those from
    /// 1024 on.
    ///
    /// # Errors
    ///
    /// [`Error::Handover`], where systemd runs the program, with an I/O error of kind:
    ///
    /// * [`Unsupported`](io::ErrorKind::Unsupported) where systemd keeps no store for the service,
    ///   or one that takes fewer than 2 file descriptors, or doesn't tell its size: the unit of the
    ///   service has no `FileDescriptorStoreMax=`, or one below 2, or systemd is older than 254;
    /// * [`InvalidInput`](io::ErrorKind::InvalidInput) for a key other than 1 to 200 printable
    ///   ASCII characters other than `:` and `/`;
    /// * [`InvalidData`](io::ErrorKind::InvalidData) where the environment describes the socket of
    ///   the service manager, or the file descriptors that it passed, in a way that makes no sense;
    /// * another kind where an I/O error stops it, as where the environment names a file descriptor
    ///   that isn't open.
    ///
    /// Where it fails, it closes the file descriptors that it took, those of a hand-over included.
    ///
    /// # Safety
    ///
    /// No other thread may read or write the environment meanwhile, as for
    /// [`std::env::remove_var`]: call this before the program starts any other thread, such as
    /// those of its async runtime.
    ///
    /// Nothing else in the process may own the file descriptors that the environment tells of, as
    /// nothing does when systemd passes them: this takes them as its own, and closes them as
    /// they're dropped. So nothing may have taken them before, such as an implementation of
    /// `sd_listen_fds(3)` that leaves the environment as it was, as `sd_listen_fds(0)` does: a
    /// program that takes them itself gives them to [`Store::from_passed`] instead. Nor may the
    /// environment be left over from an earlier process that had the ID of this one, as where it
    /// came down to this one from a process that the earlier one started: only `$LISTEN_PIDFDID`
    /// tells that, and this doesn't check it.
    ///
    /// [`Builder::take_over`]: crate::connection::Builder::take_over
    pub unsafe fn from_env(key: &str) -> Result<Option<Self>> {
        if !has_manager() {
            return Ok(None);
        }
        // Taken before the store opens file descriptors of its own, any of which could otherwise
        // get the number of one that the environment tells of and that isn't open, and be taken
        // for it.
        // SAFETY: No other thread reads or writes the environment meanwhile, and nothing else
        // owns the file descriptors that it tells of, as the caller sees to.
        let passed = unsafe { zoter::Passed::from_env() };
        // An error of the store comes first, as it tells that the unit of the service is amiss.
        let store = store_of(key)?;
        let mut passed = passed.map_err(handover_error)?.into_vec();
        let ours = take_ours(key, &mut passed);
        for (name, _) in passed {
            warn!("Closing `{name}`, which systemd passed, as it isn't of the hand-over");
        }

        Ok(Some(Self::new(store, ours)))
    }

    /// The store that systemd keeps for the service under `key`, as [`Store::from_env`] gives it,
    /// with the file descriptors of the hand-over that `passed` holds.
    ///
    /// This is for a service that systemd passes file descriptors of its own, such as the sockets
    /// of socket units, and that takes them itself, with their names, as
    /// `sd_listen_fds_with_names(3)` gives them: this takes those of the hand-over out of `passed`,
    /// whose names start with the key and a `/`, and leaves the others. It neither reads nor
    /// removes `$LISTEN_PID`, `$LISTEN_PIDFDID`, `$LISTEN_FDS` or `$LISTEN_FDNAMES`, as the
    /// program took what they tell of itself. Otherwise it does as [`Store::from_env`] does: it
    /// gives `None` where no service manager takes notifications from the process, and raises the
    /// limit of open file descriptors. Where it gives `None` or fails, it leaves `passed` as it
    /// was.
    ///
    /// # Errors
    ///
    /// Those of [`Store::from_env`], but for those of the file descriptors that systemd passed,
    /// which the program took itself.
    pub fn from_passed(key: &str, passed: &mut Vec<(String, OwnedFd)>) -> Result<Option<Self>> {
        if !has_manager() {
            return Ok(None);
        }
        let store = store_of(key)?;
        let ours = take_ours(key, passed);

        Ok(Some(Self::new(store, ours)))
    }

    /// The store that systemd keeps under the key of `store`, with `passed`, what systemd passed
    /// under the key.
    pub(crate) fn new(store: zoter::Store, passed: zoter::Passed) -> Self {
        Self { store, passed }
    }

    /// What the previous instance handed over, taken out of the store, if anything, which also
    /// tells systemd that the service has started, whatever comes of it. It fails where systemd
    /// passed part of a hand-over, such as file descriptors under the key without the state of
    /// one, which zoter takes for nothing handed over, so that the build waits for the names of
    /// the connection that was handed over, as for any hand-over that can't be taken over.
    pub(crate) fn take_over(&mut self) -> Result<Option<zoter::Restored>> {
        let passed = !self.passed.is_empty();
        match self.store.take_over(&mut self.passed) {
            Ok(None) if passed => Err(Error::Handover(Arc::new(io::Error::new(
                io::ErrorKind::InvalidData,
                "systemd passed part of a hand-over, without its state",
            )))),
            taken => taken.map_err(handover_error),
        }
    }

    /// Store `handover`, the one item of the hand-over, which has no state, for the next instance.
    pub(crate) fn hand_over(self, handover: Handover) -> Result<()> {
        self.store
            .hand_over(&[][..], [(0, handover)])
            .map(|_| ())
            .map_err(handover_error)
    }
}

/// The error of the store, as [`Error::Handover`].
fn handover_error(e: zoter::Error) -> Error {
    Error::Handover(Arc::new(io::Error::from(e)))
}

/// Whether a service manager takes notifications from the process, as zoter has it: where
/// `$NOTIFY_SOCKET` is set, and not empty.
fn has_manager() -> bool {
    env::var_os("NOTIFY_SOCKET").is_some_and(|address| !address.is_empty())
}

/// The store that systemd keeps under `key`, for a process that a service manager takes
/// notifications from, opened once the limit of open file descriptors is raised, as the process
/// may have no room left under its soft limit for those that the store opens.
fn store_of(key: &str) -> Result<zoter::Store> {
    if let Err(e) = zoter::raise_fd_limit() {
        warn!("Failed to raise the limit of open file descriptors for a hand-over: {e}");
    }

    zoter::Store::from_env(key, None).map_err(handover_error)
}

/// The file descriptors of the hand-over under `key`, taken out of `passed`.
fn take_ours(key: &str, passed: &mut Vec<(String, OwnedFd)>) -> zoter::Passed {
    let prefix = format!("{key}/");
    let ours = passed
        .extract_if(.., |(name, _)| name.starts_with(&prefix))
        .collect();

    zoter::Passed::new(ours)
}

#[cfg(test)]
mod tests {
    use std::{
        error::Error as _,
        fs::File,
        io,
        os::fd::{AsRawFd, OwnedFd},
    };

    use super::{Store, handover_error, take_ours};
    use crate::Error;

    // A store is handed over from any thread, as a connection is.
    static_assertions::assert_impl_all!(Store: Send, Sync);

    /// An error of the store is a hand-over error that holds an I/O error of the kind that zoter
    /// converts it to, with its message, and an I/O error of the store is that error itself.
    #[test]
    fn an_error_of_the_store_is_an_io_error() {
        let error = handover_error(zoter::Error::NoStore);
        let Error::Handover(e) = &error else {
            panic!("expected `Error::Handover`, got {error:?}");
        };
        assert_eq!(e.kind(), io::ErrorKind::Unsupported);
        assert_eq!(error.to_string(), zoter::Error::NoStore.to_string());
        let source = error.source().and_then(|e| e.downcast_ref::<io::Error>());
        assert_eq!(
            source.map(io::Error::kind),
            Some(io::ErrorKind::Unsupported)
        );

        let broken_pipe = io::Error::from(io::ErrorKind::BrokenPipe);
        let error = handover_error(zoter::Error::from(broken_pipe));
        let Error::Handover(e) = &error else {
            panic!("expected `Error::Handover`, got {error:?}");
        };
        assert_eq!(e.kind(), io::ErrorKind::BrokenPipe);
        assert!(e.get_ref().is_none(), "{e:?}");
    }

    /// The file descriptors of the hand-over under a key are those whose names start with the key
    /// and a `/`, which are taken out of what systemd passed, and the others are left there, in
    /// their order.
    #[test]
    fn the_file_descriptors_of_a_hand_over_are_those_of_its_key() {
        let names = [
            "test/state",
            "test",
            "test/fds",
            "testing/state",
            "other/test/fds",
            "test/fds",
        ];
        let mut passed: Vec<(String, OwnedFd)> = names
            .iter()
            .map(|name| (name.to_string(), File::open("/dev/null").unwrap().into()))
            .collect();
        let fds: Vec<_> = passed.iter().map(|(_, fd)| fd.as_raw_fd()).collect();

        let ours = take_ours("test", &mut passed);

        let ours: Vec<_> = ours
            .iter()
            .map(|(name, fd)| (name, fd.as_raw_fd()))
            .collect();
        assert_eq!(
            ours,
            [
                ("test/state", fds[0]),
                ("test/fds", fds[2]),
                ("test/fds", fds[5])
            ]
        );
        let left: Vec<_> = passed
            .iter()
            .map(|(name, fd)| (name.as_str(), fd.as_raw_fd()))
            .collect();
        assert_eq!(
            left,
            [
                ("test", fds[1]),
                ("testing/state", fds[3]),
                ("other/test/fds", fds[4])
            ]
        );
    }
}
