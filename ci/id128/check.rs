// Compile the binding directly so the cross-test needs only the systemd headers.
use std::os::raw::{c_char, c_int};

#[path = "../../libsystemd-sys/src/id128.rs"]
pub mod id128;
use id128::sd_id128_t;

extern "C" {
    fn check_id(expected: *const u8, id: sd_id128_t, usec: u64) -> c_int;
}

#[test]
fn passes_id_by_value() {
    let bytes = *b"0123456789abcdef";
    let id = sd_id128_t { bytes };
    // SAFETY: expected points to 16 live bytes for the duration of the call.
    assert_eq!(
        unsafe { check_id(bytes.as_ptr(), id, 0x123456789abcdef0) },
        1
    );
}
