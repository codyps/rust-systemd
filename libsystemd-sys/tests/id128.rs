use libsystemd_sys::id128::sd_id128_t;
use std::mem::{align_of, size_of};

#[test]
fn native_layout() {
    assert_eq!(size_of::<sd_id128_t>(), 16);
    assert_eq!(align_of::<sd_id128_t>(), align_of::<u64>());
}

#[test]
fn both_fields_support_byte_access_and_bytewise_ordering() {
    let mut id = sd_id128_t {
        qwords: [
            u64::from_ne_bytes(*b"01234567"),
            u64::from_ne_bytes(*b"89abcdef"),
        ],
    };
    let original = sd_id128_t {
        bytes: *b"0123456789abcdef",
    };
    assert_eq!(id.as_bytes(), b"0123456789abcdef");
    assert!(id == original);
    id.as_bytes_mut()[..2].copy_from_slice(b"10");
    assert!(id > original);
}
