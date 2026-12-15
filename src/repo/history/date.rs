//! Git's default date uses the offset recorded in the object, even if the
//! viewer's time zone or the local daylight saving rules have changed.
use super::*;

pub(super) fn display(person: &Value) -> Result<String> {
    let time = person["time"].as_i64().context("invalid timestamp")?;
    let tz = string(&person["tz"])?;
    let offset = tz.parse::<i64>()?;
    ensure!((-9999..=9999).contains(&offset), "invalid time zone");
    let seconds = 3600 * (offset / 100) + 60 * (offset % 100);
    // Split before applying the offset to handle the full timestamp range.
    let clock = time.rem_euclid(86400) + seconds;
    let days = time.div_euclid(86400) + clock.div_euclid(86400);
    let clock = clock.rem_euclid(86400);
    let day_name = ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"][days.rem_euclid(7) as usize];
    let (year, month, day) = civil_date(days);
    let hour = clock / 3600;
    let minute = clock / 60 % 60;
    let second = clock % 60;
    Ok(format!(
        "{day_name} {month} {day} {hour:02}:{minute:02}:{second:02} {year} {tz}"
    ))
}

fn civil_date(unix_days: i64) -> (i64, &'static str, i64) {
    // 719162 days from 0001-01-01 through 1969-12-31. A Gregorian 400-year
    // cycle contains 97 leap years. Keep the final leap day in its cycle.
    let days = unix_days + 719162;
    let mut year = days.div_euclid(146097) * 400 + 1;
    let mut remaining = days.rem_euclid(146097);
    for (span, length, limit) in [(100, 36524, 3), (4, 1461, 24), (1, 365, 3)] {
        let cycles = (remaining / length).min(limit);
        remaining -= cycles * length;
        year += cycles * span;
    }
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    for (month, length) in [
        ("Jan", 31),
        ("Feb", 28 + i64::from(leap)),
        ("Mar", 31),
        ("Apr", 30),
        ("May", 31),
        ("Jun", 30),
        ("Jul", 31),
        ("Aug", 31),
        ("Sep", 30),
        ("Oct", 31),
        ("Nov", 30),
    ] {
        if remaining < length {
            return (year, month, remaining + 1);
        }
        remaining -= length;
    }
    (year, "Dec", remaining + 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn date_keeps_recorded_offset() -> Result<()> {
        for (time, tz, expected) in [
            (1797287684_i64, "+0900", "Tue Dec 15 07:34:44 2026 +0900"),
            (0, "-0330", "Wed Dec 31 20:30:00 1969 -0330"),
            (-1, "+0545", "Thu Jan 1 05:44:59 1970 +0545"),
            (951782400, "+0000", "Tue Feb 29 00:00:00 2000 +0000"),
            (4107542400, "+0000", "Mon Mar 1 00:00:00 2100 +0000"),
        ] {
            assert_eq!(display(&json!({"time":time, "tz":tz}))?, expected);
        }
        Ok(())
    }
}
