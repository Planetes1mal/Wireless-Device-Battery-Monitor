//! Havit Houyi mice (M4 Pro X and the same family) on the "2.4G Wireless Receiver" 32C2:0027.
//!
//! Local driver, not in upstream. Protocol read from Houyi's own software (its dongle driver, command
//! GetDeviceInfo) and checked on an M4 Pro X: the vendor collection FF0F:0001 takes a 16-byte output
//! report and answers on a 32-byte input report that repeats the first two bytes:
//!
//!   request  output  0E 20 00 ... 00       (report id 0E, command 20; the same read the Houyi app sends)
//!   reply    input   0E 20 .. .. .. .. .. .. B0 B1 B2 B3 ...
//!            B0: bit 7 = charging, bits 0..6 = level in %      B1: bit 7 = device online
//!            B2 / B3: the same pair for the second slot of the receiver (a keyboard), not read here
//!
//! Only this read is sent. Other input reports (type 60..63, pushed by the receiver) are skipped.
use crate::device::{DeviceKind, DeviceStatus, PollContext};
use crate::hid::HidDev;
use crate::util::hex4;

const VID: u16 = 0x32C2;
const PID: u16 = 0x0027;
const REPORT_ID: u8 = 0x0E;
const CMD_DEVICE_INFO: u8 = 0x20;
const WAIT_MS: u32 = 1500;

pub fn request() -> [u8; 16] {
    let mut r = [0u8; 16];
    r[0] = REPORT_ID;
    r[1] = CMD_DEVICE_INFO;
    r
}

/// Reply to GetDeviceInfo: Some(Some((percent, charging))) when the mouse is online,
/// Some(None) when the receiver answers but the mouse is off, None when it is not this reply.
pub fn decode(r: &[u8]) -> Option<Option<(i32, bool)>> {
    if r.len() < 20 || r[0] != REPORT_ID || r[1] != CMD_DEVICE_INFO {
        return None;
    }
    let level = i32::from(r[8] & 0x7F);
    let online = r[9] & 0x80 != 0;
    Some((online && level <= 100).then_some((level, r[8] & 0x80 != 0)))
}

fn query(dev: &HidDev) -> Option<Option<(i32, bool)>> {
    for _ in 0..2 {
        dev.flush();
        if !dev.write(&request()) {
            return None;
        }
        // The receiver also pushes its own reports; read until the one answering this request.
        for _ in 0..6 {
            match dev.read(WAIT_MS) {
                Some(r) => {
                    if let Some(v) = decode(&r) {
                        return Some(v);
                    }
                }
                None => break,
            }
        }
    }
    None
}

pub fn poll(ctx: &mut PollContext) {
    if ctx.is_claimed(VID, PID) {
        return;
    }
    let colls = ctx.find(VID, PID, |c| c.page() == 0xFF0F && c.usage() == 0x0001 && c.in_len() >= 10 && c.out_len() >= 2);
    let Some(coll) = colls.first() else { return };
    let base = DeviceStatus {
        key: format!("havit-houyi:{}:{}", hex4(VID), hex4(PID)),
        name: "Havit Houyi mouse".into(),
        kind: DeviceKind::Mouse,
        via: "2.4 GHz receiver".into(),
        hw: Some((VID, PID)),
        grace_sec: 1800,
        ..Default::default()
    };
    let s = match HidDev::open(coll).and_then(|d| query(&d)) {
        Some(Some((percent, charging))) => DeviceStatus { percent, charging, ..base },
        // Receiver plugged in but the mouse off or asleep, or no answer at all.
        _ => DeviceStatus { connected: false, ..base },
    };
    ctx.add(s, VID, PID);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn captured_reply() {
        // Captured on an M4 Pro X: 100 %, not charging, online; second slot empty.
        let mut r = [0u8; 32];
        r[..10].copy_from_slice(&[0x0E, 0x20, 0x03, 0x13, 0x43, 0x07, 0x1B, 0x00, 0x64, 0x89]);
        assert_eq!(decode(&r), Some(Some((100, false))));
    }

    #[test]
    fn charging_offline_and_other_reports() {
        let mut r = [0u8; 32];
        r[0] = 0x0E;
        r[1] = 0x20;
        r[8] = 0x80 | 55;
        r[9] = 0x80;
        assert_eq!(decode(&r), Some(Some((55, true))));
        r[9] = 0x00; // mouse off
        assert_eq!(decode(&r), Some(None));
        r[1] = 0x60; // another report pushed by the receiver
        assert_eq!(decode(&r), None);
        assert_eq!(decode(&request()), None); // our own request is too short to be a reply
    }
}
