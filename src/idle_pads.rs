//! "Disconnect idle Bluetooth controllers" (off by default), after the original C++ BatteryHub
//! (GPL-3.0, src/controller_idle.cpp). A controller's own HID input reports are read (each handle
//! gets a copy, nothing is taken from games); only buttons, sticks, triggers and the hat count.
//! Without input for the chosen time Windows is asked to drop its Bluetooth link; the pairing
//! stays. Nothing is sent to the controller. Not tried with a pad here.
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::Duration;

use windows::Win32::Devices::Bluetooth::{BLUETOOTH_FIND_RADIO_PARAMS, BluetoothFindFirstRadio, BluetoothFindNextRadio, BluetoothFindRadioClose};
use windows::Win32::Devices::DeviceAndDriverInstallation::{CM_Get_Device_IDW, CM_Get_Parent, CM_LOCATE_DEVNODE_NORMAL, CM_Locate_DevNodeW, CR_SUCCESS};
use windows::Win32::Devices::HumanInterfaceDevice::{
    HIDP_BUTTON_CAPS, HIDP_CAPS, HIDP_STATUS_SUCCESS, HIDP_VALUE_CAPS, HidD_FreePreparsedData, HidD_GetPreparsedData, HidP_GetButtonCaps, HidP_GetCaps,
    HidP_GetUsageValue, HidP_GetUsagesEx, HidP_GetValueCaps, HidP_Input, PHIDP_PREPARSED_DATA, USAGE_AND_PAGE,
};
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::System::IO::DeviceIoControl;
use windows::core::HSTRING;

use crate::hid::{self, HidDev};

/// Menu choices in minutes; 0 = off.
pub const CHOICES: [u32; 5] = [0, 10, 15, 30, 60];
const IOCTL_BTH_DISCONNECT_DEVICE: u32 = 0x0041_000C;
const SAMPLE: Duration = Duration::from_millis(200);
const RESCAN: Duration = Duration::from_secs(20);
/// A stick or trigger must move this much of its range to count, so drift does not.
const AXIS_PERCENT: i64 = 8;

static MINUTES: AtomicU32 = AtomicU32::new(0);

/// Sets the idle time; the watching thread starts with the first non-zero one.
pub fn set(minutes: u32) {
    static STARTED: AtomicBool = AtomicBool::new(false);
    let minutes = if CHOICES.contains(&minutes) { minutes } else { 0 };
    MINUTES.store(minutes, Ordering::Relaxed);
    if minutes > 0 && !STARTED.swap(true, Ordering::Relaxed) {
        std::thread::spawn(run);
    }
}

/// The Bluetooth address in a device node id on the way up from a HID interface.
fn address(instance: &str) -> Option<u64> {
    let upper = instance.to_ascii_uppercase();
    let hex = if let Some(rest) = upper.strip_prefix("BTHLE\\DEV_") {
        rest.get(..12)?
    } else if upper.starts_with("BTHENUM\\") {
        let end = upper.find("_C00000000")?;
        upper.get(end.checked_sub(12)?..end)?
    } else {
        return None;
    };
    u64::from_str_radix(hex, 16).ok().filter(|&a| a != 0)
}

/// `\\?\hid#{..}_vid..#8&..#{guid}` is the device instance `hid\{..}_vid..\8&..`.
fn instance_of(path: &str) -> Option<String> {
    let path = path.strip_prefix("\\\\?\\")?;
    Some(path[..path.rfind("#{")?].replace('#', "\\"))
}

fn bluetooth_address(path: &str) -> Option<u64> {
    let id = HSTRING::from(instance_of(path)?);
    let mut node = 0u32;
    if unsafe { CM_Locate_DevNodeW(&mut node, &id, CM_LOCATE_DEVNODE_NORMAL) } != CR_SUCCESS {
        return None;
    }
    for _ in 0..4 {
        let mut parent = 0u32;
        let mut name = [0u16; 512];
        if unsafe { CM_Get_Parent(&mut parent, node, 0) } != CR_SUCCESS || unsafe { CM_Get_Device_IDW(parent, &mut name, 0) } != CR_SUCCESS {
            return None;
        }
        let end = name.iter().position(|&c| c == 0).unwrap_or(name.len());
        if let Some(found) = address(&String::from_utf16_lossy(&name[..end])) {
            return Some(found);
        }
        node = parent;
    }
    None
}

/// A button or an axis of an input report.
#[derive(Clone, Copy)]
struct Axis {
    report: u8,
    page: u16,
    usage: u16,
    link: u16,
    range: i64,
    min: i32,
    bits: u16,
    hat: bool,
}

type State = (Vec<(u16, u16)>, Vec<i64>, Vec<u8>);

