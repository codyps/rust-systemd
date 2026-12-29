//! D-Bus connections and messages.
//!
//! Functions taking object paths, bus names, interface names, or member names
//! accept both the checked types and convertible strings through
//! [`crate::CStrArgument`]. Rust strings, C strings, owned strings, and `Cow`
//! inputs are validated before the native call. Invalid values return an
//! `InvalidInput` error; callers do not need to construct checked wrappers.
//!
//! ```
//! use std::ffi::CString;
//! use systemd::bus::{BusRef, Message};
//!
//! fn request(bus: &mut BusRef) -> systemd::Result<Message> {
//!     bus.new_method_call("org.example.Service", "/org/example/Object",
//!         CString::new("org.example.Interface").unwrap(), "Ping")
//! }
//! ```
//!
//! Checked constructors also accept convertible strings. Their `Cow` result
//! borrows existing C strings and owns converted Rust strings. Use
//! `into_owned()` for storage independent of an input borrow:
//!
//! ```
//! use std::borrow::Cow;
//! use std::ffi::CString;
//! use systemd::bus::{ObjectPath, ObjectPathBuf, BusName, InterfaceName, MemberName};
//! let input = CString::new("/org/example/Object").unwrap();
//! let borrowed = ObjectPath::new(input.as_c_str()).unwrap();
//! assert!(matches!(borrowed, Cow::Borrowed(_)));
//! let stored: ObjectPathBuf = borrowed.into_owned();
//! drop(input);
//! assert_eq!(stored.to_bytes(), b"/org/example/Object");
//! let _ = ObjectPath::new("/org/example/Other").unwrap();
//! let _ = BusName::new("org.example.Service").unwrap();
//! let _ = InterfaceName::new("org.example.Interface").unwrap();
//! let _ = MemberName::new("Ping").unwrap();
//! assert!(ObjectPath::new("invalid path").is_err());
//! ```
//!
//! A borrowed checked value cannot outlive its input:
//!
//! ```compile_fail
//! use std::{borrow::Cow, ffi::CString};
//! use systemd::bus::ObjectPath;
//! fn escape() -> Cow<'static, ObjectPath> {
//!     let input = CString::new("/org/example/Object").unwrap();
//!     ObjectPath::new(input.as_c_str()).unwrap()
//! }
//! ```

//! # Owned reference limit
//!
//! By default, [`Bus`](crate::bus::Bus) and [`Message`](crate::bus::Message) share a limit
//! of 1,048,576 owned references across all threads using this instance of
//! the crate. An owned message reference can also hold a native bus reference.
//! Fallible operations that acquire an owned reference return `EOVERFLOW`
//! when the limit is reached. This includes processing a bus or making a
//! synchronous call, which reserve room for a possible returned message.
//! [`Clone::clone`] and [`ToOwned::to_owned`] panic at the limit.
//!
//! Forgetting a handle keeps its reservation. Raw imports via
//! [`foreign_types::ForeignType::from_ptr`] consume a new reservation and
//! panic after releasing the supplied reference if the limit is reached.
//!
//! [`foreign_types::ForeignType::into_ptr`] has a separate lifetime limit of
//! 268,435,456 exports per crate instance, shared by both types. Further
//! exports panic and drop the consumed handle. Ordinary Rust acquisitions
//! still work within the live limit. Rust cannot observe native releases
//! or identify reimports, so neither refunds a transfer. Borrow with
//! `as_ptr()` when possible.
//!
//! These limits only bound references acquired through this crate instance.
//! They apply even on patched libraries unless the packager compiles this
//! crate with `--cfg rust_systemd_assume_checked_bus_refcounts`. This removes
//! both counters and leaves overflow handling to the native library, which
//! may abort. The packager must guarantee that every runtime library,
//! including replacements, has the [native overflow checks](https://github.com/systemd/systemd/commit/454a9cab0ab7f6f76823aab48d1bfae60643b797)
//! from libsystemd 263 or equivalent protection for all bus and message
//! references. Otherwise safe Rust code can cause a use-after-free.

// Persistent issues:
//
//  - callbacks trigger allocation
//    The underlying systemd calls which add callbacks perform allocation internally (they allocate
//    a `slot`). We add our own `Box` allocation. This currently isn't exposed to users of the
//    methods: they pass a `Fn`, not a `Box<Fn>`.
//
//    In some cases, this restriction is probably not necessary, but it's unclear how to handle.
//
//  - very easy to create multiple mutable references to the same data
//    The messages, slots, bus, etc all have methods to obtain the other end of the "link".
//    Messages can get the bus they're attached to. They're then able to upgrade their ref to a
//    owned reference, and can then use that owned reference as mutable.
//
//    We may just need to restrict the ability to adjust ownership and obtain references to less
//    than what is possible with sd-bus directly.

//use enumflags2_derive::EnumFlags;
use crate::ffi_result_with_context as ffi_result;
use crate::CStrArgument;
use ffi::{c_char, c_int, c_void, pid_t};
use foreign_types::ForeignTypeRef;
use reference::{guarded_foreign_type, reference_limit_reached, ReferencePermit};
use std::borrow::Cow;
use std::ffi::CStr;
use std::fmt;
use std::marker::PhantomData;
use std::mem::{forget, MaybeUninit};
use std::ops::Deref;
use std::os::unix::io::AsRawFd;
use std::ptr;
use std::result;
use std::time::Duration;

use super::usec_from_duration;
use utf8_cstr::Utf8CStr;

mod names;
mod reference;
pub mod types;
pub use self::names::{BusNameBuf, InterfaceNameBuf, MemberNameBuf, ObjectPathBuf};
mod vtable;
pub use self::vtable::{Vtable, VtableFlags};

macro_rules! name_argument {
    ($($ty:ty),+) => {$(
        impl<'a> CStrArgument<'a> for &'a $ty {
            fn try_into_cstr(self) -> crate::Result<std::borrow::Cow<'a, CStr>> {
                Ok(std::borrow::Cow::Borrowed(self))
            }
        }
    )+};
}
name_argument!(ObjectPath, InterfaceName, BusName, MemberName);

fn invalid_argument(error: impl fmt::Display) -> crate::Error {
    crate::Error::new(std::io::ErrorKind::InvalidInput, error.to_string())
        .with_operation("validate D-Bus argument")
}

/**
 * Result type for dbus calls that contains errors returned by remote services (and local errors as
 * well).
 *
 * For functions that can pass over dbus, sd-bus provides detailed error information for all
 * failures, including those cause by bus failures (not necessarily errors sent by the called
 * method).
 *
 * To clarify: getting this error does not necessarily mean it comes from a remote service. It
 * might be a local failure (resource exhaustion, programmer error, service unreachable) as well.
 */
pub type Result<T> = result::Result<T, Error>;

fn validate_c_string(bytes: &[u8]) -> crate::Result<()> {
    CStr::from_bytes_with_nul(bytes).map(|_| ()).map_err(|_| {
        invalid_argument("Expected exactly one trailing NUL byte and no interior NUL bytes")
    })
}

/**
 * A wrapper which promises it always holds a valid dbus object path
 *
 * Requirements (from dbus spec 0.26):
 *
 * - path must begin with ASCII '/' and consist of elements separated by slash characters
 * - each element must only contain the ASCII characters '[A-Z][a-z][0-9]_'
 * - No element may be the empty string
 * - Multiple '/' characters may not occur in sequence
 * - A trailing '/' character is not allowed unless the path is the root path
 * - Further, sd-bus additionally requires nul ('\0') termination of paths.
 */
#[derive(Debug)]
#[repr(transparent)]
pub struct ObjectPath {
    inner: CStr,
}

impl ObjectPath {
    /**
     * Create a path reference from a u8 slice. Performs all checking needed to ensure requirements
     * are met.
     */
    /// Invalid syntax or NUL termination returns an `InvalidInput` error.
    pub fn from_bytes(b: &[u8]) -> crate::Result<&ObjectPath> {
        Self::validate_bytes(b).map_err(|error| {
            error
                .with_operation("ObjectPath::from_bytes")
                .with_argument("value")
        })
    }

    fn validate_bytes(b: &[u8]) -> crate::Result<&ObjectPath> {
        if b.is_empty() {
            return Err(invalid_argument(
                "Path must have at least 1 character ('/')",
            ));
        }
        validate_c_string(b)?;

        if b[0] != b'/' {
            return Err(invalid_argument("Path must begin with '/'"));
        }

        for w in b.windows(2) {
            let prev = w[0];
            let c = w[1];

            match c {
                b'/' => {
                    if prev == b'/' {
                        return Err(invalid_argument(
                            "Path must not have 2 '/' next to each other",
                        ));
                    }
                }
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'_' => {
                    // Ok
                }
                b'\0' => {
                    if prev == b'/' && b.len() != 2 {
                        return Err(invalid_argument(
                            "Path must not end in '/' unless it is the root path",
                        ));
                    }

                    return Ok(unsafe { ObjectPath::from_bytes_unchecked(b) });
                }
                _ => {
                    return Err(invalid_argument(
                        "Invalid character in path, only '[A-Z][a-z][0-9]_/' allowed",
                    ));
                }
            }
        }

        Err(invalid_argument(
            "Path must be terminated in a '\\0' byte (for use by sd-bus)",
        ))
    }

    /// # Safety
    ///
    /// - `b` must be nul (`'\0'`) terminated
    /// - `b` must be a valid object path string
    #[inline]
    pub unsafe fn from_bytes_unchecked(b: &[u8]) -> &ObjectPath {
        &*(b as *const [u8] as *const ObjectPath)
    }

    /// # Safety
    ///
    /// - `b` must have a lifetime of at least `'b`
    /// - `b` must be nul (`'\0'`) terminated
    /// - `b` must be a valid object path string
    #[inline]
    pub unsafe fn from_ptr_unchecked<'b>(b: *const c_char) -> &'b ObjectPath {
        Self::from_bytes_unchecked(CStr::from_ptr(b).to_bytes_with_nul())
    }
}

impl Deref for ObjectPath {
    type Target = CStr;
    #[inline]
    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

#[test]
fn t_path() {
    ObjectPath::from_bytes(b"/\0").unwrap();
    ObjectPath::from_bytes(b"\0").err().unwrap();
    ObjectPath::from_bytes(b"/").err().unwrap();
    ObjectPath::from_bytes(b"/h\0").unwrap();
    ObjectPath::from_bytes(b"/hello\0").unwrap();
    ObjectPath::from_bytes(b"/hello/\0").err().unwrap();
    ObjectPath::from_bytes(b"/hello/goodbye/013/4/HA\0").unwrap();
    ObjectPath::from_bytes(b"/hello/goodbye/013/4?/HA\0")
        .err()
        .unwrap();
}

/**
 * A wrapper which promises it always holds a validated dbus interface name
 */
#[derive(Debug)]
#[repr(transparent)]
pub struct InterfaceName {
    inner: CStr,
}

impl InterfaceName {
    /**
     * Create a interface name reference from a u8 slice.
     *
     * Users should be careful to ensure all the following
     * requirements are met:
     *
     * dbus spec 0.26 requires:
     *  composed of 1 or more elements separated by a period ('.') character.
     *  Elements contain at least 1 character
     *  Elements must contain only the ASCII characters '[A-Z][a-z][0-9]_' and must not begin with
     *    a digit
     *  Interface names must contain at least one '.' character (and thus at least 2 elements)
     *  Interface names must not being with a '.' character
     * sd-bus additionally requires nul ('\0') termination of the interface name.
     */
    /// Invalid syntax or NUL termination returns an `InvalidInput` error.
    pub fn from_bytes(b: &[u8]) -> crate::Result<&InterfaceName> {
        Self::validate_bytes(b).map_err(|error| {
            error
                .with_operation("InterfaceName::from_bytes")
                .with_argument("value")
        })
    }

