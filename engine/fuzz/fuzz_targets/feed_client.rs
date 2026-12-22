#![no_main]
libfuzzer_sys::fuzz_target!(|input: sentinel_fuzz::feed::Input| sentinel_fuzz::feed::run(input));
