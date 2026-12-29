// Reserve before calling C. An error or a successful call returning no
// handle drops the permit. Otherwise it lives until after the native unref.
pub(super) struct ReferencePermit(());

// Only for deployments that guarantee checked native counters at runtime.
#[cfg(rust_systemd_assume_checked_bus_refcounts)]
impl ReferencePermit {
    #[inline]
    pub(super) fn reserve(_: &'static str) -> crate::Result<Self> {
        Ok(Self(()))
    }
}

#[cfg(not(rust_systemd_assume_checked_bus_refcounts))]
pub(super) mod accounting {
    use super::ReferencePermit;
    use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

    // Each message reference can also hold a bus reference. Charge both kinds
    // together, even across threads. The two limits combined leave over 93% of
    // a 32-bit unsigned counter for native code and other copies of the crate.
    const LIVE_LIMIT: usize = 1 << 20;
    const EXPORT_LIMIT: usize = 1 << 28;
    static LIVE: AtomicUsize = AtomicUsize::new(0);
    pub(in crate::bus) static EXPORTS: AtomicUsize = AtomicUsize::new(0);

    // Only the counts are shared. The counters never publish object contents.
    fn increment(counter: &AtomicUsize, limit: usize) -> bool {
        let mut count = counter.load(Relaxed);
        while count < limit {
            match counter.compare_exchange_weak(count, count + 1, Relaxed, Relaxed) {
                Ok(_) => return true,
                Err(current) => count = current,
            }
        }
        false
    }

    impl ReferencePermit {
        pub(in crate::bus) fn reserve(operation: &'static str) -> crate::Result<Self> {
            if increment(&LIVE, LIVE_LIMIT) {
                Ok(Self(()))
            } else {
                Err(crate::Error::from_raw_os_error(libc::EOVERFLOW).with_operation(operation))
            }
        }

        pub(in crate::bus) fn export(&self, exports: &AtomicUsize) {
            // Charge the export first. On panic the original handle still drops
            // normally. On success into_ptr forgets it, so return its live slot here.
            assert!(
                increment(exports, EXPORT_LIMIT),
                "sd-bus raw transfer limit reached"
            );
            LIVE.fetch_sub(1, Relaxed);
        }
    }