    fn validate_bytes(b: &[u8]) -> crate::Result<&InterfaceName> {
        if b.is_empty() {
            return Err(invalid_argument("Name must have more than 0 characters"));
        }
        if b.len() > 256 {
            return Err(invalid_argument("Must not exceed 255 characters"));
        }
        validate_c_string(b)?;

        match b[0] {
            b'.' => return Err(invalid_argument("Name must not begin with '.'")),
            b'A'..=b'Z' | b'a'..=b'z' | b'_' => {
                // Ok
            }
            _ => return Err(invalid_argument("Name must only begin with '[A-Z][a-z]_'")),
        }

        let mut periods = 0;
        for w in b.windows(2) {
            let prev = w[0];
            let c = w[1];
            match c {
                b'.' => {
                    if prev == b'.' {
                        return Err(invalid_argument(
                            "Name must not have 2 '.' next to each other",
                        ));
                    }

                    periods += 1;
                }
                b'A'..=b'Z' | b'a'..=b'z' | b'_' => {
                    // Ok
                }
                b'0'..=b'9' => {
                    if prev == b'.' {
                        return Err(invalid_argument("Name element must not start with '[0-9]'"));
                    }
                    // otherwise, Ok
                }
                b'\0' => {
                    if prev == b'.' && b.len() != 1 {
                        return Err(invalid_argument("Name must not end in '.'"));
                    }

                    if periods < 1 {
                        return Err(invalid_argument("Name must have at least 2 elements"));
                    }
                    return Ok(unsafe { InterfaceName::from_bytes_unchecked(b) });
                }
                _ => {
                    return Err(invalid_argument(
                        "Invalid character in interface name, only '[A-Z][a-z][0-9]_\\.' \
                                allowed",
                    ));
                }
            }
        }

        Err(invalid_argument(
            "Name must be terminated in a '\\0' byte (for use by sd-bus)",
        ))
    }

    /// # Safety
    ///
    ///  - `b` must be a nul terminated string
    ///  - `b` must contain a valid interface string
    #[inline]
    pub unsafe fn from_bytes_unchecked(b: &[u8]) -> &InterfaceName {
        &*(b as *const [u8] as *const InterfaceName)
    }

    /// # Safety
    ///
    ///  - `b` must have a lifetime of at least `'a`
    ///  - `b` must be a nul terminated string
    ///  - `b` must contain a valid interface string
    #[inline]
    pub unsafe fn from_ptr_unchecked<'a>(b: *const c_char) -> &'a Self {
        Self::from_bytes_unchecked(CStr::from_ptr(b).to_bytes_with_nul())
    }
}

impl Deref for InterfaceName {
    type Target = CStr;
    #[inline]
    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

#[test]
fn t_interface() {
    InterfaceName::from_bytes(b"12\0").err().unwrap();
    InterfaceName::from_bytes(b"a\0").err().unwrap();
    InterfaceName::from_bytes(b"a.b\0").unwrap();
    InterfaceName::from_bytes(b"a.b.3\0").err().unwrap();
    InterfaceName::from_bytes(b"A.Z.xar.yfds.d3490\0").unwrap();
    InterfaceName::from_bytes(b"a.b.c\0").unwrap();
    InterfaceName::from_bytes(b"a.b.c?\0").err().unwrap();
}

#[derive(Debug)]
#[repr(transparent)]
pub struct BusName {
    inner: CStr,
}

impl BusName {
    /**
     * Create a bus name reference from a u8 slice.
     *
     * Users should be careful to ensure all the following
     * requirements are met:
     *
     * dbus spec 0.26 requires:
     *  unique names start with a ':'. well-known names do not.
     *  composed of one or more elements separated by a period '.'
     *  all elements must be at least 1 character
     *  elements can contain only the ASCII characters '[A-Z][a-z][0-9]_-'.
     *  elements part of a unique name may begin with a digit. elements in all other bus names must
     *    not begin with a digit.
     *  must contain at least 1 '.', and thus at least 2 elements
     *  must not begin with '.'
     *  must be less than the maximum name length (255)
     *
     * sd-bus additionally requires nul ('\0') termination of the bus name.
     */
    /// Invalid syntax or NUL termination returns an `InvalidInput` error.
    pub fn from_bytes(b: &[u8]) -> crate::Result<&Self> {
        Self::validate_bytes(b).map_err(|error| {
            error
                .with_operation("BusName::from_bytes")
                .with_argument("value")
        })
    }

    fn validate_bytes(b: &[u8]) -> crate::Result<&Self> {
        if b.is_empty() {
            return Err(invalid_argument("Name must have more than 0 characters"));
        }

        if b.len() > 256 {
            return Err(invalid_argument("Must be shorter than 255 characters"));
        }
        validate_c_string(b)?;

        let mut is_unique = false;
        match b[0] {
            b'.' => return Err(invalid_argument("Name must not begin with '.'")),
            b'A'..=b'Z' | b'a'..=b'z' | b'_' | b'-' => {
                // Ok
            }
            b':' => {
                is_unique = true; /* Ok */
            }
            _ => return Err(invalid_argument("Name must only begin with '[A-Z][a-z]_'")),
        }

        let mut periods = 0;
        for w in b.windows(2) {
            let prev = w[0];
            let c = w[1];
            match c {
                b'.' => {
                    if prev == b'.' || prev == b':' {
                        return Err(invalid_argument("Elements may not be empty"));
                    }

                    periods += 1;
                }
                b'A'..=b'Z' | b'a'..=b'z' | b'_' | b'-' => {
                    // Ok
                }
                b'0'..=b'9' => {
                    if prev == b'.' && !is_unique {
                        return Err(invalid_argument("Name element must not start with '[0-9]'"));
                    }
                    // otherwise, Ok
                }
                b'\0' => {
                    if prev == b'.' && b.len() != 1 {
                        return Err(invalid_argument("Name must not end in '.'"));
                    }

                    if periods < 1 {
                        return Err(invalid_argument("Name must have at least 2 elements"));
                    }
                    return Ok(unsafe { BusName::from_bytes_unchecked(b) });
                }
                _ => {
                    return Err(invalid_argument(
                        "Invalid character in bus name, only '[A-Z][a-z][0-9]_\\.' allowed",
                    ));
                }
            }
        }

        Err(invalid_argument(
            "Name must be terminated in a '\\0' byte (for use by sd-bus)",
        ))
    }

    /// # Safety
    ///
    /// - `b` must be nul (`'\0'`) terminated
    /// - `b` must be a valid bus name string
    #[inline]
    pub unsafe fn from_bytes_unchecked(b: &[u8]) -> &Self {
        &*(b as *const [u8] as *const BusName)
    }

    /// # Safety
    ///
    /// - `b` must have a lifetime of at least `'a`
    /// - `b` must be nul (`'\0'`) terminated
    /// - `b` must be a valid bus name string
    #[inline]
    pub unsafe fn from_ptr_unchecked<'a>(b: *const c_char) -> &'a Self {
        Self::from_bytes_unchecked(CStr::from_ptr(b).to_bytes_with_nul())
    }
}

impl Deref for BusName {
    type Target = CStr;
    #[inline]
    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

#[test]
fn t_busname() {
    BusName::from_bytes(b"a.b\0").unwrap();
    BusName::from_bytes(b"a.b").err().unwrap();
    BusName::from_bytes(b"a\0").err().unwrap();
    BusName::from_bytes(b"a.b?\0").err().unwrap();
    BusName::from_bytes(b"a.b-c.a0\0").unwrap();
    BusName::from_bytes(b"a.b-c.0a\0").err().unwrap();
    BusName::from_bytes(b":a.b-c\0").unwrap();
    BusName::from_bytes(b":a.b-c.1\0").unwrap();
}

#[derive(Debug)]
#[repr(transparent)]
pub struct MemberName {
    inner: CStr,
}

impl MemberName {
    /**
     * Create a member name reference from a u8 slice.
     *
     * Users should be careful to ensure all the following
     * requirements are met:
     *
     * dbus spec 0.26 requires:
     *  must only contain the ASCII characters '[A-Z][a-z][0-9]_' and may not begin with a digit
     *  must not contain the '.' character
     *  must not exceed the maximum name length (255)
     *  must be at least 1 byte in length
     *
     * sd-bus additionally requires nul ('\0') termination of the bus name.
     */
    /// Invalid syntax or NUL termination returns an `InvalidInput` error.
    pub fn from_bytes(b: &[u8]) -> crate::Result<&Self> {
        Self::validate_bytes(b).map_err(|error| {
            error
                .with_operation("MemberName::from_bytes")
                .with_argument("value")
        })
    }

    fn validate_bytes(b: &[u8]) -> crate::Result<&Self> {
        if b.len() < 2 {
            return Err(invalid_argument("Name must have more than 0 characters"));
        }

        if b.len() > 256 {
            return Err(invalid_argument("Must be shorter than 255 characters"));
        }
        validate_c_string(b)?;

        match b[0] {
            b'A'..=b'Z' | b'a'..=b'z' | b'_' => {
                // Ok
            }
            _ => return Err(invalid_argument("Must begin with '[A-Z][a-z]_'")),
        }

        for c in b {
            match *c {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'_' => {
                    // Ok
                }
                b'\0' => return Ok(unsafe { Self::from_bytes_unchecked(b) }),
                _ => {
                    return Err(invalid_argument(
                        "Invalid character in member name, only '[A-Z][a-z][0-9]_' allowed",
                    ));
                }
            }
        }

        Err(invalid_argument(
            "Name must be terminated in a '\\0' byte (for use by sd-bus)",
        ))
    }

    /// # Safety
    ///
    /// `b` must be exactly one NUL-terminated, valid D-Bus member name.
    #[inline]
    pub unsafe fn from_bytes_unchecked(b: &[u8]) -> &Self {
        &*(b as *const [u8] as *const MemberName)
    }

    /// # Safety
    ///
    /// `b` must point to a valid NUL-terminated D-Bus member name, with
    /// lifetime at least `'a`.
    #[inline]
    pub unsafe fn from_ptr_unchecked<'a>(b: *const c_char) -> &'a Self {
        Self::from_bytes_unchecked(CStr::from_ptr(b).to_bytes_with_nul())
    }
}

impl Deref for MemberName {
    type Target = CStr;
    #[inline]
    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

#[test]
fn t_member_name() {
    MemberName::from_bytes(b"abc13\0").unwrap();
    MemberName::from_bytes(b"abc.13\0").err().unwrap();
    MemberName::from_bytes(b"1234abc\0").err().unwrap();
    MemberName::from_bytes(b"abc").err().unwrap();
    MemberName::from_bytes(b"\0").err().unwrap();
    MemberName::from_bytes(b"a\0").unwrap();
}

/*
/// Representation of a callback that may occur in the future.
///
/// XXX: when does fiddling with these cause callbacks to get de-registered. Do they ever get
/// de-registered?
struct Slot {
    raw: *mut ffi::sd_bus_slot,
}

struct SlotRef
    _inner: ffi::sd_bus_slot,
}

impl Slot {


}
*/

/*
/// These correspond to the flags passed to [`sd_bus_request_name()`]
///
/// [`sd_bus_request_name`]: https://www.freedesktop.org/software/systemd/man/sd_bus_request_name.html
#[derive(EnumFlags,Copy,Clone,Debug,PartialEq,Eq)]
#[repr(u64)]
pub enum NameFlags {
    /// After acquiring the name successfully, permit other peers to take over the name when they
    /// try to acquire it with `ReplaceExisting`.
    // XXX: add dbus meaning
    AllowReplacement = 1<<0,

    /// Take over the name if it is already acquired by another peer, and that other peer has
    /// permitted takeover by setting `AllowReplacement` when acquiring it.
    // XXX: add dbus meaning
    ReplaceExisting = 1<<1,

    /// Queue the acquisition of the name when the name is already taken.
    Queue = 1<<2,
}
*/

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
#[repr(u8)]
pub enum MessageType {
    MethodCall,
    MethodReturn,
    MethodError,
    Signal,
}

/// Container kinds accepted by libsystemd's open/enter container APIs.
/// Structs and dictionary entries use `r` and `e` here; their signatures use
/// parentheses and braces respectively.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum ContainerType {
    Array = b'a',
    Variant = b'v',
    Struct = b'r',
    DictEntry = b'e',
}

impl MessageType {
    pub fn from_raw(raw: u8) -> Self {
        match raw as c_int {
            ffi::bus::SD_BUS_MESSAGE_METHOD_CALL => MessageType::MethodCall,
            ffi::bus::SD_BUS_MESSAGE_METHOD_RETURN => MessageType::MethodReturn,
            ffi::bus::SD_BUS_MESSAGE_METHOD_ERROR => MessageType::MethodError,
            ffi::bus::SD_BUS_MESSAGE_SIGNAL => MessageType::Signal,
            _ => panic!(),
        }
    }
}

/*
impl enumflags2::BitFlags<NameFlags> {
    fn as_raw(&self) -> u64 {
        let mut v = 0;
        for f in self.iter() {
            match f {
                NameFlags::AllowReplacement => { v |= ffi::SD_BUS_NAME_ALLOW_REPLACEMENT },
                NameFlags::ReplaceExisting  => { v |= ffi::SD_BUS_NAME_REPLACE_EXISTING },
                NameFlags::Queue => { v |= ffi::SD_BUS_NAME_QUEUE },
            }
        }
    }
}
*/

// TODO: consider providing a duplicate of this that promises it contains an error
// We need this more general one for writing more direct interfaces into sd-bus, but most user code
// will only encounter an error that is correctly populated by sd-bus itself.
#[repr(C)]
pub struct RawError {
    inner: ffi::bus::sd_bus_error,
}

impl RawError {
    /// # Safety
    ///
    /// `ptr` must point to an initialized `sd_bus_error` for at least `'a`.
    /// Non-null embedded pointers must remain valid NUL-terminated UTF-8 strings
    /// for that lifetime; the name must be a valid D-Bus error name. The native
    /// owner must not free or change the error while this view is borrowed.
    pub unsafe fn from_ptr<'a>(ptr: *const ffi::bus::sd_bus_error) -> &'a Self {
        // this is incredibly questionable: we're casting it through to a wrapper struct. It's
        // unclear if we're providing everything necessary for this to work right.
        //
        // This probably indicates we should get rid of the concrete/cached `Error` as we can't
        // make this into an `Error` without coping it.
        &*(ptr as *const _ as *const RawError)
    }
}

pub struct Error {
    raw: RawError,
    name_len: usize,
    message_len: usize,
}

impl Error {
    /// # Safety
    ///
    /// - `raw` must be populated with valid pointers, is it is if returned by another sd_bus api.
    unsafe fn from_raw(mut raw: RawError) -> Error {
        // libsystemd takes errno messages from strerror_r, which uses the
        // encoding of the current locale.
        if !raw.inner.message.is_null() {
            if let Cow::Owned(message) = CStr::from_ptr(raw.inner.message).to_string_lossy() {
                let message = message + "\0";
                raw = RawError::with(
                    Utf8CStr::from_ptr_unchecked(raw.inner.name),
                    Utf8CStr::from_bytes(message.as_bytes()).ok(),
                );
            }
        }
        let n = CStr::from_ptr(raw.inner.name).to_bytes_with_nul().len();
        let m = if raw.inner.message.is_null() {
            0
        } else {
            CStr::from_ptr(raw.inner.message).to_bytes_with_nul().len()
        };

        Error {
            raw,
            name_len: n,
            message_len: m,
        }
    }

