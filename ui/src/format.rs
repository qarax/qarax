//! How numbers and times read in the UI.

use chrono::{DateTime, Local, Utc};

const GIB: f64 = (1u64 << 30) as f64;
const MIB: f64 = (1u64 << 20) as f64;

/// "32 GiB", "1.5 GiB", "512 MiB".
pub fn bytes(bytes: i64) -> String {
    let bytes = bytes as f64;
    if bytes >= GIB {
        let gib = bytes / GIB;
        if (gib - gib.round()).abs() < 0.05 {
            format!("{} GiB", gib.round())
        } else {
            format!("{gib:.1} GiB")
        }
    } else {
        format!("{} MiB", (bytes / MIB).round())
    }
}

/// "6 of 16" with the unit of the total: "12 of 32 GiB".
pub fn bytes_of(used: i64, total: i64) -> String {
    let total_text = bytes(total);
    let unit = total_text.rsplit(' ').next().unwrap_or_default();
    let divisor = if unit == "GiB" { GIB } else { MIB };
    let used = used as f64 / divisor;
    let used = if used >= 10.0 || (used - used.round()).abs() < 0.05 {
        format!("{}", used.round())
    } else {
        format!("{used:.1}")
    };
    format!("{used} of {total_text}")
}

pub fn vcpus(count: i64) -> String {
    if count == 1 {
        "1 vCPU".into()
    } else {
        format!("{count} vCPUs")
    }
}

/// The time of day an event happened, in the viewer's time zone.
pub fn clock(at: DateTime<Utc>) -> String {
    at.with_timezone(&Local).format("%H:%M:%S").to_string()
}

/// "just now", "4 min ago", "3 h ago", "2 days ago".
pub fn ago(at: DateTime<Utc>, now: DateTime<Utc>) -> String {
    let seconds = (now - at).num_seconds().max(0);
    match seconds {
        0..60 => "just now".into(),
        60..3600 => format!("{} min ago", seconds / 60),
        3600..86400 => format!("{} h ago", seconds / 3600),
        _ => {
            let days = seconds / 86400;
            if days == 1 {
                "a day ago".into()
            } else {
                format!("{days} days ago")
            }
        }
    }
}

/// "45 s", "10 min", "2 h", "1 h 30 min".
pub fn duration(seconds: i64) -> String {
    match seconds {
        ..60 => format!("{seconds} s"),
        60..3600 => format!("{} min", seconds / 60),
        _ if seconds % 3600 == 0 => format!("{} h", seconds / 3600),
        _ => format!("{} h {} min", seconds / 3600, seconds % 3600 / 60),
    }
}

/// Bytes a second, in the largest whole binary unit: "0 B/s", "1.2 MiB/s".
pub fn rate(bytes_per_second: f64) -> String {
    let mut value = bytes_per_second;
    for unit in ["B/s", "KiB/s", "MiB/s"] {
        if value < 1024. {
            return match value {
                ..10. if unit != "B/s" => format!("{value:.1} {unit}"),
                _ => format!("{value:.0} {unit}"),
            };
        }
        value /= 1024.;
    }
    format!("{value:.1} GiB/s")
}

/// A countdown short enough for a ring's middle: "42s", "7m", "2h".
pub fn countdown(seconds: i64) -> String {
    match seconds {
        ..60 => format!("{seconds}s"),
        60..3600 => format!("{}m", seconds / 60),
        _ => format!("{}h", seconds / 3600),
    }
}

/// "web-1", "web-1 and web-2", "web-1, web-2 and 3 more".
pub fn names<'a>(names: impl IntoIterator<Item = &'a str>) -> String {
    let names: Vec<&str> = names.into_iter().collect();
    let shown = &names[..names.len().min(2)];
    let rest = names.len() - shown.len();
    if rest > 0 {
        format!("{} and {rest} more", shown.join(", "))
    } else {
        shown.join(" and ")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bytes_read_in_the_largest_whole_unit() {
        assert_eq!(bytes(32 << 30), "32 GiB");
        assert_eq!(bytes(3 << 29), "1.5 GiB");
        assert_eq!(bytes(512 << 20), "512 MiB");
        assert_eq!(bytes_of(12 << 30, 32 << 30), "12 of 32 GiB");
        assert_eq!(bytes_of(3 << 29, 4 << 30), "1.5 of 4 GiB");
    }
}
