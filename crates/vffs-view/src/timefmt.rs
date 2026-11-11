//! Wall-clock parsing and formatting (UTC, RFC 3339) without a date crate.

const NS: i64 = 1_000_000_000;

/// Days since 1970-01-01 for a proleptic Gregorian date (Howard Hinnant).
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + if m <= 2 { 1 } else { 0 }, m, d)
}

/// UTC calendar fields of a time: (year, month, day, hour, minute, second).
pub fn civil(t_ns: i64) -> (i64, i64, i64, i64, i64, i64) {
    let secs = t_ns.div_euclid(NS);
    let (y, mo, d) = civil_from_days(secs.div_euclid(86_400));
    let s = secs.rem_euclid(86_400);
    (y, mo, d, s / 3600, s / 60 % 60, s % 60)
}

/// `2026-11-10T12:34:56.789Z`
pub fn format(t_ns: i64) -> String {
    if t_ns == i64::MIN {
        return "-".into();
    }
    let secs = t_ns.div_euclid(NS);
    let ms = t_ns.rem_euclid(NS) / 1_000_000;
    let (y, mo, d) = civil_from_days(secs.div_euclid(86_400));
    let s = secs.rem_euclid(86_400);
    format!("{y:04}-{mo:02}-{d:02}T{:02}:{:02}:{:02}.{ms:03}Z", s / 3600, s / 60 % 60, s % 60)
}

/// Seconds, possibly fractional, as ns.
pub fn parse_secs(s: &str) -> Option<i64> {
    let s = s.trim().trim_end_matches('s');
    let v: f64 = s.parse().ok()?;
    v.is_finite().then(|| (v * NS as f64).round() as i64)
}

/// RFC 3339 in UTC (`Z`) or with a `±HH:MM` offset; or Unix seconds.
pub fn parse_abs(s: &str) -> Option<i64> {
    let s = s.trim();
    if !s.contains('-') || s.starts_with('-') {
        return parse_secs(s);
    }
    let (date, rest) = s.split_once(['T', ' '])?;
    let mut dp = date.splitn(3, '-').map(|x| x.parse::<i64>().ok());
    let (y, mo, d) = (dp.next()??, dp.next()??, dp.next()??);
    let (time, off) = if let Some(t) = rest.strip_suffix('Z') {
        (t, 0)
    } else if let Some(i) = rest.rfind(['+', '-']) {
        let (t, o) = rest.split_at(i);
        let sign = if o.starts_with('-') { -1 } else { 1 };
        let (oh, om) = o[1..].split_once(':')?;
        (t, sign * (oh.parse::<i64>().ok()? * 3600 + om.parse::<i64>().ok()? * 60))
    } else {
        (rest, 0)
    };
    let mut tp = time.splitn(3, ':');
    let h: i64 = tp.next()?.parse().ok()?;
    let mi: i64 = tp.next()?.parse().ok()?;
    let sec = parse_secs(tp.next().unwrap_or("0"))?;
    let secs = days_from_civil(y, mo, d) * 86_400 + h * 3600 + mi * 60 - off;
    Some(secs * NS + sec)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip() {
        let t = parse_abs("2026-11-10T12:34:56.789Z").unwrap();
        assert_eq!(format(t), "2026-11-10T12:34:56.789Z");
        assert_eq!(parse_abs("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(parse_abs("2000-03-01T01:00:00+01:00"), Some(951_868_800 * NS));
        assert_eq!(parse_abs("1731240000.5"), Some(1_731_240_000_500_000_000));
        assert_eq!(format(-1), "1969-12-31T23:59:59.999Z");
    }
}
