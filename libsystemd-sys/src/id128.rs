use super::{c_char, c_int};

use std::cmp::Ordering;

/// A native systemd ID. Use [`Self::as_bytes`] to read the ID safely.
///
/// Keep the union from sd-id128.h. On ARM, an explicitly aligned byte
/// array can have the same layout but use different argument registers.
#[repr(C)]
#[derive(Clone, Copy)]
pub union sd_id128_t {
    pub bytes: [u8; 16],
    pub qwords: [u64; 2],
}

impl sd_id128_t {
    pub fn as_bytes(&self) -> &[u8; 16] {
        // SAFETY: Both fields initialize all 16 bytes without padding,
        // and every bit pattern is valid for a byte array.
        unsafe { &self.bytes }
    }

    pub fn as_bytes_mut(&mut self) -> &mut [u8; 16] {
        // SAFETY: As above, and every byte sequence is also valid as qwords.
        unsafe { &mut self.bytes }
    }
}

impl PartialEq for sd_id128_t {
    fn eq(&self, other: &Self) -> bool {
        self.as_bytes() == other.as_bytes()
    }
}

impl Eq for sd_id128_t {}

impl PartialOrd for sd_id128_t {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for sd_id128_t {
    fn cmp(&self, other: &Self) -> Ordering {
        self.as_bytes().cmp(other.as_bytes())
    }
}

pub const SD_ID128_STRING_MAX: usize = 33;

extern "C" {
    // s: &[c_char;33]
    pub fn sd_id128_to_string(id: sd_id128_t, s: *mut c_char) -> *mut c_char;

    // s: &[c_char;33]
    pub fn sd_id128_from_string(s: *const c_char, ret: *mut sd_id128_t) -> c_int;

    pub fn sd_id128_randomize(ret: *mut sd_id128_t) -> c_int;
    pub fn sd_id128_get_machine(ret: *mut sd_id128_t) -> c_int;
    pub fn sd_id128_get_machine_app_specific(app_id: sd_id128_t, ret: *mut sd_id128_t) -> c_int;
    pub fn sd_id128_get_boot(ret: *mut sd_id128_t) -> c_int;
    #[cfg(feature = "systemd_v240")]
    pub fn sd_id128_get_boot_app_specific(app_id: sd_id128_t, ret: *mut sd_id128_t) -> c_int;
}