    /// Construct a D-Bus error. Invalid strings return `InvalidInput`.
    /// For an absent message, pass `None::<&str>`.
    ///
    /// ```
    /// use std::ffi::CString;
    /// use systemd::bus::Error;
    /// let error = Error::new(CString::new("org.example.Failure").unwrap(),
    ///                        Some(String::from("details"))).unwrap();
    /// assert_eq!(error.message().unwrap().as_bytes(), b"details");
    /// let _ = Error::new("org.example.Failure", None::<&str>).unwrap();
    /// ```
    pub fn new<'a>(
        name: impl CStrArgument<'a>,
        message: Option<impl CStrArgument<'a>>,
    ) -> crate::Result<Error> {
        let name = name
            .try_into_cstr()
            .map_err(|error| error.with_argument("name"))?;
        InterfaceName::from_bytes(name.to_bytes_with_nul())
            .map_err(|error| error.with_argument("name"))?;
        let message = message
            .map(|m| {
                m.try_into_cstr()
                    .map_err(|error| error.with_argument("message"))
            })
            .transpose()?;
        let name = Utf8CStr::from_bytes(name.to_bytes_with_nul())
            .map_err(|_| invalid_argument("D-Bus error strings must be UTF-8"))?;
        let message = message
            .as_ref()
            .map(|m| Utf8CStr::from_bytes(m.to_bytes_with_nul()))
            .transpose()
            .map_err(|_| invalid_argument("D-Bus error strings must be UTF-8"))?;
        let v = RawError::with(name, message);
        // SAFETY: sd_bus_error_set supplies valid error storage, including its
        // static NoMemory fallback if allocation fails. Cache the actual native
        // lengths, which can differ from the caller's strings in that case.
        Ok(unsafe { Self::from_raw(v) })
    }

    pub fn name(&self) -> &Utf8CStr {
        unsafe { Utf8CStr::from_raw_parts(self.raw.inner.name, self.name_len) }
    }

    pub fn message(&self) -> Option<&Utf8CStr> {
        let p = self.raw.inner.message;
        if p.is_null() {
            None
        } else {
            Some(unsafe { Utf8CStr::from_raw_parts(self.raw.inner.message, self.message_len) })
        }
    }

    fn as_ptr(&self) -> *const ffi::bus::sd_bus_error {
        self.raw.as_ptr()
    }

    unsafe fn move_into(self, dest: *mut ffi::bus::sd_bus_error) {
        let x = ::std::ptr::read(&self.raw.inner);
        forget(self);
        *dest = x;
    }
}

impl From<std::io::Error> for Error {
    fn from(error: std::io::Error) -> Self {
        let mut raw = RawError::default();
        // Preserve native errno errors; other I/O errors become a generic D-Bus
        // failure. sd_bus_error_set_errno also supplies its allocation fallback.
        unsafe {
            ffi::bus::sd_bus_error_set_errno(
                raw.as_mut_ptr(),
                error
                    .raw_os_error()
                    .filter(|code| *code > 0)
                    .unwrap_or(libc::EIO),
            );
            Self::from_raw(raw)
        }
    }
}

impl From<crate::Error> for Error {
    fn from(error: crate::Error) -> Self {
        let mut raw = RawError::default();
        let errno = error
            .raw_os_error()
            .filter(|code| *code > 0)
            .unwrap_or(libc::EIO);
        // D-Bus messages are C strings; escape embedded NULs in custom diagnostics.
        let message = std::ffi::CString::new(error.to_string().replace('\0', "\\0")).unwrap();
        // SAFETY: raw is initialized and empty. The fixed format consumes one live C string,
        // which libsystemd copies. Native allocation failure supplies a valid fallback error.
        unsafe {
            ffi::bus::sd_bus_error_set_errnof(
                raw.as_mut_ptr(),
                errno,
                b"%s\0".as_ptr().cast(),
                message.as_ptr(),
            );
            Self::from_raw(raw)
        }
    }
}

impl ::std::error::Error for Error {
    fn description(&self) -> &str {
        match self.message() {
            Some(m) => m.as_ref(),
            None => self.name().as_ref(),
        }
    }
}

impl fmt::Debug for Error {
    fn fmt(&self, fmt: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt.debug_struct("Error")
            .field("name", &self.name())
            .field("message", &self.message())
            .field("need_free", &self.raw.inner.need_free)
            .finish()
    }
}

// TODO: make this display nicer
impl fmt::Display for Error {
    fn fmt(&self, fmt: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.message() {
            Some(m) => write!(fmt, "Dbus Error: {}: {}", self.name(), m),
            None => write!(fmt, "Dbus Error: {}", self.name()),
        }
    }
}

impl Default for RawError {
    #[inline]
    fn default() -> Self {
        RawError {
            inner: ffi::bus::sd_bus_error {
                name: ptr::null(),
                message: ptr::null(),
                need_free: 0,
            },
        }
    }
}

impl RawError {
    /// Take ownership of a native error. Dropping this wrapper calls
    /// `sd_bus_error_free`; it does not copy or validate the embedded pointers.
    ///
    /// # Safety
    ///
    /// `inner` must be an initialized `sd_bus_error`. Non-null name and message
    /// pointers must refer to valid NUL-terminated UTF-8 strings for this
    /// wrapper's entire lifetime, and a non-null name must be a valid D-Bus error
    /// name. Owned storage must be compatible with `sd_bus_error_free` and must
    /// not be freed elsewhere after this transfer. Non-owning strings must
    /// remain live for the wrapper's lifetime; copying their pointers does not
    /// extend their lifetime.
    ///
    /// ```
    /// use systemd::bus::RawError;
    /// let native = libsystemd_sys::bus::sd_bus_error {
    ///     name: std::ptr::null(), message: std::ptr::null(), need_free: 0,
    /// };
    /// // SAFETY: this is an initialized, empty error with no owned storage.
    /// let error = unsafe { RawError::from_raw(native) };
    /// assert!(error.name().is_none());
    /// ```
    ///
    /// Taking ownership requires an explicit unsafe block:
    ///
    /// ```compile_fail
    /// use systemd::bus::RawError;
    /// let native = libsystemd_sys::bus::sd_bus_error {
    ///     name: std::ptr::null(), message: std::ptr::null(), need_free: 0,
    /// };
    /// let error = RawError::from_raw(native);
    /// ```
    ///
    /// The unchecked native value cannot enter through a safe conversion either:
    ///
    /// ```compile_fail
    /// use systemd::bus::RawError;
    /// let native = libsystemd_sys::bus::sd_bus_error {
    ///     name: std::ptr::null(), message: std::ptr::null(), need_free: 0,
    /// };
    /// let error = RawError::from(native);
    /// ```
    pub unsafe fn from_raw(inner: ffi::bus::sd_bus_error) -> Self {
        Self { inner }
    }

    #[inline]
    fn new() -> Self {
        Default::default()
    }

    fn into_result(self) -> Result<()> {
        if self.is_set() {
            Err(unsafe { Error::from_raw(self) })
        } else {
            Ok(())
        }
    }

    fn with(name: &Utf8CStr, message: Option<&Utf8CStr>) -> Self {
        let mut v: Self = Default::default();
        v.set(name, message);
        v
    }

    // XXX: if error is already set, this will not update the error
    // WARNING: using error_set causes strlen() usage even though we already have the lengths
    fn set(&mut self, name: &Utf8CStr, message: Option<&Utf8CStr>) {
        /* return value of sd_bus_error_set is calculated based on name, which we don't care about
         * */
        unsafe {
            ffi::bus::sd_bus_error_set(
                &mut self.inner,
                name.as_ptr(),
                message.map_or(ptr::null(), |x| x.as_ptr()),
            );
        }
    }

    #[inline]
    fn is_set(&self) -> bool {
        !self.inner.name.is_null()
    }

    #[inline]
    fn as_mut_ptr(&mut self) -> *mut ffi::bus::sd_bus_error {
        &mut self.inner
    }

    #[inline]
    fn as_ptr(&self) -> *const ffi::bus::sd_bus_error {
        &self.inner
    }

    // XXX: watch out! this method is doing strlen() on every single call to properly construct the
    // reference. Consider caching length info somewhere.
    #[inline]
    pub fn name(&self) -> Option<&InterfaceName> {
        if self.is_set() {
            Some(unsafe { InterfaceName::from_ptr_unchecked(self.inner.name) })
        } else {
            None
        }
    }

    // XXX: watch out! this method is doing strlen() on every single call to properly construct the
    // reference. Consider caching length info somewhere.
    #[inline]
    pub fn message(&self) -> Option<&Utf8CStr> {
        if self.inner.message.is_null() {
            None
        } else {
            Some(unsafe { Utf8CStr::from_ptr_unchecked(self.inner.message) })
        }
    }

