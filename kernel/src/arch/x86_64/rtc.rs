//! The wall clock: a PC's clock chip (an MC146818), which keeps the date and
//! the time of day.
//!
//! Reading it is a dozen and a half VM exits, and it knows whole seconds
//! only, so it is good for learning what time it is once and no more (see
//! `resource::clock`).
//!
//! Not every VM has the chip, and nothing says which do: QEMU's `microvm`
//! has it unless it runs under KVM, and Firecracker never does. Without it
//! the ports read as all ones, which is no date.
//!
//! Under KVM the host offers the time another way (`pvclock`), finer and
//! cheaper, and that is asked first.

use super::port::{inb, outb};
use crate::platform::WallClock;
use core::sync::atomic::{AtomicBool, Ordering};

static EXPECTED: AtomicBool = AtomicBool::new(false);

const INDEX: u16 = 0x70;
const DATA: u16 = 0x71;

mod register {
    pub const SECONDS: u8 = 0x00;
    pub const MINUTES: u8 = 0x02;
    pub const HOURS: u8 = 0x04;
    pub const DAY: u8 = 0x07;
    pub const MONTH: u8 = 0x08;
    pub const YEAR: u8 = 0x09;
    pub const STATUS_B: u8 = 0x0b;
    pub const CENTURY: u8 = 0x32;
}

/// In status B: numbers are binary rather than two decimal digits.
const BINARY: u8 = 1 << 2;
/// In status B: hours run to 23 rather than to 12 with a flag for afternoon.
const HOURS_24: u8 = 1 << 1;
/// In the hours, on a 12-hour clock: afternoon.
const AFTERNOON: u8 = 1 << 7;

pub fn init(clock: Option<WallClock>) {
    EXPECTED.store(matches!(clock, Some(WallClock::Cmos)), Ordering::Relaxed);
}

fn read(register: u8) -> u8 {
    // SAFETY: these are the clock chip's ports, and reading a register
    // through them changes nothing.
    unsafe {
        outb(INDEX, register);
        inb(DATA)
    }
}

/// What time the host says it is, in nanoseconds since the Unix epoch, or
/// `None` if the machine has no clock that can be asked. This leaves the VM.
///
/// The chip's answer is cut down to the second: the real time is up to a
/// second later.
pub fn wall_clock() -> Option<u64> {
    if let Some(now) = super::pvclock::wall_clock() {
        return Some(now);
    }
    if !EXPECTED.load(Ordering::Relaxed) {
        return None;
    }
    let format = read(register::STATUS_B);
    let number = |raw: u8| {
        if format & BINARY != 0 {
            Some(u64::from(raw))
        } else {
            (raw & 0xf < 10 && raw >> 4 < 10)
                .then(|| u64::from(raw >> 4) * 10 + u64::from(raw & 0xf))
        }
    };

    // The chip moves on while it is read. If the seconds are the same before
    // and after, the rest was read within one second and belongs together.
    for _ in 0..4 {
        let seconds = read(register::SECONDS);
        let minutes = read(register::MINUTES);
        let hours = read(register::HOURS);
        let day = read(register::DAY);
        let month = read(register::MONTH);
        let year = read(register::YEAR);
        let century = read(register::CENTURY);
        if read(register::SECONDS) != seconds {
            continue;
        }

        let mut hour = number(hours & !AFTERNOON)?;
        if format & HOURS_24 == 0 {
            hour = hour % 12 + if hours & AFTERNOON != 0 { 12 } else { 0 };
        }
        let (second, minute) = (number(seconds)?, number(minutes)?);
        let (day, month) = (number(day)?, number(month)?);
        let year = number(century)? * 100 + number(year)?;
        if second > 59 || minute > 59 || hour > 23 {
            return None;
        }
        if !(1..=31).contains(&day) || !(1..=12).contains(&month) || year < 1970 {
            return None;
        }
        let seconds =
            days_since_epoch(year, month, day) * 86_400 + hour * 3600 + minute * 60 + second;
        return Some(seconds * 1_000_000_000);
    }
    None
}

/// The number of days from 1970-01-01 to the given date, which must not be
/// before it.
fn days_since_epoch(year: u64, month: u64, day: u64) -> u64 {
    // Count years from March, so that the leap day comes last.
    let year = if month <= 2 { year - 1 } else { year };
    let era = year / 400;
    let year_of_era = year % 400;
    let day_of_year = (153 * ((month + 9) % 12) + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}
