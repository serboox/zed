const SECONDS_IN_A_DAY: i64 = 86_400;

/// The day that many days after 1970-01-01, as `YYYY-MM-DD`.
pub(crate) fn date_text(days: i64) -> String {
    // Counted in eras of 400 years that begin on a 1 March, so that a leap day is
    // the last day of its year.
    let days = days + 719_468;
    let era = days.div_euclid(146_097);
    let day_of_era = days.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_from_march = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_from_march + 2) / 5 + 1;
    let month = if month_from_march < 10 {
        month_from_march + 3
    } else {
        month_from_march - 9
    };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}")
}

/// `HH:MM:SS` and as many digits after the point as `scale` asks for.
pub(crate) fn time_text(second_of_day: i64, nanoseconds: u32, scale: usize) -> String {
    let mut text = format!(
        "{:02}:{:02}:{:02}",
        second_of_day / 3_600,
        second_of_day / 60 % 60,
        second_of_day % 60
    );
    if scale > 0 {
        let digits = format!("{nanoseconds:09}");
        text.push('.');
        text.push_str(digits.get(..scale.min(9)).unwrap_or(&digits));
    }
    text
}

pub(crate) fn timestamp_text(seconds: i64, nanoseconds: u32, scale: usize) -> String {
    format!(
        "{} {}",
        date_text(seconds.div_euclid(SECONDS_IN_A_DAY)),
        time_text(seconds.rem_euclid(SECONDS_IN_A_DAY), nanoseconds, scale)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_day_is_counted_from_1970() {
        for (days, text) in [
            (0, "1970-01-01"),
            (-1, "1969-12-31"),
            (17_982, "2019-03-27"),
            (18_321, "2020-02-29"),
            (18_322, "2020-03-01"),
            (-25_509, "1900-02-28"),
            (-25_508, "1900-03-01"),
            (-719_162, "0001-01-01"),
            (2_932_896, "9999-12-31"),
        ] {
            assert_eq!(date_text(days), text);
        }
    }

    #[test]
    fn a_moment_keeps_the_digits_it_was_stored_with() {
        assert_eq!(
            timestamp_text(1_611_871_777, 123_456_789, 9),
            "2021-01-28 22:09:37.123456789"
        );
        assert_eq!(
            timestamp_text(1_611_871_777, 123_456_789, 3),
            "2021-01-28 22:09:37.123"
        );
        assert_eq!(timestamp_text(-1, 500_000_000, 0), "1969-12-31 23:59:59");
        assert_eq!(time_text(82_919, 0, 2), "23:01:59.00");
    }
}