    // TODO: check if the ffi function can fail, and if so in what way
    #[allow(dead_code)]
    #[inline]
    pub fn errno(&self) -> Option<c_int> {
        if self.is_set() {
            Some(unsafe { ffi::bus::sd_bus_error_get_errno(self.as_ptr()) })
        } else {
            None
        }
    }
}

impl Drop for RawError {
    #[inline]
    fn drop(&mut self) {
        unsafe { ffi::bus::sd_bus_error_free(&mut self.inner) };
    }
}

impl Clone for RawError {
    #[inline]
    fn clone(&self) -> RawError {
        let mut e = Self::new();
        // SAFETY: sd_bus_error_copy requires an initialized, empty destination.
        // Copying an unset source leaves that destination unchanged.
        unsafe { ffi::bus::sd_bus_error_copy(e.as_mut_ptr(), &self.inner) };
        e
    }
}

impl fmt::Debug for RawError {
    fn fmt(&self, fmt: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt.debug_struct("RawError")
            .field("name", &self.name())
            .field("message", &self.message())
            .field("need_free", &self.inner.need_free)
            .finish()
    }
}

// TODO: make this display nicer
impl fmt::Display for RawError {
    fn fmt(&self, fmt: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt.debug_struct("RawError")
            .field("name", &self.name())
            .field("message", &self.message())
            .field("need_free", &self.inner.need_free)
            .finish()
    }
}

#[test]
fn t_raw_error() {
    let name = Utf8CStr::from_bytes(b"name\0").unwrap();
    let message = Utf8CStr::from_bytes(b"error\0").unwrap();
    RawError::new().set(name, Some(message))
}

#[test]
fn error_message_from_other_encodings_is_utf8() {
    // SAFETY: both strings are static and NUL-terminated, and need_free=0 keeps
    // libsystemd from freeing them.
    let error = unsafe {
        Error::from_raw(RawError::from_raw(ffi::bus::sd_bus_error {
            name: b"org.example.Failure\0".as_ptr().cast(),
            message: b"F\xf6rbindelsen\0".as_ptr().cast(),
            need_free: 0,
        }))
    };
    assert_eq!(error.name().as_bytes(), b"org.example.Failure");
    let message: &str = error.message().unwrap().as_ref();
    assert_eq!(message, "F\u{fffd}rbindelsen");
}

#[test]
fn raw_error_clone_initializes_storage() {
    let empty = RawError::default().clone();
    assert!(empty.name().is_none());
    assert!(empty.message().is_none());
    let name = Utf8CStr::from_bytes(b"org.example.TestError\0").unwrap();
    let message = Utf8CStr::from_bytes(b"distinct error message\0").unwrap();
    for message in [Some(message), None] {
        let original = RawError::with(name, message);
        let copy = original.clone();
        drop(original);
        assert_eq!(copy.name().unwrap().as_ref().to_bytes(), name.as_bytes());
        assert_eq!(copy.message(), message);
    }
}

/* XXX: fixme: return code does have meaning! */
// SAFETY: libsystemd supplies a live message, userdata pointing to F retained by
// its current slot, and an initialized writable error output.
unsafe extern "C" fn raw_message_handler<F>(
    msg: *mut ffi::bus::sd_bus_message,
    userdata: *mut c_void,
    ret_error: *mut ffi::bus::sd_bus_error,
) -> c_int
where
    F: Fn(&mut MessageRef) -> Result<()>,
{
    // SAFETY: the slot owns this callback and libsystemd holds the slot alive
    // during dispatch. Only the destroy callback reclaims the allocation.
    let m = unsafe { &*(userdata as *const F) };
    let e = m(unsafe { MessageRef::from_ptr_mut(msg) });

    match e {
        Err(e) => {
            /* XXX: this relies on ret_error not being allocated data, otherwise we'll leak. */
            unsafe { e.move_into(ret_error) }
            /* If negative, sd_bus_reply_method_errno() is used, which should also work, but this
             * is more direct */
            0
        }
        Ok(_) => {
            /* FIXME: 0 vs positive return codes have different meaning. need to expose/chose
             * properly here */
            0
        }
    }
}

// SAFETY: userdata is the unique allocation from Box::into_raw, and native slot
// teardown calls this once, after unregistering its callbacks and table.
unsafe extern "C" fn raw_destroy_userdata<F>(userdata: *mut c_void) {
    let _: Box<F> = unsafe { Box::from_raw(userdata as *mut F) };
}

// `slot` is the caller-owned reference returned by a successful registration;
// `userdata` was allocated by Box::into_raw and is not otherwise owned.
unsafe fn float_userdata_slot<F>(
    slot: *mut ffi::bus::sd_bus_slot,
    userdata: *mut F,
) -> crate::Result<()> {
    if let Err(error) = ffi_result(
        unsafe {
            ffi::bus::sd_bus_slot_set_destroy_callback(slot, Some(raw_destroy_userdata::<F>))
        },
        "sd_bus_slot_set_destroy_callback",
    ) {
        // Destroy-callback installation failed, so Rust still owns the userdata.
        unsafe { ffi::bus::sd_bus_slot_unref(slot) };
        drop(unsafe { Box::from_raw(userdata) });
        return Err(error);
    }

    let result = ffi_result(
        unsafe { ffi::bus::sd_bus_slot_set_floating(slot, 1) },
        "sd_bus_slot_set_floating",
    );
    // On success the bus holds its own reference. On failure the slot remains
    // regular and this unref destroys it, including its callback userdata.
    unsafe { ffi::bus::sd_bus_slot_unref(slot) };
    result.map(|_| ())
}

guarded_foreign_type!(
    /// An owned D-Bus connection. Clones share the native connection.
    ///
    /// By default, cloning panics at the shared [owned reference limit](crate::bus#owned-reference-limit).
    Bus,
    BusRef,
    ffi::bus::sd_bus,
    ffi::bus::sd_bus_ref,
    ffi::bus::sd_bus_unref
);

impl Bus {
    // TODO: consider renaming all these methods so we don't have this one named `default()`, which
    // confuses things with std::default::Default::default.
    #[allow(clippy::should_implement_trait)]
    #[inline]
    pub fn default() -> crate::Result<Bus> {
        unsafe { Bus::acquire("sd_bus_default", |out| ffi::bus::sd_bus_default(out)) }
    }

    #[inline]
    pub fn default_user() -> crate::Result<Bus> {
        unsafe {
            Bus::acquire("sd_bus_default_user", |out| {
                ffi::bus::sd_bus_default_user(out)
            })
        }
    }

    #[inline]
    pub fn default_system() -> super::Result<Bus> {
        unsafe {
            Bus::acquire("sd_bus_default_system", |out| {
                ffi::bus::sd_bus_default_system(out)
            })
        }
    }

    /// Open a new, independent connection to the user or system bus.
    ///
    /// libsystemd selects the user bus in a user session context and the
    /// system bus otherwise. The connection is independent of the connections
    /// returned by [`Bus::default`]. Use [`Bus::open_user`] or
    /// [`Bus::open_system`] to select the bus explicitly.
    ///
    /// This corresponds to [`sd_bus_open`].
    ///
    /// [`sd_bus_open`]: https://www.freedesktop.org/software/systemd/man/latest/sd_bus_default.html
    #[inline]
    pub fn open() -> crate::Result<Bus> {
        unsafe { Bus::acquire("sd_bus_open", |out| ffi::bus::sd_bus_open(out)) }
    }

    /// Open a new, independent connection to the current user's bus.
    ///
    /// Uses `DBUS_SESSION_BUS_ADDRESS`, or the bus under `XDG_RUNTIME_DIR`
    /// when no explicit address is set. Each invocation creates its own
    /// connection, independent of [`Bus::default_user`].
    ///
    /// This corresponds to [`sd_bus_open_user`].
    ///
    /// [`sd_bus_open_user`]: https://www.freedesktop.org/software/systemd/man/latest/sd_bus_default.html
    #[inline]
    pub fn open_user() -> crate::Result<Bus> {
        unsafe { Bus::acquire("sd_bus_open_user", |out| ffi::bus::sd_bus_open_user(out)) }
    }

    /// Open a new, independent connection to the local system bus.
    ///
    /// Uses `DBUS_SYSTEM_BUS_ADDRESS`, or the standard system-bus address
    /// when no explicit address is set. Each invocation creates its own
    /// connection, independent of [`Bus::default_system`]. Flush outgoing
    /// messages and close the connection explicitly when shutting it down.
    /// Dropping a bus only releases its reference; queued messages can keep
    /// the connection alive.
    ///
    /// This corresponds to [`sd_bus_open_system`].
    ///
    /// [`sd_bus_open_system`]: https://www.freedesktop.org/software/systemd/man/latest/sd_bus_default.html
    ///
    /// ```no_run
    /// use systemd::bus::Bus;
    /// let mut bus = Bus::open_system()?;
    /// // Send messages using this connection.
    /// let result = bus.flush();
    /// bus.close(); // Close even if flushing failed.
    /// result?;
    /// # Ok::<(), systemd::Error>(())
    /// ```
    #[inline]
    pub fn open_system() -> crate::Result<Bus> {
        unsafe {
            Bus::acquire("sd_bus_open_system", |out| {
                ffi::bus::sd_bus_open_system(out)
            })
        }
    }

    /// Open an independent connection to a remote system bus over SSH.
    ///
    /// `host` accepts libsystemd's `[user@]host[:port][/machine]` syntax.
    /// An optional machine selects a container on that host; entering a
    /// container requires appropriate privileges on the remote host.
    /// SSH authentication and transport setup are handled by libsystemd.
    ///
    /// Accepts Rust strings, C strings, their owned forms, and `Cow` through
    /// [`crate::CStrArgument`]. The returned bus does not borrow the input.
    /// Interior NUL bytes return `InvalidInput`; native syntax and connection
    /// errors are returned as operating-system errors. The connection starts
    /// during this call; further authentication or transport errors can surface
    /// when processing messages or making calls.
    ///
    /// This corresponds to [`sd_bus_open_system_remote`].
    ///
    /// [`sd_bus_open_system_remote`]: https://www.freedesktop.org/software/systemd/man/latest/sd_bus_default.html
    ///
    /// ```no_run
    /// use std::ffi::CString;
    /// use systemd::bus::Bus;
    /// let target = CString::new("alice@example.org:2222/my-container").unwrap();
    /// let bus = Bus::open_system_remote(target)?;
    /// println!("{:?}", bus.unique_name()?);
    /// # Ok::<(), systemd::Error>(())
    /// ```
    #[inline]
    pub fn open_system_remote<'a>(host: impl CStrArgument<'a>) -> crate::Result<Bus> {
        let host = host
            .try_into_cstr()
            .map_err(|error| error.with_argument("host"))?;
        unsafe {
            Bus::acquire("sd_bus_open_system_remote", |out| {
                ffi::bus::sd_bus_open_system_remote(out, host.as_ptr())
            })
        }
    }

    /// Open a new, independent connection to a local machine's system bus.
    ///
    /// `machine` names a local container known to systemd. It can include a
    /// `user@` prefix to select the connecting user. `.host` selects the local
    /// host; for example, `alice@.host` connects as the local user `alice`.
    /// With `@` syntax, an omitted user means the current user and an omitted
    /// machine means `.host`. Without `@`, the connecting user is root.
    /// Connecting into containers requires appropriate privileges.
    ///
    /// Accepts Rust strings, C strings, their owned forms, and `Cow` through
    /// [`crate::CStrArgument`]. The returned bus does not borrow the input.
    /// Interior NUL bytes return `InvalidInput`; libsystemd validates the
    /// machine syntax and reports connection and permission errors.
    ///
    /// Unlike [`Bus::default_system`], each call creates its own connection.
    /// Dropping the returned bus releases its reference to the connection.
    /// This corresponds to [`sd_bus_open_system_machine`], available since
    /// systemd 221. Supported machine syntax depends on the installed version.
    ///
    /// [`sd_bus_open_system_machine`]: https://www.freedesktop.org/software/systemd/man/latest/sd_bus_default.html
    ///
    /// ```no_run
    /// use systemd::bus::Bus;
    /// let machine = String::from("my-container");
    /// let bus = Bus::open_system_machine(&machine)?;
    /// drop(machine); // The bus does not retain a borrow of the input.
    /// println!("{:?}", bus.unique_name()?);
    /// # Ok::<(), systemd::Error>(())
    /// ```
    #[inline]
    pub fn open_system_machine<'a>(machine: impl CStrArgument<'a>) -> crate::Result<Bus> {
        let machine = machine
            .try_into_cstr()
            .map_err(|error| error.with_argument("machine"))?;
        unsafe {
            Bus::acquire("sd_bus_open_system_machine", |out| {
                ffi::bus::sd_bus_open_system_machine(out, machine.as_ptr())
            })
        }
    }
}

