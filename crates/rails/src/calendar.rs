//! Fedwire Funds Service business days, operating hours and cutoffs.
//!
//! The service opens at 9:00 p.m. ET on the preceding calendar day and closes
//! at 7:00 p.m. ET; customer (third-party) transfers must be sent by 6:00 p.m.
//! ET. It is closed on weekends and Federal Reserve holidays. When a holiday
//! falls on a Sunday the Fed observes it on Monday; when it falls on a
//! Saturday the Fed is open the preceding Friday.
//!
//! A wire that misses the cutoff is not an error: it is queued with the next
//! business day as its value date.

use chrono::{DateTime, Datelike, Duration, NaiveDate, NaiveTime, TimeZone, Utc, Weekday};
use chrono_tz::America::New_York;

/// Last time a customer transfer can be sent for same-day value (ET).
pub const CUSTOMER_CUTOFF: NaiveTime = match NaiveTime::from_hms_opt(18, 0, 0) {
    Some(t) => t,
    None => panic!("valid time"),
};
/// The next business day's window opens at this time on the previous evening (ET).
pub const OPENS_PREVIOUS_EVENING: NaiveTime = match NaiveTime::from_hms_opt(21, 0, 0) {
    Some(t) => t,
    None => panic!("valid time"),
};

/// How strictly the service applies Fedwire hours.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HoursMode {
    /// Real operating hours, cutoffs and holidays.
    Enforce,
    /// Always open (demos and tests).
    AlwaysOpen,
}

/// Federal Reserve holidays (dates the Fedwire Funds Service is closed).
/// Computed from the rules, so there is no hard-coded list to go stale.
pub fn is_fed_holiday(d: NaiveDate) -> bool {
    let y = d.year();
    let fixed = |m: u32, day: u32| NaiveDate::from_ymd_opt(y, m, day);
    let observed = |date: Option<NaiveDate>| {
        // Sunday holidays move to Monday; Saturday holidays are not observed.
        date.and_then(|h| match h.weekday() {
            Weekday::Sun => h.succ_opt(),
            Weekday::Sat => None,
            _ => Some(h),
        })
    };
    let nth = |m: u32, wd: Weekday, n: u8| NaiveDate::from_weekday_of_month_opt(y, m, wd, n);
    let last_monday_may = (1..=5)
        .rev()
        .find_map(|n| NaiveDate::from_weekday_of_month_opt(y, 5, Weekday::Mon, n));

    let holidays = [
        observed(fixed(1, 1)),    // New Year's Day
        nth(1, Weekday::Mon, 3),  // Martin Luther King Jr. Day
        nth(2, Weekday::Mon, 3),  // Washington's Birthday
        last_monday_may,          // Memorial Day
        observed(fixed(6, 19)),   // Juneteenth
        observed(fixed(7, 4)),    // Independence Day
        nth(9, Weekday::Mon, 1),  // Labor Day
        nth(10, Weekday::Mon, 2), // Columbus Day
        observed(fixed(11, 11)),  // Veterans Day
        nth(11, Weekday::Thu, 4), // Thanksgiving Day
        observed(fixed(12, 25)),  // Christmas Day
    ];
    holidays.iter().flatten().any(|h| *h == d)
}

pub fn is_business_day(d: NaiveDate) -> bool {
    !matches!(d.weekday(), Weekday::Sat | Weekday::Sun) && !is_fed_holiday(d)
}

pub fn next_business_day(d: NaiveDate) -> NaiveDate {
    let mut n = d + Duration::days(1);
    while !is_business_day(n) {
        n += Duration::days(1);
    }
    n
}

/// The value date a customer wire sent at `now` would get: today if the
/// window for today is open and before the cutoff, else the next business day.
pub fn value_date(now: DateTime<Utc>, mode: HoursMode) -> NaiveDate {
    let et = now.with_timezone(&New_York);
    let today = et.date_naive();
    if mode == HoursMode::AlwaysOpen {
        return today;
    }
    if is_business_day(today) && et.time() < CUSTOMER_CUTOFF {
        return today;
    }
    next_business_day(today)
}

