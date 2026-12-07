//! Amounts in Fed messages are decimal strings ("1050.25"). Converting them
//! to and from integer minor units must be exact: no float is involved, no
//! digit is dropped or rounded, and anything malformed is refused.

use proptest::prelude::*;
use rails::iso20022::{format_minor, parse_minor};

proptest! {
    #![proptest_config(ProptestConfig::with_cases(5_000))]

    /// format then parse gives back the same integer, for cents and for
    /// USDC's 6 decimals, across the whole non-negative i64 range.
    #[test]
    fn format_parse_round_trip(minor in 0i64..=i64::MAX, six in any::<bool>()) {
        let d = if six { 6 } else { 2 };
        let s = format_minor(minor, d);
        prop_assert_eq!(parse_minor(&s, d).expect("parses"), minor, "{}", s);
    }

    /// Parsing matches exact integer arithmetic on the digits.
    #[test]
    fn parse_matches_integer_arithmetic(int in 0u64..=92_233_720_368_547u64, frac in 0u32..100, digits in 0usize..=2) {
        let frac_s = match digits { 0 => String::new(), 1 => format!("{}", frac % 10), _ => format!("{frac:02}") };
        let s = if digits == 0 { int.to_string() } else { format!("{int}.{frac_s}") };
        let expected = i128::from(int) * 100 + match digits { 0 => 0, 1 => i128::from(frac % 10) * 10, _ => i128::from(frac) };
        prop_assert_eq!(i128::from(parse_minor(&s, 2).expect("parses")), expected, "{}", s);
    }

    /// More fractional digits than the currency has is refused, never rounded.
    #[test]
    fn sub_cent_amounts_are_refused(int in 0u32..1_000_000, extra in 1u32..10) {
        let s = format!("{int}.12{extra}");
        prop_assert!(parse_minor(&s, 2).is_err(), "{} should be refused", s);
    }
}

#[test]
fn malformed_amounts_are_refused() {
    for s in [
        "",
        ".",
        "1.",
        ".5",
        "-1.00",
        "+1.00",
        "1e3",
        "1E3",
        "1,000.00",
        " 1.00",
        "1.00 ",
        "0x10",
        "NaN",
        "inf",
        "1.0.0",
        "١٢",
        "99999999999999999999.00",
    ] {
        assert!(parse_minor(s, 2).is_err(), "{s:?} should be refused");
    }
    // The largest representable amount parses; one cent more overflows.
    assert_eq!(parse_minor("92233720368547758.07", 2).ok(), Some(i64::MAX));
    assert!(parse_minor("92233720368547758.08", 2).is_err());
}

#[test]
fn formatting_is_canonical() {
    assert_eq!(format_minor(0, 2), "0.00");
    assert_eq!(format_minor(5, 2), "0.05");
    assert_eq!(format_minor(105_025, 2), "1050.25");
    assert_eq!(format_minor(1, 6), "0.000001");
    assert_eq!(format_minor(i64::MAX, 2), "92233720368547758.07");
}
