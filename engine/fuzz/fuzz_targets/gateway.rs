#![no_main]
libfuzzer_sys::fuzz_target!(
    |input: sentinel_fuzz::gateway::Input| sentinel_fuzz::gateway::run(input)
);
