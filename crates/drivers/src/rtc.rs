use core::sync::atomic::{AtomicBool, Ordering};
use x86_64::instructions::port::Port;

/// CMOS register addresses
const CMOS_ADDR: u16 = 0x70;
const CMOS_DATA: u16 = 0x71;

/// CMOS register offsets
const REG_SECOND: u8 = 0x00;
const REG_MINUTE: u8 = 0x02;
const REG_HOUR: u8 = 0x04;
const REG_DAY: u8 = 0x07;
const REG_MONTH: u8 = 0x08;
const REG_YEAR: u8 = 0x09;
const REG_STATUS_A: u8 = 0x0A;
const REG_STATUS_B: u8 = 0x0B;

/// CMOS status bits
const STATUS_UPDATE_IN_PROGRESS: u8 = 0x80;
const NMI_DISABLE: u8 = 0x80;
const STATUS_B_24H: u8 = 0x02;
const STATUS_B_BINARY: u8 = 0x04;
const HOUR_PM: u8 = 0x80;

static RTC_INITIALIZED: AtomicBool = AtomicBool::new(false);
static RTC_EPOCH_SECS: vahi_hal::sync::IrqSafeMutex<u64> = vahi_hal::sync::IrqSafeMutex::new(0);

/// Read from CMOS register
fn cmos_read(reg: u8) -> u8 {
    let mut addr: Port<u8> = Port::new(CMOS_ADDR);
    let mut data: Port<u8> = Port::new(CMOS_DATA);
    unsafe {
        addr.write(reg | NMI_DISABLE);
        data.read()
    }
}

/// Check if RTC is updating
fn is_updating() -> bool {
    cmos_read(REG_STATUS_A) & STATUS_UPDATE_IN_PROGRESS != 0
}

/// Convert BCD to binary
fn bcd_to_binary(bcd: u8) -> u8 {
    (bcd & 0x0F) + ((bcd >> 4) * 10)
}

/// Decode a CMOS time byte: status register B bit 2 selects binary over BCD.
fn decode(raw: u8, binary: bool) -> u8 {
    if binary {
        raw
    } else {
        bcd_to_binary(raw)
    }
}

/// Decode the hour register, honouring status register B bit 1 (12/24 h).
/// In 12 h mode bit 7 of the register is the PM flag.
fn decode_hour(raw: u8, binary: bool, hour24: bool) -> u8 {
    let pm = raw & HOUR_PM != 0;
    let hour = decode(raw & !HOUR_PM, binary);
    if hour24 {
        return hour;
    }
    let hour = hour % 12;
    if pm {
        hour + 12
    } else {
        hour
    }
}

/// Read time from CMOS RTC
fn cmos_read_time() -> (u64, u64) {
    let status_b = cmos_read(REG_STATUS_B);
    let binary = status_b & STATUS_B_BINARY != 0;
    let hour24 = status_b & STATUS_B_24H != 0;

    let (mut second, mut minute, mut hour, mut day, mut month, mut year);
    loop {
        while is_updating() {}
        second = decode(cmos_read(REG_SECOND), binary);
        minute = decode(cmos_read(REG_MINUTE), binary);
        hour = decode_hour(cmos_read(REG_HOUR), binary, hour24);
        day = decode(cmos_read(REG_DAY), binary);
        month = decode(cmos_read(REG_MONTH), binary);
        year = decode(cmos_read(REG_YEAR), binary);
        while is_updating() {}
        let second2 = decode(cmos_read(REG_SECOND), binary);
        if second == second2 {
            break;
        }
    }

    let year_full = 2000u64 + year as u64;

    let days_since_epoch = days_from_ymd(year_full, month as u64, day as u64);
    let total_secs =
        days_since_epoch * 86400 + (hour as u64) * 3600 + (minute as u64) * 60 + second as u64;
    (total_secs, 0)
}

/// Calculate days since epoch from year/month/day
fn days_from_ymd(year: u64, month: u64, day: u64) -> u64 {
    let y = if month <= 2 { year - 1 } else { year };
    let m = if month <= 2 { month + 12 } else { month };
    let era = y / 400;
    let yoe = y - era * 400;
    let doy = (153 * (m - 3) + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    // The civil-day sum counts from 0000-03-01; 719468 days bring it to 1970-01-01.
    era * 146097 + doe - 719_468
}

/// Initialize RTC with error handling
/// Returns Ok(()) on success, Err(()) on failure
pub fn init() -> Result<(), ()> {
    let (secs, _) = cmos_read_time();
    let mut epoch = RTC_EPOCH_SECS.lock();
    *epoch = secs;
    RTC_INITIALIZED.store(true, Ordering::SeqCst);
    Ok(())
}

/// Cleanup RTC state
pub fn cleanup() {
    RTC_INITIALIZED.store(false, Ordering::SeqCst);
}

/// Read real-time clock
/// Returns (seconds, nanoseconds) since epoch
pub fn read_realtime() -> (i64, i64) {
    if !RTC_INITIALIZED.load(Ordering::SeqCst) {
        return (0, 0);
    }
    let epoch_base = *RTC_EPOCH_SECS.lock();
    let ticks = crate::get_ticks();
    let elapsed_ms = ticks * 10;
    let total_secs = epoch_base + (elapsed_ms / 1000);
    let remaining_ns = (elapsed_ms % 1000) * 1_000_000;
    (total_secs as i64, remaining_ns as i64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn days_from_ymd_matches_known_dates() {
        assert_eq!(days_from_ymd(1970, 1, 1), 0);
        assert_eq!(days_from_ymd(2000, 1, 1), 10_957);
        assert_eq!(days_from_ymd(1970, 3, 1), 59);
        // 2024 is a leap year: 2024-01-01 + 59 days is 2024-02-29.
        assert_eq!(days_from_ymd(2024, 1, 1), 19_723);
        assert_eq!(days_from_ymd(2024, 2, 29), 19_782);
        assert_eq!(days_from_ymd(2024, 3, 1), 19_783);
        // Century leap year (divisible by 400).
        assert_eq!(days_from_ymd(2000, 2, 29), 11_016);
    }

    #[test]
    fn cmos_decode_honours_binary_bit() {
        assert_eq!(decode(0x59, false), 59);
        assert_eq!(decode(0x59, true), 0x59);
        assert_eq!(decode(0x23, false), 23);
    }

    #[test]
    fn cmos_hour_decode_honours_12h_and_pm() {
        assert_eq!(decode_hour(0x13, false, true), 13);
        // 12 h BCD: PM flag lives in bit 7.
        assert_eq!(decode_hour(HOUR_PM | 0x01, false, false), 13);
        assert_eq!(decode_hour(0x12, false, false), 0);
        assert_eq!(decode_hour(HOUR_PM | 0x12, false, false), 12);
        assert_eq!(decode_hour(HOUR_PM | 7, true, false), 19);
    }
}

