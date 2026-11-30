// Default builds count the permit until the wrapper or native recipient
// releases the reference. With checked native refcounts it has no drop glue.
pub(super) struct ReferencePermit(());

#[cfg(rust_systemd_assume_checked_bus_refcounts)]
impl ReferencePermit {
    #[inline]
    pub(super) fn reserve(_: &'static str) -> crate::Result<Self> {
        Ok(Self(()))
    }
}

#[cfg(not(rust_systemd_assume_checked_bus_refcounts))]
mod accounting {
    use super::ReferencePermit;
    use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

    // Both handle types share a budget because an owned message reference can
    // also hold a bus reference. Leave most of the native unsigned counter range
    // available to libsystemd for references held during dispatch, in queues, etc.
    const LIMIT: usize = 1 << 20;
    static REFERENCES: AtomicUsize = AtomicUsize::new(0);

    impl ReferencePermit {
        pub(in crate::bus) fn reserve(operation: &'static str) -> crate::Result<Self> {
            let mut count = REFERENCES.load(Relaxed);
            while count < LIMIT {
                match REFERENCES.compare_exchange_weak(count, count + 1, Relaxed, Relaxed) {
                    Ok(_) => return Ok(Self(())),
                    Err(current) => count = current,
                }
            }
            Err(crate::Error::from_raw_os_error(libc::EOVERFLOW).with_operation(operation))
        }
    }

    impl Drop for ReferencePermit {
        fn drop(&mut self) {
            REFERENCES.fetch_sub(1, Relaxed);
        }
    }
}

pub(super) fn reference_limit_reached() -> ! {
    panic!("sd-bus reference limit reached");
}

// The same wrapper and transfer token serve both accounting configurations.
macro_rules! guarded_foreign_type {
    ($(#[$doc:meta])* $owned:ident, $borrowed:ident, $transfer:ident, $raw:ty, $add_ref:path, $unref:path) => {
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

            /// Borrows the native pointer for the lifetime of this handle.
            pub fn as_ptr(&self) -> *mut $raw {
                self.raw.as_ptr()
            }

            /// Transfers one owned native reference together with its transfer token.
            /// Keep the token until native code returns ownership or releases the reference.
            pub fn into_raw(self) -> (*mut $raw, $transfer) {
                (self.as_ptr(), $transfer(std::mem::ManuallyDrop::new(self)))
            }

            /// Imports an independently owned native reference.
            /// To recover an exported handle, use its transfer token's `reclaim` method.
            ///
            /// # Panics
            /// At the default Rust reference limit, releases the supplied reference and panics.
            ///
            /// # Safety
            /// The caller must transfer one valid owned reference to this library.
            pub unsafe fn from_ptr(raw: *mut $raw) -> Self {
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

        #[doc = concat!("Tracks an owned native reference exported by [`", stringify!($owned), "::into_raw`].")]
        ///
        /// Dropping or forgetting this token leaves the native reference with its
        /// recipient. In the default configuration its Rust reservation stays charged.
        #[must_use = "keep the token to reclaim ownership or confirm native release"]
        pub struct $transfer(std::mem::ManuallyDrop<$owned>);

        impl $transfer {
            /// Restores the Rust handle without acquiring another native reference.
            ///
            /// # Safety
            /// The caller must own the exported reference again. The native recipient
            /// must have returned it without releasing it or retaining ownership of it.
            pub unsafe fn reclaim(self) -> $owned {
                std::mem::ManuallyDrop::into_inner(self.0)
            }

            /// Confirms that the native recipient released this reference. This returns
            /// capacity when Rust reference accounting is enabled.
            ///
            /// # Safety
            /// Native code must have actually released this specific reference.
            /// Transferring it to another owner or calling an unref that did nothing
            /// leaves the reference outstanding.
            /// Confirming release early can allow a native reference counter to overflow.
            pub unsafe fn released(mut self) {
                // Drop only the permit. Native code has already run the unref.
                unsafe { std::ptr::drop_in_place(&mut self.0._permit) };
            }
        }

        #[cfg(rust_systemd_assume_checked_bus_refcounts)]
        unsafe impl foreign_types::ForeignType for $owned {
            type CType = $raw;
            type Ref = $borrowed;

            unsafe fn from_ptr(raw: *mut $raw) -> Self {
                unsafe { Self::from_ptr(raw) }
            }

            fn as_ptr(&self) -> *mut $raw {
                Self::as_ptr(self)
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