    impl Drop for ReferencePermit {
        fn drop(&mut self) {
            LIVE.fetch_sub(1, Relaxed);
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use crate::bus::Bus;
        use foreign_types::ForeignType;
        use std::panic::{catch_unwind, AssertUnwindSafe};

        #[test]
        fn exhausted_exports_leave_rust_handles_usable() {
            // Use a local counter so other tests can export concurrently.
            let exports = AtomicUsize::new(EXPORT_LIMIT - 2);
            let mut raw = std::ptr::null_mut();
            // SAFETY: sd_bus_new writes a fresh owned reference on success.
            let bus = unsafe {
                assert!(ffi::bus::sd_bus_new(&mut raw) >= 0);
                Bus::from_ptr(raw)
            };
            // SAFETY: Each export owns one reference. Release the first in C
            // and return the second to Rust. Neither refunds an export.
            unsafe {
                ffi::bus::sd_bus_unref(bus.clone().export(&exports));
                drop(Bus::from_ptr(bus.clone().export(&exports)));
            }
            let panic =
                catch_unwind(AssertUnwindSafe(|| bus.clone().export(&exports))).unwrap_err();
            assert_eq!(
                panic.downcast_ref::<&str>(),
                Some(&"sd-bus raw transfer limit reached")
            );
            assert_eq!(exports.load(Relaxed), EXPORT_LIMIT);
            assert_eq!(bus.clone().as_ptr(), bus.as_ptr());
        }
    }
}

pub(super) fn reference_limit_reached() -> ! {
    panic!("sd-bus reference limit reached");
}

// foreign_type! cannot intercept raw imports or exports. Keep the same
// transparent pointer representation and trait implementations.
macro_rules! guarded_foreign_type {
    ($(#[$doc:meta])* $owned:ident, $borrowed:ident, $raw:ty, $add_ref:path, $unref:path) => {
        $(#[$doc])*
        #[repr(transparent)]
        pub struct $owned {
            raw: std::ptr::NonNull<$raw>,
            _permit: ReferencePermit,
        }

        #[doc = concat!("A borrowed reference to a [`", stringify!($owned), "`].")]
        pub struct $borrowed(foreign_types::Opaque);

        impl $owned {
            // SAFETY: raw must own one native reference covered by permit.
            unsafe fn from_reserved_ptr(raw: *mut $raw, permit: ReferencePermit) -> Self {
                Self {
                    raw: std::ptr::NonNull::new(raw).expect("sd-bus returned a null reference"),
                    _permit: permit,
                }
            }

            // SAFETY: a successful acquire call must write one owned reference.
            unsafe fn acquire(
                operation: &'static str,
                acquire: impl FnOnce(*mut *mut $raw) -> libc::c_int,
            ) -> crate::Result<Self> {
                let permit = ReferencePermit::reserve(operation)?;
                let mut raw = std::ptr::null_mut();
                crate::ffi_result_with_context(acquire(&mut raw), operation)?;
                Ok(unsafe { Self::from_reserved_ptr(raw, permit) })
            }

            #[cfg(not(rust_systemd_assume_checked_bus_refcounts))]
            fn export(self, exports: &std::sync::atomic::AtomicUsize) -> *mut $raw {
                let raw = self.raw.as_ptr();
                self._permit.export(exports);
                std::mem::forget(self);
                raw
            }
        }

        unsafe impl foreign_types::ForeignType for $owned {
            type CType = $raw;
            type Ref = $borrowed;

            fn as_ptr(&self) -> *mut $raw {
                self.raw.as_ptr()
            }

            // Without accounting the trait's default into_ptr transfers ownership.
            #[cfg(not(rust_systemd_assume_checked_bus_refcounts))]
            fn into_ptr(self) -> *mut $raw {
                self.export(&reference::accounting::EXPORTS)
            }

            unsafe fn from_ptr(raw: *mut $raw) -> Self {
                let permit = match ReferencePermit::reserve(concat!(stringify!($owned), "::from_ptr")) {
                    Ok(permit) => permit,
                    Err(_) => {
                        // The caller transferred ownership of this native reference.
                        unsafe { $unref(raw) };
                        reference_limit_reached();
                    }
                };
                unsafe { Self::from_reserved_ptr(raw, permit) }
            }
        }

        unsafe impl foreign_types::ForeignTypeRef for $borrowed {
            type CType = $raw;
        }

        impl Drop for $owned {
            fn drop(&mut self) {
                unsafe { $unref(self.raw.as_ptr()) };
            }
        }

        impl std::ops::Deref for $owned {
            type Target = $borrowed;

            fn deref(&self) -> &Self::Target {
                unsafe { foreign_types::ForeignTypeRef::from_ptr(self.raw.as_ptr()) }
            }
        }

        impl std::ops::DerefMut for $owned {
            fn deref_mut(&mut self) -> &mut Self::Target {
                unsafe { foreign_types::ForeignTypeRef::from_ptr_mut(self.raw.as_ptr()) }
            }
        }

        impl std::borrow::Borrow<$borrowed> for $owned {
            fn borrow(&self) -> &$borrowed {
                self
            }
        }

        impl std::borrow::BorrowMut<$borrowed> for $owned {
            fn borrow_mut(&mut self) -> &mut $borrowed {
                self
            }
        }

        impl AsRef<$borrowed> for $owned {
            fn as_ref(&self) -> &$borrowed {
                self
            }
        }

        impl AsMut<$borrowed> for $owned {
            fn as_mut(&mut self) -> &mut $borrowed {
                self
            }
        }

        impl Clone for $owned {
            fn clone(&self) -> Self {
                self.as_ref().to_owned()
            }
        }

        impl ToOwned for $borrowed {
            type Owned = $owned;

            fn to_owned(&self) -> Self::Owned {
                let permit = ReferencePermit::reserve(stringify!($add_ref))
                    .unwrap_or_else(|_| reference_limit_reached());
                let raw = unsafe { $add_ref(foreign_types::ForeignTypeRef::as_ptr(self)) };
                unsafe { $owned::from_reserved_ptr(raw, permit) }
            }
        }
    };
}

pub(super) use guarded_foreign_type;