impl fmt::Debug for BusRef {
    fn fmt(&self, fmt: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut debug = fmt.debug_struct("BusRef");
        debug
            .field("unique_name", &self.unique_name())
            .field("bus_id", &self.bus_id())
            .field("scope", &self.scope())
            .field("tid", &self.tid())
            //.field("owner_creds", &self.owner_creds())
            .field("description", &self.description())
            //.field("is_server", &self.is_server())
            //.field("is_bus_client", &self.is_bus_client())
            .field("address", &self.address())
            //.field("is_trusted", &self.is_trusted())
            //.field("is_anonymous", &self.is_anonymous())
            //.field("is_monitor", &self.is_monitor())
            //.field("is_open", &self.is_open())
            //.field("is_ready", &self.is_ready())
            .field("fd", &self.fd())
            .field("events", &self.events())
            .field("n_queued_read", &self.n_queued_read())
            .field("n_queued_write", &self.n_queued_write());
        #[cfg(feature = "systemd_v240")]
        debug.field("method_call_timeout", &self.method_call_timeout());
        debug.finish()
        // Consider:
        // current_message
        // current_handler
        // current_slot
        //
        // Also consider removing some of those included. It's a bit bulky
    }
}

impl BusRef {
    /// Synchronously write all queued outgoing messages to the connection.
    ///
    /// May block while the peer is slow to read. Success means the outgoing
    /// queue is empty; it does not acknowledge receipt or processing by the
    /// destination. Use this before [`BusRef::close`] to send pending messages.
    ///
    /// Flushing a shared default connection affects every user of that
    /// connection. Library code should normally manage an independent
    /// connection from [`Bus::open_system`] or [`Bus::open_user`].
    ///
    /// This corresponds to [`sd_bus_flush`].
    ///
    /// [`sd_bus_flush`]: https://www.freedesktop.org/software/systemd/man/latest/sd_bus_close.html
    #[inline]
    pub fn flush(&mut self) -> crate::Result<()> {
        ffi_result(
            unsafe { ffi::bus::sd_bus_flush(self.as_ptr()) },
            "sd_bus_flush",
        )?;
        Ok(())
    }

    /// Close the connection and discard its incoming and outgoing queues.
    ///
    /// This is idempotent and does not release this bus reference. Other
    /// references to the same native connection also observe it as closed.
    /// Further sends and receives fail. Call [`BusRef::flush`] first if pending
    /// outgoing messages should be sent before closing.
    ///
    /// Closing a shared default connection affects every user of that
    /// connection; normally close only independent connections you own.
    ///
    /// This corresponds to [`sd_bus_close`].
    ///
    /// [`sd_bus_close`]: https://www.freedesktop.org/software/systemd/man/latest/sd_bus_close.html
    #[inline]
    pub fn close(&mut self) {
        unsafe { ffi::bus::sd_bus_close(self.as_ptr()) };
    }

    /// Returns the file descriptor used to communicate from a message bus object. This descriptor
    /// can be used with `poll(3)` or a similar function to wait for I/O events on the specified
    /// bus connection object.
    ///
    /// This corresponds to [`sd_bus_get_fd`]
    ///
    /// [`sd_bus_get_fd`]: https://www.freedesktop.org/software/systemd/man/sd_bus_get_fd.html
    #[inline]
    pub fn fd(&self) -> super::Result<c_int> {
        ffi_result(
            unsafe { ffi::bus::sd_bus_get_fd(self.as_ptr()) },
            "sd_bus_get_fd",
        )
    }

    /// Returns the I/O events to wait for, suitable for passing to poll or a similar call.
    /// Returns a combination of `POLLIN`, `POLLOUT`, ... events.
    ///
    /// This corresponds to [`sd_bus_get_events`].
    ///
    /// [`sd_bus_get_events`]: https://www.freedesktop.org/software/systemd/man/sd_bus_get_events.html
    #[inline]
    pub fn events(&self) -> super::Result<c_int> {
        ffi_result(
            unsafe { ffi::bus::sd_bus_get_events(self.as_ptr()) },
            "sd_bus_get_events",
        )
    }

    /// Returns the absolute deadline in microseconds on `CLOCK_MONOTONIC`.
    /// Subtract the current monotonic time before passing a relative timeout to
    /// `poll()`; round up when converting microseconds to milliseconds. A value
    /// of zero means poll without blocking; `u64::MAX` means no deadline.
    ///
    /// This corresponds to [`sd_bus_get_timeout`].
    ///
    /// [`sd_bus_get_timeout`]: https://www.freedesktop.org/software/systemd/man/sd_bus_get_timeout.html
    #[inline]
    pub fn timeout(&self) -> super::Result<u64> {
        let mut b = MaybeUninit::uninit();
        ffi_result(
            unsafe { ffi::bus::sd_bus_get_timeout(self.as_ptr(), b.as_mut_ptr()) },
            "sd_bus_get_timeout",
        )?;
        let b = unsafe { b.assume_init() };
        Ok(b)
    }

    /// Drives the connection between the client and the message bus.
    /// Each time it is invoked a single operation is executed.
    ///
    /// Returns `None` if no operations were pending (and thus no operations were processed).
    /// Returns `Some(None)` if progress was made but no message was processed.
    /// Returns `Some(Message)` if a message was processed.
    ///
    ///
    /// This corresponds to [`sd_bus_process`].
    ///
    /// [`sd_bus_process`]: https://www.freedesktop.org/software/systemd/man/sd_bus_process.html
    #[inline]
    pub fn process(&mut self) -> super::Result<Option<Option<Message>>> {
        let permit = ReferencePermit::reserve("sd_bus_process")?;
        let mut b = ptr::null_mut();
        let r = ffi_result(
            unsafe { ffi::bus::sd_bus_process(self.as_ptr(), &mut b) },
            "sd_bus_process",
        )?;
        if r > 0 {
            if b.is_null() {
                Ok(Some(None))
            } else {
                Ok(Some(Some(unsafe { Message::from_reserved_ptr(b, permit) })))
            }
        } else {
            Ok(None)
        }
    }

    /// This corresponds to [`sd_bus_process_priority`].
    ///
    /// [`sd_bus_process_priority`]: https://www.freedesktop.org/software/systemd/man/sd_bus_process_priority.html
    #[inline]
    pub fn process_priority(
        &mut self,
        max_priority: i64,
    ) -> super::Result<Option<Option<Message>>> {
        let permit = ReferencePermit::reserve("sd_bus_process_priority")?;
        let mut b = ptr::null_mut();
        let r = ffi_result(
            unsafe { ffi::bus::sd_bus_process_priority(self.as_ptr(), max_priority, &mut b) },
            "sd_bus_process_priority",
        )?;
        if r > 0 {
            if b.is_null() {
                Ok(Some(None))
            } else {
                Ok(Some(Some(unsafe { Message::from_reserved_ptr(b, permit) })))
            }
        } else {
            Ok(None)
        }
    }

    /// Synchronously waits for pending I/O on this `Bus` object.
    ///
    /// After each invocation of `wait()`, `process()` should be invoked to process pending I/O
    /// work.
    ///
    /// Returns `true` if any I/O was seen.
    /// `None` waits indefinitely. Finite timeouts are truncated to microseconds;
    /// values at or above `u64::MAX` microseconds return `EOVERFLOW` because
    /// that value is reserved for infinity.
    ///
    ///
    /// This corresponds to [`sd_bus_wait`].
    ///
    /// [`sd_bus_wait`]: https://www.freedesktop.org/software/systemd/man/sd_bus_wait.html
    #[inline]
    pub fn wait(&mut self, timeout: Option<Duration>) -> super::Result<bool> {
        let timeout = timeout
            .map(usec_from_duration)
            .transpose()?
            .unwrap_or(u64::MAX);
        Ok(ffi_result(
            unsafe { ffi::bus::sd_bus_wait(self.as_ptr(), timeout) },
            "sd_bus_wait",
        )? > 0)
    }

    /// Get the unique name (address) of this connection to this `Bus`.
    ///
    ///
    ///
    /// This corresponds to [`sd_bus_get_unique_name`].
    ///
    /// [`sd_bus_get_unique_name`]: https://www.freedesktop.org/software/systemd/man/sd_bus_get_unique_name.html
    #[inline]
    pub fn unique_name(&self) -> super::Result<&BusName> {
        let mut e = MaybeUninit::uninit();
        ffi_result(
            unsafe { ffi::bus::sd_bus_get_unique_name(self.as_ptr(), e.as_mut_ptr()) },
            "sd_bus_get_unique_name",
        )?;
        let e = unsafe { e.assume_init() };
        Ok(unsafe { BusName::from_ptr_unchecked(e) })
    }

    pub fn scope(&self) -> super::Result<&CStr> {
        let mut ret = ptr::null();
        ffi_result(
            unsafe { ffi::bus::sd_bus_get_scope(self.as_ptr(), &mut ret) },
            "sd_bus_get_scope",
        )?;
        Ok(unsafe { CStr::from_ptr(ret) })
    }

    pub fn tid(&self) -> super::Result<pid_t> {
        let mut ret = 0;
        ffi_result(
            unsafe { ffi::bus::sd_bus_get_tid(self.as_ptr(), &mut ret) },
            "sd_bus_get_tid",
        )?;
        Ok(ret)
    }

    // pub fn owner_creds(&self, creds_mask: u64) -> super::Result<sd_bus_creds>

    pub fn description(&self) -> super::Result<&CStr> {
        let mut ret = ptr::null();
        ffi_result(
            unsafe { ffi::bus::sd_bus_get_description(self.as_ptr(), &mut ret) },
            "sd_bus_get_description",
        )?;
        Ok(unsafe { CStr::from_ptr(ret) })
    }

    pub fn address(&self) -> super::Result<&CStr> {
        let mut ret = ptr::null();
        ffi_result(
            unsafe { ffi::bus::sd_bus_get_address(self.as_ptr(), &mut ret) },
            "sd_bus_get_address",
        )?;
        Ok(unsafe { CStr::from_ptr(ret) })
    }

    /*
            .field("is_server", &self.is_server())
            .field("is_bus_client", &self.is_bus_client())
            .field("address", &self.address())
            .field("is_trusted", &self.is_trusted())
            .field("is_anonymous", &self.is_anonymous())
            .field("is_monitor", &self.is_monitor())
            .field("is_open", &self.is_open())
            .field("is_ready", &self.is_ready())
    */

    pub fn n_queued_write(&self) -> super::Result<u64> {
        let mut ret = Default::default();
        ffi_result(
            unsafe { ffi::bus::sd_bus_get_n_queued_write(self.as_ptr(), &mut ret) },
            "sd_bus_get_n_queued_write",
        )?;
        Ok(ret)
    }

    pub fn n_queued_read(&self) -> super::Result<u64> {
        let mut ret = Default::default();
        ffi_result(
            unsafe { ffi::bus::sd_bus_get_n_queued_read(self.as_ptr(), &mut ret) },
            "sd_bus_get_n_queued_read",
        )?;
        Ok(ret)
    }

    /*
    pub fn event(&self) -> super::Result<Event>
    {

    }
    */

    #[cfg(feature = "systemd_v240")]
    #[cfg_attr(feature = "unstable-doc-cfg", doc(cfg(feature = "systemd_v240")))]
    pub fn method_call_timeout(&self) -> super::Result<u64> {
        let mut ret = Default::default();
        ffi_result(
            unsafe { ffi::bus::sd_bus_get_method_call_timeout(self.as_ptr(), &mut ret) },
            "sd_bus_get_method_call_timeout",
        )?;
        Ok(ret)
    }

    pub fn bus_id(&self) -> super::Result<super::id128::Id128> {
        let mut id: super::id128::Id128 = Default::default();
        crate::ffi_result_with_context(
            unsafe { ffi::bus::sd_bus_get_bus_id(self.as_ptr(), id.as_raw_mut()) },
            "sd_bus_get_bus_id",
        )?;
        Ok(id)
    }

