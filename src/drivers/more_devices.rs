//! Small devices ported from the original C++ BatteryHub (GPL-3.0, src/drivers/): Solakaka SM809
//! Pro (solakaka.cpp), Glorious Model I 2 Wireless (glorious_model_i2.cpp), the MSI Clutch GM41
//! (msi.cpp), the I-CHIP 056D:C077 keyboard dongle (ichip_keyboard.cpp), the 8BitDo Retro 87
//! (eightbitdo.cpp), the ROCCAT Kone XP Air (roccat.cpp) and the GameSir Cyclone 3 / N3S
//! (gamesir.cpp). Only battery reads are sent. Not tried on hardware here.
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::device::{DeviceKind, DeviceStatus, PollContext};
use crate::hid::{HidColl, HidDev};
use crate::util::{Deadline, sleep_ms};

/// Handles of devices that only push their level stay open between polls, so Windows queues the
/// reports; with each, the last frame read.
type Listeners = HashMap<String, (HidDev, Option<((i32, bool), Instant)>)>;

/// The newest frame `parse` accepts on `c` and its age. Never waits for one: a new listener has
/// its first reading at a later poll.
fn listen<T>(c: &HidColl, parse: impl Fn(&[u8]) -> Option<T>, keep: impl Fn(T) -> (i32, bool)) -> Option<((i32, bool), Duration)> {
    static OPEN: Mutex<Option<Listeners>> = Mutex::new(None);
    let mut open = OPEN.lock().unwrap_or_else(|e| e.into_inner());
    let open = open.get_or_insert_default();
    if !open.contains_key(&c.path) {
        open.insert(c.path.clone(), (HidDev::open_read_only(c)?, None));
    }
    let (device, last) = open.get_mut(&c.path)?;
    for _ in 0..64 {
        let Some(report) = device.read(20) else { break };
        if let Some(frame) = parse(&report) {
            *last = Some((keep(frame), Instant::now()));
        }
    }
    let found = last.map(|(value, at)| (value, at.elapsed()));
    // shortcut: a handle that went quiet (device replugged) is only reopened after 5 minutes.
    if found.is_some_and(|(_, age)| age > Duration::from_secs(300)) {
        open.remove(&c.path);
    }
    found
}

fn status(key: &str, name: &str, kind: DeviceKind, cable: bool, hw: (u16, u16)) -> DeviceStatus {
    DeviceStatus {
        key: key.into(),
        name: name.into(),
        kind,
        via: if cable { "USB cable" } else { "2.4 GHz receiver" }.into(),
        hw: Some(hw),
        grace_sec: 1800,
        ..Default::default()
    }
}

/// `04 LL 01 01 PP CC ..`: (level, charging); LL = 0 is a stale frame of the unused link.
fn solakaka(r: &[u8]) -> Option<(i32, bool)> {
    (r.len() >= 12 && r[..4] == [0x04, 0x01, 0x01, 0x01] && r[4] <= 100 && r[5] <= 1).then(|| (i32::from(r[4]), r[5] == 1))
}

/// `06 FB PP ..`
fn model_i2(r: &[u8]) -> Option<i32> {
    (r.len() >= 3 && r[..2] == [0x06, 0xFB] && r[2] <= 100).then(|| i32::from(r[2]))
}

/// `A0 RAW 07 ..`: a linear fit of the raw value, as the original does.
fn gm41(r: &[u8]) -> Option<i32> {
    (r.len() >= 7 && r[0] == 0xA0 && r[2] == 0x07).then(|| ((i32::from(r[1]) * 51 + 1810) / 100).clamp(0, 100))
}

fn poll_pushed(ctx: &mut PollContext) {
    // The cable (026E) comes first and wins.
    for (pid, cable) in [(0x026E, true), (0x026F, false)] {
        for c in ctx.find(0x04F3, pid, |c| c.page() == 0x000A && c.usage() == 0 && c.in_len() == 32) {
            let Some(((percent, charging), _)) = listen(&c, solakaka, |f| f) else { continue };
            ctx.claim(0x04F3, pid);
            if !ctx.out.iter().any(|o| o.key == "solakaka:sm809pro") {
                let s = status("solakaka:sm809pro", "Solakaka SM809 Pro", DeviceKind::Mouse, cable, (0x04F3, pid));
                ctx.add(DeviceStatus { percent, charging, ..s }, 0x04F3, pid);
            }
        }
    }
    let cable = !ctx.find(0x093A, 0x821A, |_| true).is_empty();
    for c in ctx.find(0x093A, 0x821D, |c| c.iface == 1 && c.page() == 0xFF00 && c.usage() == 0xFF00 && c.in_len() == 8) {
        let Some(((percent, _), age)) = listen(&c, model_i2, |p| (p, false)) else { continue };
        // Frames come every 20-40 s; the cable sends none, its presence means charging.
        if cable || age < Duration::from_secs(90) {
            let s = status("glorious:model-i-2", "Glorious Model I 2 Wireless", DeviceKind::Mouse, false, (0x093A, 0x821D));
            ctx.add(DeviceStatus { percent, charging: cable, ..s }, 0x093A, 0x821D);
            break;
        }
    }
    for (pid, cable) in [(0x0D4B, true), (0x0D4C, false)] {
        for c in ctx.find(0x0DB0, pid, |c| c.iface == 1 && c.page() == 0xFF10 && c.usage() == 0x0006 && c.in_len() >= 7) {
            let Some(((percent, _), _)) = listen(&c, gm41, |p| (p, false)) else { continue };
            if !ctx.out.iter().any(|o| o.key == "msi:gm41") {
                let s = status("msi:gm41", "MSI Clutch GM41 Lightweight Wireless", DeviceKind::Mouse, cable, (0x0DB0, pid));
                ctx.add(DeviceStatus { percent, detail: "approximate".into(), ..s }, 0x0DB0, pid);
            }
        }
    }
}

