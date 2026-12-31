//! The async locks a connection holds.
//!
//! These belong to no particular runtime: any of them can be taken from a future polled
//! anywhere. They come from zruntime, except where the `tokio` feature is on: Tokio's locks are
//! used there instead. Only the object server takes readers-writer locks, so those come along
//! with the `service` feature.

#[cfg(feature = "object-manager")]
use std::sync::Arc;

#[cfg(feature = "tokio")]
pub(crate) use tokio::sync::Mutex;
#[cfg(all(feature = "tokio", feature = "service"))]
pub(crate) use tokio::sync::{RwLock, RwLockReadGuard, RwLockWriteGuard};
#[cfg(not(feature = "tokio"))]
pub(crate) use zruntime::sync::lock::Mutex;
#[cfg(all(not(feature = "tokio"), feature = "service"))]
pub(crate) use zruntime::sync::lock::{RwLock, RwLockReadGuard, RwLockWriteGuard};

/// A guard that keeps its mutex alive.
#[cfg(all(feature = "tokio", feature = "object-manager"))]
pub(crate) type OwnedMutexGuard<T> = tokio::sync::OwnedMutexGuard<T>;
#[cfg(all(not(feature = "tokio"), feature = "object-manager"))]
pub(crate) type OwnedMutexGuard<T> = zruntime::sync::lock::MutexGuardArc<T>;

/// Lock `mutex`, with a guard that keeps it alive.
#[cfg(feature = "object-manager")]
pub(crate) async fn lock_owned<T>(mutex: &Arc<Mutex<T>>) -> OwnedMutexGuard<T> {
    #[cfg(feature = "tokio")]
    {
        mutex.clone().lock_owned().await
    }
    #[cfg(not(feature = "tokio"))]
    {
        mutex.lock_arc().await
    }
}