    ///
    /// This corresponds to [`sd_bus_message_new_signal`].
    ///
    /// [`sd_bus_message_new_signal`]: https://www.freedesktop.org/software/systemd/man/sd_bus_message_new_signal.html
    #[inline]
    pub fn new_signal<'s>(
        &mut self,
        path: impl CStrArgument<'s>,
        interface: impl CStrArgument<'s>,
        member: impl CStrArgument<'s>,
    ) -> super::Result<Message> {
        let path = path
            .try_into_cstr()
            .map_err(|error| error.with_argument("path"))?;
        let path = ObjectPath::from_bytes(path.to_bytes_with_nul())
            .map_err(|error| error.with_argument("path"))?;
        let interface = interface
            .try_into_cstr()
            .map_err(|error| error.with_argument("interface"))?;
        let interface = InterfaceName::from_bytes(interface.to_bytes_with_nul())
            .map_err(|error| error.with_argument("interface"))?;
        let member = member
            .try_into_cstr()
            .map_err(|error| error.with_argument("member"))?;
        let member = MemberName::from_bytes(member.to_bytes_with_nul())
            .map_err(|error| error.with_argument("member"))?;
        unsafe {
            Message::acquire("sd_bus_message_new_signal", |out| {
                ffi::bus::sd_bus_message_new_signal(
                    self.as_ptr(),
                    out,
                    path.as_ptr() as *const _,
                    interface.as_ptr() as *const _,
                    member.as_ptr() as *const _,
                )
            })
        }
    }

    /// This corresponds to [`sd_bus_message_new_method_call`].
    ///
    /// [`sd_bus_message_new_method_call`]: https://www.freedesktop.org/software/systemd/man/sd_bus_message_new_method_call.html
    #[inline]
    pub fn new_method_call<'s>(
        &mut self,
        dest: impl CStrArgument<'s>,
        path: impl CStrArgument<'s>,
        interface: impl CStrArgument<'s>,
        member: impl CStrArgument<'s>,
    ) -> super::Result<Message> {
        let dest = dest
            .try_into_cstr()
            .map_err(|error| error.with_argument("dest"))?;
        let dest = BusName::from_bytes(dest.to_bytes_with_nul())
            .map_err(|error| error.with_argument("dest"))?;
        let path = path
            .try_into_cstr()
            .map_err(|error| error.with_argument("path"))?;
        let path = ObjectPath::from_bytes(path.to_bytes_with_nul())
            .map_err(|error| error.with_argument("path"))?;
        let interface = interface
            .try_into_cstr()
            .map_err(|error| error.with_argument("interface"))?;
        let interface = InterfaceName::from_bytes(interface.to_bytes_with_nul())
            .map_err(|error| error.with_argument("interface"))?;
        let member = member
            .try_into_cstr()
            .map_err(|error| error.with_argument("member"))?;
        let member = MemberName::from_bytes(member.to_bytes_with_nul())
            .map_err(|error| error.with_argument("member"))?;
        unsafe {
            Message::acquire("sd_bus_message_new_method_call", |out| {
                ffi::bus::sd_bus_message_new_method_call(
                    self.as_ptr(),
                    out,
                    dest as *const _ as *const _,
                    path as *const _ as *const _,
                    interface as *const _ as *const _,
                    member as *const _ as *const _,
                )
            })
        }
    }

    // new_method_errno

    // TODO: consider using a guard object for name handling
    /// This blocks. To get async behavior, use `request_name_async()`
    ///
    ///
    /// This corresponds to [`sd_bus_request_name`]
    ///
    /// [`sd_bus_request_name`]: https://www.freedesktop.org/software/systemd/man/sd_bus_request_name.html
    #[inline]
    pub fn request_name<'s>(
        &mut self,
        name: impl CStrArgument<'s>,
        flags: u64,
    ) -> super::Result<()> {
        let name = name
            .try_into_cstr()
            .map_err(|error| error.with_argument("name"))?;
        let name = BusName::from_bytes(name.to_bytes_with_nul())
            .map_err(|error| error.with_argument("name"))?;
        ffi_result(
            unsafe {
                ffi::bus::sd_bus_request_name(self.as_ptr(), name as *const _ as *const _, flags)
            },
            "sd_bus_request_name",
        )?;
        Ok(())
    }

    #[inline]
    pub fn request_name_async<'s, F>(
        &mut self,
        name: impl CStrArgument<'s>,
        flags: u64,
        callback: F,
    ) -> super::Result<()>
    where
        F: Fn(&mut MessageRef) -> Result<()> + Send + Sync + 'static,
    {
        let name = name
            .try_into_cstr()
            .map_err(|error| error.with_argument("name"))?;
        let name = BusName::from_bytes(name.to_bytes_with_nul())
            .map_err(|error| error.with_argument("name"))?;
        let f: unsafe extern "C" fn(
            *mut ffi::bus::sd_bus_message,
            *mut c_void,
            *mut ffi::bus::sd_bus_error,
        ) -> c_int = raw_message_handler::<F>;
        let mut slot = ptr::null_mut();
        let b = Box::into_raw(Box::new(callback));
        match unsafe {
            crate::ffi_result_with_context(
                ffi::bus::sd_bus_request_name_async(
                    self.as_ptr(),
                    &mut slot,
                    name as *const _ as *const _,
                    flags,
                    Some(f),
                    b as *mut c_void,
                ),
                "sd_bus_request_name_async",
            )
        } {
            Err(e) => {
                // try not to leak
                let _ = unsafe { Box::from_raw(b) };
                Err(e)
            }
            Ok(_) => unsafe { float_userdata_slot(slot, b) },
        }
    }

    /// This blocks. To get async behavior, use `request_name` directly.
    #[inline]
    pub fn release_name<'s>(&self, name: impl CStrArgument<'s>) -> super::Result<()> {
        let name = name
            .try_into_cstr()
            .map_err(|error| error.with_argument("name"))?;
        let name = BusName::from_bytes(name.to_bytes_with_nul())
            .map_err(|error| error.with_argument("name"))?;
        ffi_result(
            unsafe { ffi::bus::sd_bus_release_name(self.as_ptr(), name as *const _ as *const _) },
            "sd_bus_release_name",
        )?;
        Ok(())
    }

    /// This corresponds to [`sd_bus_add_object`]
    ///
    /// [`sd_bus_add_object`]: https://www.freedesktop.org/software/systemd/man/sd_bus_add_object.html
    #[inline]
    pub fn add_object<'s, F>(&self, path: impl CStrArgument<'s>, callback: F) -> super::Result<()>
    where
        F: Fn(&mut MessageRef) -> Result<()> + Send + Sync + 'static,
    {
        let path = path
            .try_into_cstr()
            .map_err(|error| error.with_argument("path"))?;
        let path = ObjectPath::from_bytes(path.to_bytes_with_nul())
            .map_err(|error| error.with_argument("path"))?;
        let f: unsafe extern "C" fn(
            *mut ffi::bus::sd_bus_message,
            *mut c_void,
            *mut ffi::bus::sd_bus_error,
        ) -> c_int = raw_message_handler::<F>;
        let mut slot = ptr::null_mut();
        let b = Box::into_raw(Box::new(callback));
        match crate::ffi_result_with_context(
            unsafe {
                ffi::bus::sd_bus_add_object(
                    self.as_ptr(),
                    &mut slot,
                    path as *const _ as *const _,
                    Some(f),
                    b as *mut c_void,
                )
            },
            "sd_bus_add_object",
        ) {
            Err(e) => {
                let _ = unsafe { Box::from_raw(b) };
                Err(e)
            }
            Ok(_) => unsafe { float_userdata_slot(slot, b) },
        }
    }

    #[inline]
    pub fn add_object_manager<'s>(&self, path: impl CStrArgument<'s>) -> super::Result<()> {
        let path = path
            .try_into_cstr()
            .map_err(|error| error.with_argument("path"))?;
        let path = ObjectPath::from_bytes(path.to_bytes_with_nul())
            .map_err(|error| error.with_argument("path"))?;
        ffi_result(
            unsafe {
                ffi::bus::sd_bus_add_object_manager(
                    self.as_ptr(),
                    ptr::null_mut(),
                    path as *const _ as *const _,
                )
            },
            "sd_bus_add_object_manager",
        )?;
        Ok(())
    }

    /// Register an interface for the bus's lifetime. The registration owns its
    /// vtable, strings, and callbacks; failed registrations release them.
    pub fn add_object_vtable<'s>(
        &self,
        path: impl CStrArgument<'s>,
        interface: impl CStrArgument<'s>,
        vtable: Vtable,
    ) -> crate::Result<()> {
        let path = path
            .try_into_cstr()
            .map_err(|error| error.with_argument("path"))?;
        let path = ObjectPath::from_bytes(path.to_bytes_with_nul())
            .map_err(|error| error.with_argument("path"))?;
        let interface = interface
            .try_into_cstr()
            .map_err(|error| error.with_argument("interface"))?;
        let interface = InterfaceName::from_bytes(interface.to_bytes_with_nul())
            .map_err(|error| error.with_argument("interface"))?;
        vtable.register(self, path, interface)
    }

    // emit_signal
    // emit_properties_changed
    // emit_object_added
    // emit_object_removed
    // emit_interfaces_added
    // emit_interfaces_removed

    // track
}

impl AsRawFd for BusRef {
    #[inline]
    fn as_raw_fd(&self) -> c_int {
        self.fd().unwrap()
    }
}

/*
extern "C" fn raw_track_handler<F: FnMut(Track) -> c_int>(
    track: *mut ffi::bus::sd_bus_track, userdata: *mut c_void) -> c_int
{
    let m : &mut F = unsafe { transmute(userdata) };
    m(Track::from_ptr(track))
}

pub struct Track {
    raw: *mut ffi::bus::sd_bus_track
}

impl Track {
    unsafe fn from_ptr(track: *mut ff::bus::sd_bus_track) {
        Track { raw: unsafe { ffi::bus::sd_bus_tracK_ref(tracK) } }
    }

    fn new<F: FnMut(Track)>(bus: &mut Bus, handler: F) -> super::Result<Track> {
    }
}
*/

/*
 * TODO: determine if the lifetime of a message is tied to the lifetime of the bus used to create
 * it
 */

guarded_foreign_type!(
    /// An owned D-Bus message. Clones share the native message.
    ///
    /// By default, cloning panics at the shared [owned reference limit](crate::bus#owned-reference-limit).
    Message,
    MessageRef,
    ffi::bus::sd_bus_message,
    ffi::bus::sd_bus_message_ref,
    ffi::bus::sd_bus_message_unref
);

/// An iterator over the elements of a `Message`, use this to read data out of a message.
///
/// Note: we're using a concrete type here instead of a reference to allow us to handle lifetimes
/// properly.
pub struct MessageIter<'a> {
    raw: *mut ffi::bus::sd_bus_message,
    life: PhantomData<&'a MessageRef>,
    peeked_signature: String,
}

impl fmt::Debug for MessageRef {
    fn fmt(&self, fmt: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt.debug_struct("Message")
            .field("type", &self.type_())
            .field("signature", &self.signature())
            .field("path", &self.path())
            .field("member", &self.member())
            .field("interface", &self.interface())
            .field("sender", &self.sender())
            .field("destination", &self.destination())
            .finish()
    }
}

impl MessageRef {
    /* FIXME: unclear that the mut handling is correct in all of this code (not just this function)
     * */
    /// This corresponds to [`sd_bus_message_get_bus`]
    ///
    /// [`sd_bus_message_get_bus`]: https://www.freedesktop.org/software/systemd/man/sd_bus_message_get_bus.html
    #[inline]
    pub fn bus(&self) -> &BusRef {
        unsafe { BusRef::from_ptr(ffi::bus::sd_bus_message_get_bus(self.as_ptr() as *mut _)) }
    }

