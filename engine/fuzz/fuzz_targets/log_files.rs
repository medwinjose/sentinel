#![no_main]
libfuzzer_sys::fuzz_target!(|input: sentinel_fuzz::log::Input| sentinel_fuzz::log::run(input));