struct Pad {
    device: HidDev,
    parsed: PHIDP_PREPARSED_DATA,
    axes: Vec<Axis>,
    button_reports: Vec<u8>,
    /// Last accepted buttons, axis values and (for reports without them) bytes, per report id.
    state: HashMap<u8, State>,
    address: u64,
    idle: Duration,
}

impl Drop for Pad {
    fn drop(&mut self) {
        unsafe {
            let _ = HidD_FreePreparsedData(self.parsed);
        }
    }
}

/// Generic desktop, simulation, game, button and consumer pages: what a player does.
fn input_page(page: u16) -> bool {
    matches!(page, 0x01 | 0x02 | 0x05 | 0x09 | 0x0C)
}

fn moved(before: i64, now: i64, range: i64) -> bool {
    (now - before).abs() * 100 >= range.max(1) * AXIS_PERCENT
}

impl Pad {
    fn open(c: &hid::HidColl, address: u64) -> Option<Pad> {
        let device = HidDev::open_read_only(c)?;
        let mut parsed = PHIDP_PREPARSED_DATA::default();
        if !unsafe { HidD_GetPreparsedData(device.handle(), &mut parsed) } {
            return None;
        }
        let mut pad = Pad { device, parsed, axes: Vec::new(), button_reports: Vec::new(), state: HashMap::new(), address, idle: Duration::ZERO };
        let mut caps = HIDP_CAPS::default();
        if unsafe { HidP_GetCaps(parsed, &mut caps) } != HIDP_STATUS_SUCCESS {
            return None;
        }
        let mut count = caps.NumberInputValueCaps;
        let mut values = vec![HIDP_VALUE_CAPS::default(); usize::from(count)];
        if count > 0 && unsafe { HidP_GetValueCaps(HidP_Input, values.as_mut_ptr(), &mut count, parsed) } == HIDP_STATUS_SUCCESS {
            for v in values.iter().take(usize::from(count)).filter(|v| v.ReportCount <= 1) {
                let (low, high) = unsafe { if v.IsRange { (v.Anonymous.Range.UsageMin, v.Anonymous.Range.UsageMax) } else { (v.Anonymous.NotRange.Usage, v.Anonymous.NotRange.Usage) } };
                for usage in low..=high.min(low.saturating_add(31)) {
                    // Sticks, triggers, wheel and hat; not the motion sensors.
                    let input = if v.UsagePage == 0x01 { (0x30..=0x39).contains(&usage) } else { matches!(v.UsagePage, 0x02 | 0x05) };
                    if !input {
                        continue;
                    }
                    let mut range = i64::from(v.LogicalMax) - i64::from(v.LogicalMin);
                    if range <= 0 && v.BitSize < 32 {
                        range = (1i64 << v.BitSize) - 1;
                    }
                    let hat = v.UsagePage == 0x01 && usage == 0x39;
                    pad.axes.push(Axis { report: v.ReportID, page: v.UsagePage, usage, link: v.LinkCollection, range, min: v.LogicalMin, bits: v.BitSize, hat });
                }
            }
        }
        let mut count = caps.NumberInputButtonCaps;
        let mut buttons = vec![HIDP_BUTTON_CAPS::default(); usize::from(count)];
        if count > 0 && unsafe { HidP_GetButtonCaps(HidP_Input, buttons.as_mut_ptr(), &mut count, parsed) } == HIDP_STATUS_SUCCESS {
            pad.button_reports = buttons.iter().take(usize::from(count)).filter(|b| input_page(b.UsagePage)).map(|b| b.ReportID).collect();
        }
        Some(pad)
    }

    /// Whether `report` (id byte first) shows input compared with the last accepted one.
    fn active(&mut self, report: &mut [u8]) -> bool {
        let Some(&id) = report.first() else { return false };
        let decodable = self.button_reports.contains(&id) || self.axes.iter().any(|a| a.report == id);
        let seen = self.state.contains_key(&id);
        let last = self.state.entry(id).or_default();
        if !decodable {
            // A vendor report: any change counts, so a pad in such a mode is never idle.
            let changed = seen && last.2 != report;
            last.2 = report.to_vec();
            return changed;
        }
        let mut pressed = [USAGE_AND_PAGE::default(); 128];
        let mut count = pressed.len() as u32;
        let ok = unsafe { HidP_GetUsagesEx(HidP_Input, None, pressed.as_mut_ptr(), &mut count, self.parsed, report) } == HIDP_STATUS_SUCCESS;
        let mut buttons: Vec<(u16, u16)> = pressed.iter().take(if ok { count as usize } else { 0 }).filter(|p| input_page(p.UsagePage)).map(|p| (p.UsagePage, p.Usage)).collect();
        buttons.sort_unstable();
        let axes: Vec<&Axis> = self.axes.iter().filter(|a| a.report == id).collect();
        let values: Vec<i64> = axes
            .iter()
            .map(|a| {
                let mut raw = 0u32;
                let read = unsafe { HidP_GetUsageValue(HidP_Input, a.page, Some(a.link), a.usage, &mut raw, self.parsed, report) };
                if read != HIDP_STATUS_SUCCESS {
                    return 0;
                }
                // Signed axes come as raw bits.
                if a.min < 0 && (1..32).contains(&a.bits) { i64::from((raw << (32 - a.bits)) as i32 >> (32 - a.bits)) } else { i64::from(raw) }
            })
            .collect();
        let active = seen
            && (buttons != last.0 || axes.iter().zip(values.iter().zip(&last.1)).any(|(a, (&now, &before))| if a.hat { now != before } else { moved(before, now, a.range) }));
        if !seen || active {
            (last.0, last.1) = (buttons, values);
        }
        active
    }

