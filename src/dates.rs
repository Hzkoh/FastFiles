//! Date groups like those of Windows Explorer: "Today", "Yesterday", "Last week".

use windows_sys::Win32::Foundation::{FILETIME, SYSTEMTIME};
use windows_sys::Win32::Globalization::{GetLocaleInfoEx, LOCALE_IFIRSTDAYOFWEEK, LOCALE_RETURN_NUMBER};
use windows_sys::Win32::System::SystemInformation::GetSystemTimeAsFileTime;
use windows_sys::Win32::System::Time::{
    FileTimeToSystemTime, SystemTimeToFileTime, SystemTimeToTzSpecificLocalTime, TzSpecificLocalTimeToSystemTime,
};

/// One day in the 100 ns steps of Windows file times.
const DAY: u64 = 864_000_000_000;

/// From old to new. The place in this list is the number of the group.
const TITLES: [&str; 10] = [
    "No date",
    "A long time ago",
    "Earlier this year",
    "Last month",
    "Earlier this month",
    "Last week",
    "Earlier this week",
    "Yesterday",
    "Today",
    "In the future",
];

pub fn title(group: u32) -> &'static str {
    TITLES.get(group as usize).copied().unwrap_or(TITLES[0])
}

/// When each group starts, seen from one moment.
pub struct Dates([u64; TITLES.len()]);

impl Dates {
    pub fn now() -> Self {
        let mut now = FILETIME::default();
        // SAFETY: valid pointer.
        unsafe { GetSystemTimeAsFileTime(&mut now) };
        Self::at(number(now), first_day_of_week())
    }

    /// `first_day`: 0 is Monday, 6 is Sunday.
    fn at(now: u64, first_day: u64) -> Self {
        let local = to_local(now);
        let today = number_of(&local) / DAY;
        // Windows counts from 1601-01-01, which was a Monday.
        let week = today - (today % 7 + 7 - first_day) % 7;
        let first_of = |year: u16, month: u16| {
            to_utc(&SYSTEMTIME { wYear: year, wMonth: month, wDay: 1, ..Default::default() })
        };
        let (year, month) = (local.wYear, local.wMonth);
        let last_month = if month == 1 { first_of(year - 1, 12) } else { first_of(year, month - 1) };
        let day = |day: u64| to_utc(&split(day * DAY));
        Self([
            0,
            1,
            first_of(year, 1),
            last_month,
            first_of(year, month),
            day(week - 7),
            day(week),
            day(today - 1),
            day(today),
            day(today + 1),
        ])
    }

    /// The newest group that had started at this time.
    pub fn group(&self, time: u64) -> u32 {
        self.0.iter().rposition(|&start| start <= time).unwrap_or(0) as u32
    }
}

/// 0 if there is no such time.
pub fn from_local(year: u16, month: u16, day: u16, hour: u16, minute: u16, second: u16) -> u64 {
    to_utc(&SYSTEMTIME {
        wYear: year,
        wMonth: month,
        wDay: day,
        wHour: hour,
        wMinute: minute,
        wSecond: second,
        ..Default::default()
    })
}

fn number(time: FILETIME) -> u64 {
    u64::from(time.dwHighDateTime) << 32 | u64::from(time.dwLowDateTime)
}

fn split(time: u64) -> SYSTEMTIME {
    let time = FILETIME { dwLowDateTime: time as u32, dwHighDateTime: (time >> 32) as u32 };
    let mut out = SYSTEMTIME::default();
    // SAFETY: valid pointers. An impossible time leaves the default.
    unsafe { FileTimeToSystemTime(&time, &mut out) };
    out
}

fn number_of(time: &SYSTEMTIME) -> u64 {
    let mut out = FILETIME::default();
    // SAFETY: as above.
    unsafe { SystemTimeToFileTime(time, &mut out) };
    number(out)
}