    /// Set the message destination, the name of the bus client we want to send this message to.
    ///
    /// XXX: describe broadcast
    ///
    /// Fails if the message is sealed
    ///
    /// This corresponds to [`sd_bus_message_set_destination`]
    ///
    /// [`sd_bus_message_set_destination`]: https://www.freedesktop.org/software/systemd/man/sd_bus_message_set_destination.html
    #[inline]
    pub fn set_destination<'s>(&mut self, dest: impl CStrArgument<'s>) -> super::Result<()> {
        let dest = dest
            .try_into_cstr()
            .map_err(|error| error.with_argument("dest"))?;
        let dest = BusName::from_bytes(dest.to_bytes_with_nul())
            .map_err(|error| error.with_argument("dest"))?;
        ffi_result(
            unsafe {
                ffi::bus::sd_bus_message_set_destination(
                    self.as_ptr(),
                    dest as *const _ as *const _,
                )
            },
            "sd_bus_message_set_destination",
        )?;
        Ok(())
    }

    /// Set to true to allow the bus to launch an owner for the destination name.
    ///
    /// Set to false to prevent the bus from launching an owner for the destination name.
    ///
    /// Fails if the message is sealed
    ///
    /// ---
    ///
    /// This controls the NO_AUTO_START dbus header flag.
    ///
    /// The
    /// [specification](https://dbus.freedesktop.org/doc/dbus-specification.html#message-bus-starting-services)
    /// covers some details about the auto start mechanism, but not all of it is specified.
    ///
    /// This corresponds to [`sd_bus_message_set_auto_start`]
    ///
    /// [`sd_bus_message_set_auto_start`]: https://www.freedesktop.org/software/systemd/man/sd_bus_message_set_auto_start.html
    #[inline]
    pub fn set_auto_start(&mut self, yes: bool) -> super::Result<()> {
        ffi_result(
            unsafe { ffi::bus::sd_bus_message_set_auto_start(self.as_ptr(), yes as c_int) },
            "sd_bus_message_set_auto_start",
        )?;
        Ok(())
    }

    /// This corresponds to [`sd_bus_message_get_type`]
    ///
    /// [`sd_bus_message_get_type`]: https://www.freedesktop.org/software/systemd/man/sd_bus_message_get_type.html
    pub fn type_(&self) -> MessageType {
        let mut t = 0;
        crate::ffi_result_with_context(
            unsafe { ffi::bus::sd_bus_message_get_type(self.as_ptr(), &mut t) },
            "sd_bus_message_get_type",
        )
        .unwrap();

        MessageType::from_raw(t)
    }

    /// This corresponds to [`sd_bus_message_get_path`]
    ///
    /// [`sd_bus_message_get_path`]: https://www.freedesktop.org/software/systemd/man/sd_bus_message_get_path.html
    pub fn path(&self) -> Option<&CStr> {
        let p = unsafe { ffi::bus::sd_bus_message_get_path(self.as_ptr()) };
        if p.is_null() {
            None
        } else {
            Some(unsafe { CStr::from_ptr(p) })
        }
    }

    /// This corresponds to [`sd_bus_message_get_interface`]
    ///
    /// [`sd_bus_message_get_interface`]: https://www.freedesktop.org/software/systemd/man/sd_bus_message_get_interface.html
    pub fn interface(&self) -> Option<&CStr> {
        let p = unsafe { ffi::bus::sd_bus_message_get_interface(self.as_ptr()) };
        if p.is_null() {
            None
        } else {
            Some(unsafe { CStr::from_ptr(p) })
        }
    }

    /// This corresponds to [`sd_bus_message_get_member`]
    ///
    /// [`sd_bus_message_get_member`]: https://www.freedesktop.org/software/systemd/man/sd_bus_message_get_member.html
    pub fn member(&self) -> Option<&CStr> {
        let p = unsafe { ffi::bus::sd_bus_message_get_member(self.as_ptr()) };
        if p.is_null() {
            None
        } else {
            Some(unsafe { CStr::from_ptr(p) })
        }
    }

    /// This corresponds to [`sd_bus_message_get_sender`]
    ///
    /// [`sd_bus_message_get_sender`]: https://www.freedesktop.org/software/systemd/man/sd_bus_message_get_sender.html
    /// Returns `None` when the message has no sender header, as is normal for
    /// locally constructed messages that have not been sent.
    pub fn sender(&self) -> Option<&CStr> {
        let p = unsafe { ffi::bus::sd_bus_message_get_sender(self.as_ptr()) };
        if p.is_null() {
            None
        } else {
            Some(unsafe { CStr::from_ptr(p) })
        }
    }

    /// This corresponds to [`sd_bus_message_get_destination`]
    ///
    /// [`sd_bus_message_get_destination`]: https://www.freedesktop.org/software/systemd/man/sd_bus_message_get_destination.html
    /// Returns `None` when the message has no destination header, including
    /// broadcast signals.
    pub fn destination(&self) -> Option<&CStr> {
        let p = unsafe { ffi::bus::sd_bus_message_get_destination(self.as_ptr()) };
        if p.is_null() {
            None
        } else {
            Some(unsafe { CStr::from_ptr(p) })
        }
    }

    /// This corresponds to [`sd_bus_message_get_signature`]
    ///
    /// [`sd_bus_message_get_signature`]: https://www.freedesktop.org/software/systemd/man/sd_bus_message_get_signature.html
    // XXX: doesn't allow partial signatures
    pub fn signature(&self) -> &CStr {
        let p = unsafe { ffi::bus::sd_bus_message_get_signature(self.as_ptr(), 1) };
        assert!(!p.is_null());

        unsafe { CStr::from_ptr(p) }
    }

    /// This corresponds to [`sd_bus_message_is_empty`]
    ///
    /// [`sd_bus_message_is_empty`]: https://www.freedesktop.org/software/systemd/man/sd_bus_message_is_empty.html
    pub fn is_empty(&self) -> bool {
        crate::ffi_result_with_context(
            unsafe { ffi::bus::sd_bus_message_is_empty(self.as_ptr()) },
            "sd_bus_message_is_empty",
        )
        .unwrap()
            != 0
    }

    /// This corresponds to [`sd_bus_message_get_error`]
    ///
    /// Returns `None` when this message is not an error reply. The returned
    /// error borrows its storage from this message.
    ///
    /// [`sd_bus_message_get_error`]: https://www.freedesktop.org/software/systemd/man/sd_bus_message_get_error.html
    pub fn error(&self) -> Option<&RawError> {
        let error = unsafe { ffi::bus::sd_bus_message_get_error(self.as_ptr()) };
        if error.is_null() {
            None
        } else {
            // SAFETY: libsystemd owns this non-null error for the message's lifetime.
            Some(unsafe { RawError::from_ptr(error) })
        }
    }

    /// This corresponds to [`sd_bus_message_get_errno`]
    ///
    /// [`sd_bus_message_get_errno`]: https://www.freedesktop.org/software/systemd/man/sd_bus_message_get_errno.html
    pub fn errno(&self) -> c_int {
        unsafe { ffi::bus::sd_bus_message_get_errno(self.as_ptr()) }
    }

    /// This corresponds to [`sd_bus_message_get_monotonic_usec`]
    ///
    /// [`sd_bus_message_get_monotonic_usec`]: https://www.freedesktop.org/software/systemd/man/sd_bus_message_get_monotonic_usec.html
    pub fn monotonic_usec(&self) -> super::Result<u64> {
        let mut usec = 0;
        crate::ffi_result_with_context(
            unsafe { ffi::bus::sd_bus_message_get_monotonic_usec(self.as_ptr(), &mut usec) },
            "sd_bus_message_get_monotonic_usec",
        )?;

        Ok(usec)
    }

    /// This corresponds to [`sd_bus_message_get_realtime_usec`]
    ///
    /// [`sd_bus_message_get_realtime_usec`]: https://www.freedesktop.org/software/systemd/man/sd_bus_message_get_realtime_usec.html
    pub fn realtime_usec(&self) -> super::Result<u64> {
        let mut usec = 0;
        crate::ffi_result_with_context(
            unsafe { ffi::bus::sd_bus_message_get_realtime_usec(self.as_ptr(), &mut usec) },
            "sd_bus_message_get_realtime_usec",
        )?;

        Ok(usec)
    }

    /// This corresponds to [`sd_bus_message_get_seqnum`]
    ///
    /// [`sd_bus_message_get_seqnum`]: https://www.freedesktop.org/software/systemd/man/sd_bus_message_get_seqnum.html
    pub fn seqnum(&self) -> super::Result<u64> {
        let mut seqnum = 0;
        crate::ffi_result_with_context(
            unsafe { ffi::bus::sd_bus_message_get_seqnum(self.as_ptr(), &mut seqnum) },
            "sd_bus_message_get_seqnum",
        )?;

        Ok(seqnum)
    }

    // # properties
    // cookie
    // reply_cookie
    // priority
    // expect_reply
    // auto_start
    // allow_interactive_authorization

    // is_signal
    // is_method_call
    // is_method_error
    // has_signature

    /*
     * send (and it's wrappers below) keeps a reference to the Message, and really wants to own it
     * (it seals the message against further modification). Ideally we'd make it clearer in the API
     * that this is the case to prevent folks from accidentally trying to modify a message after
     * sending it
     */

    /// Send expecting a reply. Returns the reply cookie.
    ///
    /// Seals `self`.
    ///
    /// This corresponds to [`sd_bus_send`]
    ///
    /// [`sd_bus_send`]: https://www.freedesktop.org/software/systemd/man/sd_bus_send.html
    #[inline]
    pub fn send(&mut self) -> super::Result<u64> {
        // self.bus().send(self)
        let mut m = MaybeUninit::uninit();
        ffi_result(
            unsafe { ffi::bus::sd_bus_send(ptr::null_mut(), self.as_ptr(), m.as_mut_ptr()) },
            "sd_bus_send",
        )?;
        let m = unsafe { m.assume_init() };
        Ok(m)
    }

    /// Send without expecting any reply
    /// Seals `self`.
    ///
    /// This corresponds to [`sd_bus_send`]
    ///
    /// [`sd_bus_send`]: https://www.freedesktop.org/software/systemd/man/sd_bus_send.html
    #[inline]
    pub fn send_no_reply(&mut self) -> super::Result<()> {
        // self.bus().send_no_reply(self)
        ffi_result(
            unsafe { ffi::bus::sd_bus_send(ptr::null_mut(), self.as_ptr(), ptr::null_mut()) },
            "sd_bus_send",
        )?;
        Ok(())
    }

    /// Send this message to a destination.
    ///
    /// Internally, this is the same as `.set_destination()` + `.send()`
    /// Seals `self`.
    ///
    ///
    /// This corresponds to [`sd_bus_send_to`]
    ///
    /// [`sd_bus_send_to`]: https://www.freedesktop.org/software/systemd/man/sd_bus_send_to.html
    #[inline]
    pub fn send_to<'s>(&mut self, dest: impl CStrArgument<'s>) -> super::Result<u64> {
        let dest = dest
            .try_into_cstr()
            .map_err(|error| error.with_argument("dest"))?;
        let dest = BusName::from_bytes(dest.to_bytes_with_nul())
            .map_err(|error| error.with_argument("dest"))?;
        // self.bus().send_to(self, dest)
        let mut c = MaybeUninit::uninit();
        ffi_result(
            unsafe {
                ffi::bus::sd_bus_send_to(
                    ptr::null_mut(),
                    self.as_ptr(),
                    dest as *const _ as *const _,
                    c.as_mut_ptr(),
                )
            },
            "sd_bus_send_to",
        )?;
        let c = unsafe { c.assume_init() };
        Ok(c)
    }

    /// Same as `self.send_to()`, but don't expect a reply.
    /// Seals `self`.
    ///
    ///
    /// This corresponds to [`sd_bus_send_to`]
    ///
    /// [`sd_bus_send_to`]: https://www.freedesktop.org/software/systemd/man/sd_bus_send_to.html
    #[inline]
    pub fn send_to_no_reply<'s>(&mut self, dest: impl CStrArgument<'s>) -> super::Result<()> {
        let dest = dest
            .try_into_cstr()
            .map_err(|error| error.with_argument("dest"))?;
        let dest = BusName::from_bytes(dest.to_bytes_with_nul())
            .map_err(|error| error.with_argument("dest"))?;
        // self.bus().send_to_no_reply(self, dest)
        ffi_result(
            unsafe {
                ffi::bus::sd_bus_send_to(
                    ptr::null_mut(),
                    self.as_ptr(),
                    dest as *const _ as *const _,
                    ptr::null_mut(),
                )
            },
            "sd_bus_send_to",
        )?;
        Ok(())
    }

    /// Use this message to call a dbus method. Blocks until a reply is received or `usec`
    /// microseconds elapse (ie: this times out)
    ///
    /// XXX: document blocking forever
    /// Seals `self`.
    ///
    ///
    /// This corresponds to [`sd_bus_call`]
    ///
    /// [`sd_bus_call`]: https://www.freedesktop.org/software/systemd/man/sd_bus_call.html
    #[inline]
    pub fn call(&mut self, usec: u64) -> Result<Message> {
        let permit = ReferencePermit::reserve("sd_bus_call").map_err(Error::from)?;
        let mut r = MaybeUninit::uninit();
        let mut e = RawError::new();
        unsafe {
            ffi::bus::sd_bus_call(
                ptr::null_mut(),
                self.as_ptr(),
                usec,
                e.as_mut_ptr(),
                r.as_mut_ptr(),
            );
        }
        e.into_result()
            .map(|_| unsafe { Message::from_reserved_ptr(r.assume_init(), permit) })
    }

    // XXX: we may need to move this, unclear we have the right lifetime here (we're being too
    // strict)
    //
    /// Use this message to call a dbus method. Returns immediately and will call the callback when
    /// a reply is received.
    ///
    /// XXX: document how timeout affects this
    /// Seals `self`.
    ///
    /// This corresponds to [`sd_bus_call_async`]
    ///
    /// [`sd_bus_call_async`]: https://www.freedesktop.org/software/systemd/man/sd_bus_call_async.html
    #[inline]
    pub fn call_async<F>(&mut self, callback: F, usec: u64) -> super::Result<()>
    where
        F: Fn(&mut MessageRef) -> Result<()> + 'static + Sync + Send,
    {
        let f: unsafe extern "C" fn(
            *mut ffi::bus::sd_bus_message,
            *mut c_void,
            *mut ffi::bus::sd_bus_error,
        ) -> c_int = raw_message_handler::<F>;
        let b = Box::into_raw(Box::new(callback));
        let mut slot = ptr::null_mut();
        match crate::ffi_result_with_context(
            unsafe {
                ffi::bus::sd_bus_call_async(
                    ptr::null_mut(),
                    &mut slot,
                    self.as_ptr(),
                    Some(f),
                    b as *mut c_void,
                    usec,
                )
            },
            "sd_bus_call_async",
        ) {
            Err(e) => {
                // try not to leak
                let _ = unsafe { Box::from_raw(b) };
                Err(e)
            }
            Ok(_) => unsafe { float_userdata_slot(slot, b) },
        }
    }

    /// This corresponds to [`sd_bus_message_new_method_error`]
    ///
    /// [`sd_bus_message_new_method_error`]: https://www.freedesktop.org/software/systemd/man/sd_bus_message_new_method_error.html
    #[inline]
    pub fn new_method_error(&mut self, error: &Error) -> crate::Result<Message> {
        unsafe {
            Message::acquire("sd_bus_message_new_method_error", |out| {
                ffi::bus::sd_bus_message_new_method_error(self.as_ptr(), out, error.as_ptr())
            })
        }
    }

    /// This corresponds to [`sd_bus_message_new_method_return`]
    ///
    /// [`sd_bus_message_new_method_return`]: https://www.freedesktop.org/software/systemd/man/sd_bus_message_new_method_return.html
    #[inline]
    pub fn new_method_return(&mut self) -> crate::Result<Message> {
        unsafe {
            Message::acquire("sd_bus_message_new_method_return", |out| {
                ffi::bus::sd_bus_message_new_method_return(self.as_ptr(), out)
            })
        }
    }

    /// Raw access to append data to this message
    /// Will fail if the message is sealed
    ///
    /// This corresponds to [`sd_bus_message_append_basic`]
    ///
    /// # Safety
    ///
    /// The pointer `v` must point to valid data corresponding to the type indicated by `dbus_type`.
    ///
    /// [`sd_bus_message_append_basic`]: https://www.freedesktop.org/software/systemd/man/sd_bus_message_append_basic.html
    // XXX: unclear if this should operate directly on the message or be split out to the iterator
    // mechanism
    #[inline]
    pub unsafe fn append_basic_raw(
        &mut self,
        dbus_type: u8,
        v: *const c_void,
    ) -> crate::Result<()> {
        crate::ffi_result_with_context(
            ffi::bus::sd_bus_message_append_basic(self.as_ptr(), dbus_type as c_char, v),
            "sd_bus_message_append_basic",
        )?;
        Ok(())
    }

    /// Append a value to the message
    #[inline]
    pub fn append<V: types::ToSdBusMessage>(&mut self, v: V) -> crate::Result<()> {
        v.to_message(self)
    }

    /// Open a container for writing. `contents` describes its members without
    /// the outer container delimiters. Close it after appending all members.
    /// If appending or closing fails, discard the partially written message.
    pub fn open_container<'a>(
        &mut self,
        kind: ContainerType,
        contents: impl CStrArgument<'a>,
    ) -> crate::Result<()> {
        let contents = contents
            .try_into_cstr()
            .map_err(|error| error.with_argument("contents"))?;
        ffi_result(
            unsafe {
                ffi::bus::sd_bus_message_open_container(
                    self.as_ptr(),
                    kind as c_char,
                    contents.as_ptr(),
                )
            },
            "sd_bus_message_open_container",
        )?;
        Ok(())
    }

    /// Close the innermost write container, checking its signature is complete.
    pub fn close_container(&mut self) -> crate::Result<()> {
        ffi_result(
            unsafe { ffi::bus::sd_bus_message_close_container(self.as_ptr()) },
            "sd_bus_message_close_container",
        )?;
        Ok(())
    }

    /// Get an iterator over the message. This iterator really exists with in the `Message` itself,
    /// so we can only hand out one at a time.
    ///
    /// Ideally, handing this iterator out wouldn't prevent the use of other non-iterator
    /// accessors, but right now it does (unless you bypass `borrowck` using `unsafe{}`)
    ///
    /// Requires that message is sealed.
    #[inline]
    pub fn iter(&mut self) -> crate::Result<MessageIter<'_>> {
        /* probe the `Message` to check if we can iterate on it */
        ffi_result(
            unsafe {
                ffi::bus::sd_bus_message_peek_type(self.as_ptr(), ptr::null_mut(), ptr::null_mut())
            },
            "sd_bus_message_peek_type",
        )?;
        Ok(MessageIter {
            raw: self.as_ptr(),
            life: PhantomData,
            peeked_signature: String::new(),
        })
    }
}

