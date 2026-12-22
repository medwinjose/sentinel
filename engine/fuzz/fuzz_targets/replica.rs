#![no_main]
libfuzzer_sys::fuzz_target!(
    |input: sentinel_fuzz::replica::Input| sentinel_fuzz::replica::run(input)
);