    fn drain(&mut self) -> bool {
        let mut active = false;
        for _ in 0..32 {
            let Some(mut report) = self.device.read_raw(1) else { break };
            active |= self.active(&mut report);
        }
        active
    }
}

fn disconnect(address: u64) -> bool {
    let params = BLUETOOTH_FIND_RADIO_PARAMS { dwSize: size_of::<BLUETOOTH_FIND_RADIO_PARAMS>() as u32 };
    let mut radio = HANDLE::default();
    let Ok(find) = (unsafe { BluetoothFindFirstRadio(&params, &mut radio) }) else { return false };
    let mut done = false;
    loop {
        let mut got = 0;
        done |= unsafe { DeviceIoControl(radio, IOCTL_BTH_DISCONNECT_DEVICE, Some((&raw const address).cast()), 8, None, 0, Some(&mut got), None) }.is_ok();
        unsafe {
            let _ = CloseHandle(radio);
        }
        if done || unsafe { BluetoothFindNextRadio(find, &mut radio) }.is_err() {
            break;
        }
    }
    unsafe {
        let _ = BluetoothFindRadioClose(find);
    }
    done
}

fn run() {
    let mut pads: HashMap<String, Pad> = HashMap::new();
    let mut since_scan = RESCAN;
    loop {
        let minutes = MINUTES.load(Ordering::Relaxed);
        if minutes == 0 {
            pads.clear();
            since_scan = RESCAN;
            std::thread::sleep(Duration::from_secs(2));
            continue;
        }
        if since_scan >= RESCAN {
            since_scan = Duration::ZERO;
            let found: Vec<hid::HidColl> = hid::enum_hid()
                .into_iter()
                .filter(|c| c.page() == 0x01 && matches!(c.usage(), 0x04 | 0x05))
                // Classic HID (service 1124) or HID over GATT (1812): Bluetooth only.
                .filter(|c| {
                    let path = c.path.to_ascii_lowercase();
                    path.contains("{00001124-") || path.contains("{00001812-")
                })
                .collect();
            pads.retain(|path, _| found.iter().any(|c| &c.path == path));
            for c in found {
                if !pads.contains_key(&c.path)
                    && let Some(pad) = bluetooth_address(&c.path).and_then(|a| Pad::open(&c, a))
                {
                    pads.insert(c.path.clone(), pad);
                }
            }
        }
        let limit = Duration::from_secs(u64::from(minutes) * 60);
        for pad in pads.values_mut() {
            // Counted in samples, so time asleep does not make a pad idle.
            pad.idle = if pad.drain() { Duration::ZERO } else { pad.idle + SAMPLE };
            if pad.idle >= limit {
                // Either way not again before another full interval.
                pad.idle = Duration::ZERO;
                disconnect(pad.address);
            }
        }
        // Nothing to watch: no reason to wake five times a second.
        let wait = if pads.is_empty() { RESCAN } else { SAMPLE };
        std::thread::sleep(wait);
        since_scan += wait;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses_from_device_ids() {
        assert_eq!(address(r"BTHLE\DEV_6CFBED129847\7&1&0&6cfbed129847"), Some(0x6CFB_ED12_9847));
        assert_eq!(address(r"BTHENUM\{00001124-0000-1000-8000-00805f9b34fb}_VID&0002054c_PID&0ce6\8&2a&0&A0AB51AABBCC_C00000000"), Some(0xA0AB_51AA_BBCC));
        assert_eq!(address(r"USB\VID_054C&PID_0CE6\1"), None);
        assert_eq!(instance_of(r"\\?\hid#vid_1&pid_2#8&3&0&0000#{4d1e55b2-f16f-11cf-88cb-001111000030}").as_deref(), Some(r"hid\vid_1&pid_2\8&3&0&0000"));
    }

    #[test]
    fn stick_drift_is_not_input() {
        assert!(!moved(128, 140, 255));
        assert!(moved(128, 160, 255));
    }
}