/// `0A 05 ..`, level in byte 14.
fn ichip(r: &[u8]) -> Option<i32> {
    (r.len() > 15 && r[..2] == [0x0A, 0x05] && (1..=100).contains(&r[14])).then(|| i32::from(r[14]))
}

fn poll_ichip(ctx: &mut PollContext) {
    for c in ctx.find(0x056D, 0xC077, |c| c.iface == 1 && c.page() == 0xFF00 && c.usage() == 1 && c.in_len() == 64 && c.out_len() == 64) {
        let mut request = [0u8; 64];
        request[..2].copy_from_slice(&[0x0A, 0x05]);
        let Some(percent) = HidDev::open(&c).and_then(|d| d.ask(&request, 500, ichip)) else { continue };
        let s = status("ichip:056D:C077", "I-CHIP wireless keyboard", DeviceKind::Keyboard, false, (0x056D, 0xC077));
        ctx.add(DeviceStatus { percent, ..s }, 0x056D, 0xC077);
        break;
    }
}

/// One Retro 87 query: Some(None) when the receiver says "not available".
fn retro87_ask(d: &HidDev, command: u8) -> Option<Option<u8>> {
    d.ask(&[0x81, 0x04, command], 300, |r| match r {
        [0x02, 0x04, 0xC0, ..] => Some(None),
        [0x02, 0x04, 0x03, c, ..] if *c == command && r.len() >= 11 => Some(Some(r[10])),
        _ => None,
    })
}

fn poll_retro87(ctx: &mut PollContext) {
    for (pid, cable) in [(0x2028, true), (0x202E, false)] {
        // 202E is also the Ultimate 3-mode pad's id: only with a keyboard and no gamepad.
        let keyboard = !ctx.find(0x2DC8, pid, |c| c.page() == 1 && c.usage() == 6).is_empty();
        if !keyboard || !ctx.find(0x2DC8, pid, |c| c.page() == 1 && matches!(c.usage(), 4 | 5)).is_empty() {
            continue;
        }
        for c in ctx.find(0x2DC8, pid, |c| c.page() == 0xFFA0 && c.usage() == 1 && c.in_len() >= 64 && c.out_len() >= 64) {
            let Some(d) = HidDev::open(&c) else { continue };
            // Behind the receiver, "not linked" means off or on its cable.
            if !cable && matches!(retro87_ask(&d, 0x0B), Some(None) | Some(Some(0))) {
                ctx.claim(0x2DC8, pid);
                break;
            }
            let Some(Some(level @ 0..=100)) = retro87_ask(&d, 0x0A) else { continue };
            if !ctx.out.iter().any(|o| o.key == "8bitdo:retro87") {
                let s = status("8bitdo:retro87", "8BitDo Retro 87 Keyboard", DeviceKind::Keyboard, cable, (0x2DC8, pid));
                ctx.add(DeviceStatus { percent: i32::from(level), charging: cable && level < 100, full: cable && level == 100, ..s }, 0x2DC8, pid);
            }
            break;
        }
    }
}

/// Feature report `06 .. 44 08 .. .. WIRED LL`, wired 0 = on the cable.
fn xp_air(r: &[u8]) -> Option<(i32, bool)> {
    (r.len() >= 8 && r[0] == 0x06 && r[2] == 0x44 && r[3] == 0x08 && r[6] <= 1 && r[7] <= 100).then(|| (i32::from(r[7]), r[6] == 0))
}

