//! Adaptive parking for synchronous data shards. Keep the standard
//! writer-unwind signal used by lock diagnostics and poison recovery.
use parking_lot::{RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::ops::{Deref, DerefMut};
use std::sync::{LockResult, PoisonError, TryLockError, TryLockResult};

// Keep the hot reader count off the cache line containing the table metadata.
#[repr(align(128))]
struct Aligned<T> {
    value: T,
    poisoned: bool,
}
pub(crate) struct ShardLock<T> {
    data: RwLock<Aligned<T>>,
}

// A writer panic is recorded under the same lock as the user data.
impl<T> std::panic::RefUnwindSafe for ShardLock<T> {}

impl<T> ShardLock<T> {
    // Exclusive routing and disabled point lookups protect the directory.
    // Move the poison bit with the table, including on handle reuse.
    #[cfg(target_os = "linux")]
    pub(super) fn swap_private(&self, private: &mut Self) {
        std::mem::swap(&mut *self.data.write(), private.data.get_mut());
    }

    pub(super) fn new(data: T) -> Self {
        Self {
            data: RwLock::new(Aligned {
                value: data,
                poisoned: false,
            }),
        }
    }

    pub(super) fn get_mut(&mut self) -> Option<&mut T> {
        let data = self.data.get_mut();
        (!data.poisoned).then_some(&mut data.value)
    }

    #[inline]
    fn check<G>(poisoned: bool, guard: G) -> LockResult<G> {
        if poisoned {
            Err(PoisonError::new(guard))
        } else {
            Ok(guard)
        }
    }

    #[inline]
    fn reader(
        data: RwLockReadGuard<'_, Aligned<T>>,
    ) -> LockResult<parking_lot::MappedRwLockReadGuard<'_, T>> {
        Self::check(data.poisoned, RwLockReadGuard::map(data, |v| &v.value))
    }

    #[inline]
    pub(super) fn read(&self) -> LockResult<parking_lot::MappedRwLockReadGuard<'_, T>> {
        Self::reader(self.data.read())
    }

    // Give a short point overwrite a chance to finish before parking.
    #[inline]
    pub(super) fn point_read(&self) -> LockResult<parking_lot::MappedRwLockReadGuard<'_, T>> {
        match self.data.try_read() {
            Some(data) => Self::reader(data),
            None => self.contended_read(),
        }
    }

    #[cold]
    fn contended_read(&self) -> LockResult<parking_lot::MappedRwLockReadGuard<'_, T>> {
        // A scheduler yield improved contended reads on macOS but hurt
        // Linux tail latency. Elsewhere retain the bounded spin policy.
        let retries = if cfg!(target_os = "macos") { 1 } else { 3 };
        for _ in 0..retries {
            std::hint::spin_loop();
            if let Some(data) = self.data.try_read() {
                return Self::reader(data);
            }
        }
        if cfg!(target_os = "macos") {
            std::thread::yield_now();
        }
        self.read()
    }

    #[inline]
    pub(super) fn try_read(&self) -> TryLockResult<parking_lot::MappedRwLockReadGuard<'_, T>> {
        Ok(Self::reader(
            self.data.try_read().ok_or(TryLockError::WouldBlock)?,
        )?)
    }

    #[inline]
    fn writer(data: RwLockWriteGuard<'_, Aligned<T>>) -> LockResult<Writer<'_, T>> {
        Self::check(
            data.poisoned,
            Writer {
                data,
                panicking: std::thread::panicking(),
            },
        )
    }

    #[inline]
    pub(super) fn write(&self) -> LockResult<Writer<'_, T>> {
        Self::writer(self.data.write())
    }

    #[inline]
    pub(super) fn try_write(&self) -> TryLockResult<Writer<'_, T>> {
        Ok(Self::writer(
            self.data.try_write().ok_or(TryLockError::WouldBlock)?,
        )?)
    }
}

pub(super) struct Writer<'a, T> {
    data: RwLockWriteGuard<'a, Aligned<T>>,
    panicking: bool,
}
impl<T> Drop for Writer<'_, T> {
    fn drop(&mut self) {
        // Publish before releasing the write guard. Readers synchronize via the lock.
        if !self.panicking && std::thread::panicking() {
            self.data.poisoned = true;
        }
    }
}
impl<T> Deref for Writer<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.data.value
    }
}
impl<T> DerefMut for Writer<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        &mut self.data.value
    }
}
