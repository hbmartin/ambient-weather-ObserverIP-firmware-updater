#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| observerip_fuzz::read_request_filename(data));