/// Whether a customer wire for `value_date` may be sent at `now`.
/// The window for business day D runs from 21:00 ET on D-1 to 18:00 ET on D.
pub fn can_send(now: DateTime<Utc>, value_date: NaiveDate, mode: HoursMode) -> bool {
    if mode == HoursMode::AlwaysOpen {
        return true;
    }
    if !is_business_day(value_date) {
        return false;
    }
    let closes = New_York
        .from_local_datetime(&value_date.and_time(CUSTOMER_CUTOFF))
        .earliest();
    match (window_opens(value_date), closes) {
        (Some(o), Some(c)) => now >= o && now < c.with_timezone(&Utc),
        _ => false,
    }
}

/// When the window for `value_date` opens, in UTC (for scheduling a retry).
pub fn window_opens(value_date: NaiveDate) -> Option<DateTime<Utc>> {
    let prev = value_date.pred_opt()?;
    New_York
        .from_local_datetime(&prev.and_time(OPENS_PREVIOUS_EVENING))
        .earliest()
        .map(|t| t.with_timezone(&Utc))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(y: i32, m: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, day).expect("valid date")
    }

    fn et(y: i32, m: u32, day: u32, h: u32, min: u32) -> DateTime<Utc> {
        New_York
            .with_ymd_and_hms(y, m, day, h, min, 0)
            .earliest()
            .expect("valid ET time")
            .with_timezone(&Utc)
    }

    #[test]
    fn fed_holidays_2026_and_2027() {
        for h in [
            d(2026, 1, 1),
            d(2026, 1, 19),
            d(2026, 2, 16),
            d(2026, 5, 25),
            d(2026, 6, 19),
            d(2026, 9, 7),
            d(2026, 10, 12),
            d(2026, 11, 11),
            d(2026, 11, 26),
            d(2026, 12, 25),
            d(2027, 7, 5), // July 4 on a Sunday, observed Monday
        ] {
            assert!(is_fed_holiday(h), "{h}");
        }
        // July 4, 2026 is a Saturday: not observed on Friday the 3rd.
        assert!(!is_fed_holiday(d(2026, 7, 3)));
        assert!(is_business_day(d(2026, 7, 3)));
        // Christmas 2027 is a Saturday: Friday the 24th is a business day.
        assert!(is_business_day(d(2027, 12, 24)));
    }

    #[test]
    fn cutoff_rolls_value_date() {
        let mode = HoursMode::Enforce;
        // Monday 7 Dec 2026, 17:55 ET: same day.
        assert_eq!(value_date(et(2026, 12, 7, 17, 55), mode), d(2026, 12, 7));
        // 18:05 ET: next business day.
        assert_eq!(value_date(et(2026, 12, 7, 18, 5), mode), d(2026, 12, 8));
        // Friday after cutoff: Monday.
        assert_eq!(value_date(et(2026, 12, 11, 18, 30), mode), d(2026, 12, 14));
        // Thursday 24 Dec after cutoff: skips Christmas and the weekend.
        assert_eq!(value_date(et(2026, 12, 24, 19, 0), mode), d(2026, 12, 28));
    }

    #[test]
    fn window_opens_the_evening_before() {
        let mode = HoursMode::Enforce;
        let vd = d(2026, 12, 8);
        assert!(!can_send(et(2026, 12, 7, 20, 59), vd, mode));
        assert!(can_send(et(2026, 12, 7, 21, 0), vd, mode));
        assert!(can_send(et(2026, 12, 8, 17, 59), vd, mode));
        assert!(!can_send(et(2026, 12, 8, 18, 0), vd, mode));
        assert!(can_send(et(2026, 12, 8, 23, 0), vd, HoursMode::AlwaysOpen));
    }
}
