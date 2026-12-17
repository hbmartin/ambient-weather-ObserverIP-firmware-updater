#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| observerip_fuzz::search_reply(data));
