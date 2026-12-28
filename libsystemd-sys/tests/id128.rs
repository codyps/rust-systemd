use libsystemd_sys::id128::sd_id128_t;
use std::mem::{align_of, size_of};

#[allow(dead_code)]
#[repr(C)]
union Native {
    bytes: [u8; 16],
    qwords: [u64; 2],
}

#[test]
fn layout_matches_the_native_union() {
    assert_eq!(size_of::<sd_id128_t>(), size_of::<Native>());
    assert_eq!(align_of::<sd_id128_t>(), align_of::<Native>());
}