fn xp_air_ask(d: &HidDev, target: u8, command: u8, operation: u8) -> Option<Vec<u8>> {
    let mut request = [0u8; 30];
    request[..4].copy_from_slice(&[0x06, target, command, operation]);
    d.flush();
    if !d.set_feature(&request) {
        return None;
    }
    sleep_ms(90);
    d.get_feature(0x06).filter(|r| r.len() >= 14 && r[0] == 0x06)
}

/// The dongle answers nothing until the read-only half of Swarm's link check has run.
fn xp_air_linked(d: &HidDev) -> bool {
    [0x04, 0x05].into_iter().all(|operation| {
        let end = Deadline::in_ms(1000);
        while !end.passed() {
            let Some(r) = xp_air_ask(d, 0, 0, operation) else { return false };
            if r[3] != 0 {
                return r[3] == 0x08 && (operation != 0x05 || r[13] == 0x01);
            }
            sleep_ms(50);
        }
        false
    })
}

fn poll_xp_air(ctx: &mut PollContext) {
    for (pid, target, cable) in [(0x2CB2, 0, true), (0x2CB6, 1, false)] {
        for c in ctx.find(0x1E7D, pid, |c| c.iface == 2 && c.page() == 0xFF03 && c.usage() == 0xFF00 && c.feat_len() == 30) {
            let Some(d) = HidDev::open(&c).or_else(|| HidDev::open_feature_only(&c)) else { continue };
            if !cable && !xp_air_linked(&d) {
                continue;
            }
            let Some((percent, charging)) = xp_air_ask(&d, target, 0x44, 0x07).and_then(|r| xp_air(&r)) else { continue };
            if !ctx.out.iter().any(|o| o.key == "roccat:kone-xp-air") {
                let s = status("roccat:kone-xp-air", "ROCCAT Kone XP Air", DeviceKind::Mouse, cable, (0x1E7D, pid));
                ctx.add(DeviceStatus { percent, charging, ..s }, 0x1E7D, pid);
            }
            ctx.claim(0x1E7D, pid);
        }
    }
}

/// `20 00 23 ..`: level in byte 21, charging in byte 22.
fn cyclone3(r: &[u8]) -> Option<(i32, bool)> {
    (r.len() >= 35 && r[..3] == [0x20, 0x00, 0x23] && r[21] <= 100).then(|| (i32::from(r[21]), r[22] == 1))
}

fn poll_cyclone3(ctx: &mut PollContext) {
    for (pid, name) in [(0x10ED, "GameSir Cyclone 3"), (0x10EF, "GameSir Cyclone 3"), (0x10E8, "GameSir N3S"), (0x10E9, "GameSir N3S")] {
        for c in ctx.find(0x3537, pid, |c| c.page() == 0xFF7A && c.out_len() >= 6 && c.in_len() >= 36) {
            let Some((percent, charging)) = HidDev::open(&c).and_then(|d| d.ask(&[0x00, 0x20, 0x00, 0x04, 0x24], 800, cyclone3)) else { continue };
            let s = status(&format!("gamesir:{pid:04X}"), name, DeviceKind::Gamepad, false, (0x3537, pid));
            ctx.add(DeviceStatus { percent, charging, ..s }, 0x3537, pid);
            break;
        }
    }
}

pub fn poll(ctx: &mut PollContext) {
    poll_pushed(ctx);
    poll_ichip(ctx);
    poll_retro87(ctx);
    poll_xp_air(ctx);
    poll_cyclone3(ctx);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames() {
        assert_eq!(solakaka(&[4, 1, 1, 1, 60, 1, 0, 0, 1, 0x11, 0, 1]), Some((60, true)));
        assert_eq!(solakaka(&[4, 0, 1, 1, 50, 0, 0, 0, 1, 0x11, 0, 1]), None);
        assert_eq!(model_i2(&[6, 0xFB, 73, 0, 0, 0, 0, 0]), Some(73));
        assert_eq!(model_i2(&[6, 0xFA, 73]), None);
        // The captures behind the original's fit: raw 4D = 57 %, 48 = 54 %.
        assert_eq!(gm41(&[0xA0, 0x4D, 7, 0, 0x94, 0, 0x94]), Some(57));
        assert_eq!(gm41(&[0xA0, 0x48, 7, 0, 0x94, 0, 0x94]), Some(54));
        let mut r = [0u8; 64];
        r[..2].copy_from_slice(&[0x0A, 0x05]);
        r[14] = 88;
        assert_eq!(ichip(&r), Some(88));
        assert_eq!(xp_air(&[6, 0, 0x44, 8, 3, 0, 1, 70]), Some((70, false)));
        assert_eq!(xp_air(&[6, 0, 0x44, 0, 3, 0, 1, 70]), None);
        let mut g = [0u8; 36];
        g[..3].copy_from_slice(&[0x20, 0, 0x23]);
        g[21] = 45;
        assert_eq!(cyclone3(&g), Some((45, false)));
    }
}