fn to_local(time: u64) -> SYSTEMTIME {
    let mut out = SYSTEMTIME::default();
    // SAFETY: valid pointers; null means the current time zone.
    unsafe { SystemTimeToTzSpecificLocalTime(std::ptr::null(), &split(time), &mut out) };
    out
}

fn to_utc(local: &SYSTEMTIME) -> u64 {
    let mut out = SYSTEMTIME::default();
    // SAFETY: as above.
    unsafe { TzSpecificLocalTimeToSystemTime(std::ptr::null(), local, &mut out) };
    number_of(&out)
}

/// From the region settings of Windows. 0 is Monday.
fn first_day_of_week() -> u64 {
    let mut day = 0u32;
    // SAFETY: with LOCALE_RETURN_NUMBER Windows writes one u32, which is two UTF-16 units.
    let written = unsafe {
        GetLocaleInfoEx(
            std::ptr::null(),
            LOCALE_IFIRSTDAYOFWEEK | LOCALE_RETURN_NUMBER,
            (&raw mut day).cast(),
            2,
        )
    };
    if written > 0 && day < 7 { u64::from(day) } else { 0 }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn local(year: u16, month: u16, day: u16, hour: u16, minute: u16) -> u64 {
        to_utc(&SYSTEMTIME { wYear: year, wMonth: month, wDay: day, wHour: hour, wMinute: minute, ..Default::default() })
    }

    #[test]
    fn groups_like_explorer() {
        // A Thursday.
        let dates = Dates::at(local(2026, 12, 24, 15, 30), 0);
        let group = |time| title(dates.group(time));
        assert_eq!(group(local(2026, 12, 25, 0, 0)), "In the future");
        assert_eq!(group(local(2026, 12, 24, 23, 59)), "Today");
        assert_eq!(group(local(2026, 12, 24, 0, 0)), "Today");
        assert_eq!(group(local(2026, 12, 23, 23, 59)), "Yesterday");
        assert_eq!(group(local(2026, 12, 22, 23, 59)), "Earlier this week");
        assert_eq!(group(local(2026, 12, 21, 0, 0)), "Earlier this week");
        assert_eq!(group(local(2026, 12, 20, 23, 59)), "Last week");
        assert_eq!(group(local(2026, 12, 14, 0, 0)), "Last week");
        assert_eq!(group(local(2026, 12, 13, 23, 59)), "Earlier this month");
        assert_eq!(group(local(2026, 11, 30, 23, 59)), "Last month");
        assert_eq!(group(local(2026, 10, 31, 12, 0)), "Earlier this year");
        assert_eq!(group(local(2025, 12, 31, 23, 59)), "A long time ago");
        assert_eq!(group(0), "No date");
    }

    #[test]
    fn edges_of_week_and_year() {
        // On a Monday, yesterday belongs to last week but is still "Yesterday".
        let monday = Dates::at(local(2026, 12, 21, 9, 0), 0);
        assert_eq!(title(monday.group(local(2026, 12, 20, 9, 0))), "Yesterday");
        assert_eq!(title(monday.group(local(2026, 12, 19, 9, 0))), "Last week");
        // Where weeks start on Sunday.
        let american = Dates::at(local(2026, 12, 24, 9, 0), 6);
        assert_eq!(title(american.group(local(2026, 12, 20, 9, 0))), "Earlier this week");
        assert_eq!(title(american.group(local(2026, 12, 19, 9, 0))), "Last week");
        // In January, last month is in another year.
        let january = Dates::at(local(2027, 1, 20, 9, 0), 0);
        assert_eq!(title(january.group(local(2026, 12, 5, 9, 0))), "Last month");
        assert_eq!(title(january.group(local(2026, 11, 5, 9, 0))), "A long time ago");
        // Last week can reach into last month, which leaves nothing for "Earlier this month".
        let early = Dates::at(local(2026, 12, 2, 9, 0), 0);
        assert_eq!(title(early.group(local(2026, 11, 24, 9, 0))), "Last week");
        assert_eq!(title(early.group(local(2026, 11, 20, 9, 0))), "Last month");
    }
}