impl<'a> MessageIter<'a> {
    /// Enter the next container with the expected kind and member signature.
    /// Returns false at the end of an enclosing array. A mismatching signature
    /// returns an error without consuming the value.
    pub fn enter_container<'s>(
        &mut self,
        kind: ContainerType,
        contents: impl CStrArgument<'s>,
    ) -> crate::Result<bool> {
        let contents = contents
            .try_into_cstr()
            .map_err(|error| error.with_argument("contents"))?;
        Ok(ffi_result(
            unsafe {
                ffi::bus::sd_bus_message_enter_container(
                    self.raw,
                    kind as c_char,
                    contents.as_ptr(),
                )
            },
            "sd_bus_message_enter_container",
        )? > 0)
    }

    /// Exit the innermost read container. All its members must have been read.
    pub fn exit_container(&mut self) -> crate::Result<()> {
        ffi_result(
            unsafe { ffi::bus::sd_bus_message_exit_container(self.raw) },
            "sd_bus_message_exit_container",
        )?;
        Ok(())
    }

    /// Whether the current container has no unread members.
    pub fn at_end(&self) -> crate::Result<bool> {
        // peek_type provides this check on older libsystemd releases too;
        // sd_bus_message_at_end itself was only introduced in version 246.
        Ok(ffi_result(
            unsafe {
                ffi::bus::sd_bus_message_peek_type(self.raw, ptr::null_mut(), ptr::null_mut())
            },
            "sd_bus_message_peek_type",
        )? == 0)
    }

    /// Return to the start of the whole message, leaving all read containers.
    /// Cloned messages share this cursor. Borrowed body values remain valid.
    pub fn rewind(&mut self) -> crate::Result<()> {
        ffi_result(
            unsafe { ffi::bus::sd_bus_message_rewind(self.raw, 1) },
            "sd_bus_message_rewind",
        )?;
        Ok(())
    }

    #[inline]
    fn as_mut_ptr(&mut self) -> *mut ffi::bus::sd_bus_message {
        self.raw
    }

    /*
     * XXX: 'T' may reference the parent `Message`, and should be tied to the lifetime of the
     * `MessageIter` (to ensure they don't change out from underneath us) but shouldn't be tied to
     * the lifetime of the &mut self of this call
     */
    /// Read an element from the message and advance the internal cursor
    /// References returned by this function are valid until the iterator itself is dropped (just
    /// to guarantee they don't change).
    ///
    /// XXX: really, they are valid until the message is un-sealed: reading from the message can
    /// only occur while the message is sealed. Unclear if we can track lifetimes against message
    /// sealing.
    ///
    /// This corresponds to [`sd_bus_message_read_basic`]
    ///
    /// # Safety
    ///
    /// - The type `*mut R` must match the pointer expected by `sd_bus_message_read_basic()`
    ///   when it is given `dbus_type`.
    ///
    /// [`sd_bus_message_read_basic`]: https://www.freedesktop.org/software/systemd/man/sd_bus_message_read_basic.html
    #[inline]
    pub unsafe fn read_basic_raw<R, T, F: FnOnce(R) -> T>(
        &mut self,
        dbus_type: u8,
        cons: F,
    ) -> crate::Result<Option<T>>
    where
        T: 'a,
    {
        let mut v = MaybeUninit::<R>::uninit();
        match crate::ffi_result_with_context(
            ffi::bus::sd_bus_message_read_basic(
                self.as_mut_ptr(),
                dbus_type as c_char,
                v.as_mut_ptr() as *mut _,
            ),
            "sd_bus_message_read_basic",
        ) {
            Ok(1) => Ok(Some(cons(v.assume_init()))),
            Ok(_) => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Inspect the next value's type and container-member signature. At the end,
    /// returns type zero and an empty signature. Signature text is cached in this
    /// iterator so operations through a cloned message cannot invalidate it.
    /// This corresponds to [`sd_bus_message_peek_type`]
    ///
    /// [`sd_bus_message_peek_type`]: https://www.freedesktop.org/software/systemd/man/sd_bus_message_peek_type.html
    #[inline]
    pub fn peek_type(&mut self) -> crate::Result<(c_char, &str)> {
        let mut t = MaybeUninit::<c_char>::uninit();
        let mut cont = MaybeUninit::<*const c_char>::uninit();
        crate::ffi_result_with_context(
            unsafe {
                ffi::bus::sd_bus_message_peek_type(
                    self.as_mut_ptr(),
                    t.as_mut_ptr(),
                    cont.as_mut_ptr(),
                )
            },
            "sd_bus_message_peek_type",
        )?;

        let cont = unsafe { cont.assume_init() };
        self.peeked_signature.clear();
        if !cont.is_null() {
            let signature = unsafe { CStr::from_ptr(cont) }.to_str().map_err(|e| {
                crate::Error::new(std::io::ErrorKind::InvalidData, e)
                    .with_operation("sd_bus_message_peek_type")
            })?;
            self.peeked_signature.push_str(signature);
        }
        let t = unsafe { t.assume_init() };
        Ok((t, &self.peeked_signature))
    }

    /// Read the next value. Borrowed strings and paths remain valid for the
    /// message's lifetime, so later reads can proceed while those views are held.
    /// For a message containing two strings, both views can be returned to a
    /// caller that keeps the message alive:
    ///
    /// ```
    /// use systemd::bus::MessageRef;
    /// use utf8_cstr::Utf8CStr;
    ///
    /// fn read_pair(message: &mut MessageRef) -> systemd::Result<(&Utf8CStr, &Utf8CStr)> {
    ///     let mut iter = message.iter()?;
    ///     let first: &Utf8CStr = iter.next()?.expect("expected the first string");
    ///     let second: &Utf8CStr = iter.next()?.expect("expected the second string");
    ///     Ok((first, second))
    /// }
    /// ```
    ///
    /// The borrowed views cannot outlive the owning message:
    ///
    /// ```compile_fail
    /// fn escape(mut message: systemd::bus::Message) -> &'static utf8_cstr::Utf8CStr {
    ///     let mut iter = message.iter().unwrap();
    ///     iter.next().unwrap().unwrap()
    /// }
    /// ```
    #[allow(clippy::should_implement_trait)]
    pub fn next<V: types::FromSdBusMessage<'a>>(&mut self) -> crate::Result<Option<V>> {
        V::from_message(self)
    }
}
