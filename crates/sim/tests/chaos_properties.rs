//! Fuzz the whole engine: random seeds and fault rates. With the correct
//! recovery logic, no combination may ever produce an invariant violation.

use proptest::prelude::*;
use rails::fedwire_sim::FaultConfig;
use sim::{run, SimConfig};

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    #[test]
    fn no_violations_under_any_fault_mix(
        seed in any::<u64>(),
        fail_before in 0.0f64..0.3,
        drop_response in 0.0f64..0.3,
        reject in 0.0f64..0.3,
        crash in 0.0f64..0.3,
        retry in 0.0f64..0.5,
    ) {
        let r = run(&SimConfig {
            seed,
            payments: 300,
            faults: FaultConfig { fail_before, drop_response, reject },
            crash_after_send: crash,
            client_retry: retry,
            ..SimConfig::default()
        });
        prop_assert!(r.violations.is_empty(), "seed={} {:?}", seed, r.violations);
    }
}
