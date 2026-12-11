//! JBL Quantum 520 / 650 / 850 / 950 (and X variants), "HIDV3" on the vendor collection FF12. Ported
//! from the original C++ BatteryHub (GPL-3.0, src/drivers/jbl.cpp: read from JBL QuantumENGINE and
//! checked there on a Quantum 650 dongle). Not tried on hardware here.
//!
//!   request (feature 88)  88 00 DD 01 00 01 00 02 00 0D 00      "get device info", feature 000D
//!   reply   (input 86)    86 00 DD 01 00 01 .. .. .. .. SS FL FH .. .. BB
//!
//! SS bit 7 = error; BB bit 7 = charging, bits 0..6 = percent. A switched-off headset leaves the
//! dongle silent.
use crate::device::{DeviceKind, DeviceStatus, PollContext};
use crate::hid::{HidColl, HidDev};
use crate::util::{Deadline, hex4};

const VID: u16 = 0x0ECB;
const REQUEST: [u8; 11] = [0x88, 0x00, 0xDD, 0x01, 0x00, 0x01, 0x00, 0x02, 0x00, 0x0D, 0x00];
const REPLY_MS: u64 = 800;
/// (pid, name, on its dongle)
const MODELS: [(u16, &str, bool); 14] = [
    (0x2125, "JBL Quantum 650 Wireless", true),
    (0x2126, "JBL Quantum 650 Wireless", false),
    (0x213B, "JBL Quantum 650X Wireless", true),
    (0x213D, "JBL Quantum 650X Wireless", false),
    (0x2127, "JBL Quantum 950 Wireless", true),
    (0x2128, "JBL Quantum 950 Wireless", false),
    (0x213E, "JBL Quantum 950X Wireless", true),
    (0x2140, "JBL Quantum 950X Wireless", false),
    (0x218D, "JBL Quantum 520 Wireless", true),
    (0x218E, "JBL Quantum 520 Wireless", false),
    (0x21A7, "JBL Quantum 520X Wireless", true),
    (0x21A9, "JBL Quantum 520X Wireless", false),
    (0x219A, "JBL Quantum 850 Wireless", true),
    (0x219B, "JBL Quantum 850 Wireless", false),
];

/// `(level, charging)` from the reply to our request.
pub fn parse(r: &[u8]) -> Option<(i32, bool)> {
    if r.len() < 16 || r[..6] != [0x86, 0x00, 0xDD, 0x01, 0x00, 0x01] || r[10] & 0x80 != 0 {
        return None;
    }
    if r[11..13] != [0x0D, 0x00] || r[13..15] == [0, 0] || r[15] & 0x7F > 100 {
        return None;
    }
    Some((i32::from(r[15] & 0x7F), r[15] & 0x80 != 0))
}

fn read(c: &HidColl) -> Option<(i32, bool)> {
    let d = HidDev::open(c)?;
    d.flush();
    if !d.set_feature(&REQUEST) {
        return None;
    }
    let end = Deadline::in_ms(REPLY_MS);
    while !end.passed() {
        if let Some(v) = d.read(end.left_ms()).and_then(|r| parse(&r)) {
            return Some(v);
        }
    }
    None
}

pub fn poll(ctx: &mut PollContext) {
    for (pid, name, dongle) in MODELS {
        if ctx.is_claimed(VID, pid) {
            continue;
        }
        let colls = ctx.find(VID, pid, |c| c.page() == 0xFF12 && c.feat_len() >= 11 && c.in_len() >= 16);
        let Some((percent, charging)) = colls.iter().find_map(read) else { continue };
        let s = DeviceStatus {
            key: format!("jbl:{}", hex4(pid).to_lowercase()),
            name: name.into(),
            kind: DeviceKind::Headset,
            via: if dongle { "2.4 GHz receiver" } else { "USB cable" }.into(),
            hw: Some((VID, pid)),
            grace_sec: 1800,
            percent,
            charging,
            ..Default::default()
        };
        ctx.add(s, VID, pid);
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn reply_gives_level_and_charging() {
        let mut r = [0x86, 0x00, 0xDD, 0x01, 0x00, 0x01, 0, 0, 0, 0, 0, 0x0D, 0x00, 0x01, 0x00, 0x80 | 75];
        assert_eq!(super::parse(&r), Some((75, true)));
        r[10] = 0x80;
        assert_eq!(super::parse(&r), None);
    }
}
