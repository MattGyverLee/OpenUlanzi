//! Small Ulanzi controllers that add keys and a knob to a deck's profiles, like the Vibe Key and
//! the Dial. They have no screens, so their controls work like the deck's side buttons and knobs.
//!
//! Every kind speaks the same protocol on a vendor HID collection, over USB or Bluetooth: TEA-wrapped
//! 64-byte reports behind a report id. `tools/capture/PROTOCOL.md` has what is known of it. Adding a
//! kind is one entry in `KINDS`.
use crate::device;
use crate::protocol::{Input, Knob};
use anyhow::Result;
use hidapi::HidDevice;
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::ffi::CString;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use windows::core::HSTRING;
use windows::Win32::Devices::HumanInterfaceDevice::{HidD_FreePreparsedData, HidD_GetPreparsedData, HidP_GetCaps, HIDP_CAPS, PHIDP_PREPARSED_DATA};
use windows::Win32::Foundation::CloseHandle;
use windows::Win32::Storage::FileSystem::{CreateFileW, FILE_FLAGS_AND_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING};

/// Studio sends one a second; the devices answer it and otherwise stay quiet.
const KEEP_ALIVE: Duration = Duration::from_secs(1);
/// How often to look for accessories that were plugged in, paired or woken.
const SCAN: Duration = Duration::from_secs(2);
/// Between reads of every accessory. Short enough that a knob spun fast still feels direct.
const POLL: Duration = Duration::from_millis(5);
const REPORT: usize = 64;

/// One key of a kind: its code in the device's reports, its config name suffix and where it sits.
pub struct Key {
    pub code: u8,
    pub label: &'static str,
    pub row: u8,
    pub col: u8,
}

pub struct KnobCodes {
    pub press: u8,
    pub left: u8,
    pub right: u8,
    pub row: u8,
    pub col: u8,
    /// Rows the knob spans in the editor.
    pub rows: u8,
}

pub struct Kind {
    /// Config names are this plus the key's number, and `<id>_knob`.
    pub id: &'static str,
    pub name: &'static str,
    /// Lowercase piece of the HID path naming the vendor and product. Bluetooth paths have no `vid_`.
    path: &'static str,
    usage_page: u16,
    report_id: u8,
    /// Control index of the first key. The knob comes right after the keys.
    first: u8,
    pub keys: &'static [Key],
    pub knob: Option<KnobCodes>,
    /// Columns of the editor's grid.
    pub columns: u8,
}

/// Control indexes start above the D200 family's 0-19, each kind in its own block of 8 or 16.
pub const KINDS: &[Kind] = &[
    Kind {
        id: "vibekey",
        name: "Vibe Key",
        path: "vid_fff1&pid_00dd",
        usage_page: 0xFFFC,
        report_id: 0x55,
        first: 32,
        keys: &[
            Key { code: 0x6f, label: "Top key", row: 1, col: 0 },
            Key { code: 0x70, label: "Middle key", row: 2, col: 0 },
            Key { code: 0x71, label: "Bottom key", row: 3, col: 0 },
        ],
        knob: Some(KnobCodes { press: 0x6e, left: 0x73, right: 0x72, row: 0, col: 0, rows: 1 }),
        columns: 1,
    },
    Kind {
        id: "dial",
        name: "Dial",
        path: "vid&02fff1_pid&0082",
        usage_page: 0xFFFD,
        report_id: 0xFB,
        first: 40,
        keys: &[
            Key { code: 0x01, label: "Top left", row: 0, col: 0 },
            Key { code: 0x02, label: "Top middle", row: 0, col: 1 },
            Key { code: 0x03, label: "Top right", row: 0, col: 2 },
            Key { code: 0x04, label: "Left upper", row: 1, col: 0 },
            Key { code: 0x06, label: "Left lower", row: 2, col: 0 },
            Key { code: 0x05, label: "Right upper", row: 1, col: 2 },
            Key { code: 0x08, label: "Right lower", row: 2, col: 2 },
        ],
        knob: Some(KnobCodes { press: 0x07, left: 0x09, right: 0x0a, row: 1, col: 1, rows: 2 }),
        columns: 3,
    },
];

impl Kind {
    fn knob_index(&self) -> u8 {
        self.first + self.keys.len() as u8
    }

    /// Every control as (config name, index).
    pub fn controls(&self) -> impl Iterator<Item = (String, u8)> + '_ {
        let keys = (0..self.keys.len()).map(|i| (format!("{}{}", self.id, i + 1), self.first + i as u8));
        keys.chain(self.knob.as_ref().map(|_| (format!("{}_knob", self.id), self.knob_index())))
    }
}

/// The index of an accessory control named in the config.
pub fn control_index(name: &str) -> Option<u8> {
    KINDS.iter().flat_map(Kind::controls).find(|(n, _)| n == name).map(|(_, i)| i)
}

/// Every accessory control index.
pub fn indexes() -> impl Iterator<Item = u8> {
    KINDS.iter().flat_map(|k| k.controls().map(|(_, i)| i))
}

/// The device a control belongs to: an accessory kind's id, or `deck`.
pub fn device_of(index: u8) -> &'static str {
    let last = |k: &Kind| k.knob_index() - u8::from(k.knob.is_none());
    KINDS.iter().find(|k| (k.first..=last(k)).contains(&index)).map_or(DECK, |k| k.id)
}

/// What profiles call the deck itself when they turn devices off.
pub const DECK: &str = "deck";

/// Whether a profile may name this device.
pub fn is_device(id: &str) -> bool {
    id == DECK || KINDS.iter().any(|k| k.id == id)
}

/// What the editor needs to draw a kind.
#[derive(Debug, Clone, Serialize)]
pub struct KindInfo {
    pub id: &'static str,
    pub name: &'static str,
    pub columns: u8,
    pub controls: Vec<ControlInfo>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ControlInfo {
    pub name: String,
    pub label: &'static str,
    pub knob: bool,
    pub row: u8,
    pub col: u8,
    pub rows: u8,
}

pub fn kinds() -> Vec<KindInfo> {
    KINDS
        .iter()
        .map(|kind| {
            let mut controls: Vec<ControlInfo> = kind
                .keys
                .iter()
                .zip(kind.controls())
                .map(|(k, (name, _))| ControlInfo { name, label: k.label, knob: false, row: k.row, col: k.col, rows: 1 })
                .collect();
            if let Some(knob) = &kind.knob {
                let name = format!("{}_knob", kind.id);
                controls.push(ControlInfo { name, label: "Knob", knob: true, row: knob.row, col: knob.col, rows: knob.rows });
            }
            KindInfo { id: kind.id, name: kind.name, columns: kind.columns, controls }
        })
        .collect()
}

// ---------------------------------------------------------------- wire format

/// Fixed key every device uses, from Ulanzi Studio. Read as four little-endian words.
const TEA_KEY: [u32; 4] = [0xcaa5baca, 0xbc2a8a6d, 0xca5a9eba, 0x9bb88bca];
const DELTA: u32 = 0x9E37_79B9;

fn tea(block: &mut [u8], decrypt: bool) {
    let k = TEA_KEY;
    let mut v0 = u32::from_le_bytes(block[..4].try_into().unwrap());
    let mut v1 = u32::from_le_bytes(block[4..8].try_into().unwrap());
    let mixed = |v: u32, sum: u32, a: u32, b: u32| (v << 4).wrapping_add(a) ^ v.wrapping_add(sum) ^ (v >> 5).wrapping_add(b);
    if decrypt {
        let mut sum = DELTA.wrapping_mul(32);
        for _ in 0..32 {
            v1 = v1.wrapping_sub(mixed(v0, sum, k[2], k[3]));
            v0 = v0.wrapping_sub(mixed(v1, sum, k[0], k[1]));
            sum = sum.wrapping_sub(DELTA);
        }
    } else {
        let mut sum = 0u32;
        for _ in 0..32 {
            sum = sum.wrapping_add(DELTA);
            v0 = v0.wrapping_add(mixed(v1, sum, k[0], k[1]));
            v1 = v1.wrapping_add(mixed(v0, sum, k[2], k[3]));
        }
    }
    block[..4].copy_from_slice(&v0.to_le_bytes());
    block[4..8].copy_from_slice(&v1.to_le_bytes());
}

/// A report for the device: the id, then `plain` padded to 64 bytes and encrypted.
fn request(report_id: u8, plain: &[u8]) -> Vec<u8> {
    let mut body = [0u8; REPORT];
    body[..plain.len()].copy_from_slice(plain);
    body.chunks_mut(8).for_each(|b| tea(b, false));
    let mut report = vec![report_id];
    report.extend_from_slice(&body);
    report
}

/// The plain message of a report with the right id. Only whole 8-byte blocks decrypt.
fn message(report_id: u8, report: &[u8]) -> Option<Vec<u8>> {
    let (&id, body) = report.split_first()?;
    if id != report_id {
        return None;
    }
    let mut body = body[..body.len() / 8 * 8].to_vec();
    body.chunks_mut(8).for_each(|b| tea(b, true));
    Some(body)
}

const KEEP_ALIVE_MESSAGE: [u8; 5] = [0x06, 0x01, 0x23, 0x00, 0x01];

/// A device's report, read: what happened, in the deck's terms.
#[derive(Debug, PartialEq)]
enum Event {
    Key { code: u8, down: bool },
    /// The device woke up and wants to hear from the host.
    Woke,
}

fn parse(plain: &[u8]) -> Option<Event> {
    match plain {
        [0x8b, 0x10, code, state, ..] => Some(Event::Key { code: *code, down: *state != 0 }),
        [0x8b, 0x0b, ..] => Some(Event::Woke),
        _ => None,
    }
}

/// Turns a kind's key codes into deck input. The knob press only clicks on release, and not at all
/// when the knob turned while pressed, which is a gesture of its own.
#[derive(Default)]
struct KnobState {
    down: bool,
    turned: bool,
}

fn input(kind: &Kind, knob: &mut KnobState, event: Event) -> Option<Input> {
    let Event::Key { code, down } = event else { return None };
    if let Some(i) = kind.keys.iter().position(|k| k.code == code) {
        return Some(Input::Key { index: kind.first + i as u8, down });
    }
    let codes = kind.knob.as_ref()?;
    let index = kind.knob_index();
    let gesture = if code == codes.press {
        let clicked = knob.down && !down && !knob.turned;
        *knob = KnobState { down, turned: false };
        if !clicked {
            return None;
        }
        Knob::Click
    } else if code == codes.left || code == codes.right {
        knob.turned |= knob.down;
        match (code == codes.left, knob.down) {
            (true, false) => Knob::Left,
            (false, false) => Knob::Right,
            (true, true) => Knob::PressLeft,
            (false, true) => Knob::PressRight,
        }
    } else {
        return None;
    };
    Some(Input::Knob { index, gesture })
}

// ---------------------------------------------------------------- devices

/// Accessories in use by some deck's thread, by path, so two decks never both act on one press.
fn claims() -> &'static Mutex<HashSet<String>> {
    static CLAIMS: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    CLAIMS.get_or_init(Mutex::default)
}

/// A collection's usage page. Asking opens it with no access, which sends nothing to the device.
fn usage_page(path: &str) -> Option<u16> {
    static PAGES: OnceLock<Mutex<HashMap<String, u16>>> = OnceLock::new();
    let mut known = PAGES.get_or_init(Mutex::default).lock().unwrap();
    if let Some(page) = known.get(path) {
        return Some(*page);
    }
    let page = unsafe {
        let handle = CreateFileW(&HSTRING::from(path), 0, FILE_SHARE_READ | FILE_SHARE_WRITE, None, OPEN_EXISTING, FILE_FLAGS_AND_ATTRIBUTES(0), None).ok()?;
        let mut data = PHIDP_PREPARSED_DATA::default();
        let mut caps = HIDP_CAPS::default();
        let ok = HidD_GetPreparsedData(handle, &mut data) && HidP_GetCaps(data, &mut caps).is_ok();
        if ok {
            let _ = HidD_FreePreparsedData(data);
        }
        let _ = CloseHandle(handle);
        ok.then_some(caps.UsagePage)
    }?;
    known.insert(path.to_string(), page);
    Some(page)
}

/// Accessories present right now, as (kind, path).
fn present() -> Vec<(&'static Kind, String)> {
    let paths = device::hid_paths().unwrap_or_default();
    let mut found = Vec::new();
    for path in paths {
        let lower = path.to_ascii_lowercase();
        let Some(kind) = KINDS.iter().find(|k| lower.contains(k.path)) else { continue };
        if usage_page(&path) == Some(kind.usage_page) {
            found.push((kind, path));
        }
    }
    found
}

struct Open {
    kind: &'static Kind,
    path: String,
    device: HidDevice,
    knob: KnobState,
    last_keep_alive: Instant,
}

impl Open {
    fn keep_alive(&mut self) -> Result<()> {
        self.device.write(&request(self.kind.report_id, &KEEP_ALIVE_MESSAGE))?;
        self.last_keep_alive = Instant::now();
        Ok(())
    }

    /// Everything the device has sent since the last call.
    fn drain(&mut self, out: &mut Vec<Input>) -> Result<()> {
        let mut buffer = [0u8; REPORT + 1];
        loop {
            let len = self.device.read_timeout(&mut buffer, 0)?;
            if len == 0 {
                return Ok(());
            }
            let event = message(self.kind.report_id, &buffer[..len]).as_deref().and_then(parse);
            match event {
                Some(Event::Woke) => self.keep_alive()?,
                Some(event) => out.extend(input(self.kind, &mut self.knob, event)),
                None => {}
            }
        }
    }
}

impl Drop for Open {
    fn drop(&mut self) {
        claims().lock().unwrap().remove(&self.path);
    }
}

/// The accessories one deck reads. They come and go on their own: a Bluetooth one drops off while
/// it sleeps, and a USB one may be unplugged.
#[derive(Default)]
struct Reader {
    open: Vec<Open>,
    last_scan: Option<Instant>,
}

impl Reader {
    fn scan(&mut self) {
        self.last_scan = Some(Instant::now());
        for (kind, path) in present() {
            if !claims().lock().unwrap().insert(path.clone()) {
                continue; // ours already, or another deck's
            }
            let opened = CString::new(path.as_str()).map_err(anyhow::Error::from).and_then(|p| {
                let device = device::context()?.lock().unwrap().open_path(&p)?;
                Ok(device)
            });
            match opened {
                Ok(device) => {
                    let mut open = Open { kind, path, device, knob: KnobState::default(), last_keep_alive: Instant::now() };
                    if open.keep_alive().is_ok() {
                        println!("{} connected", kind.name);
                        self.open.push(open);
                    }
                }
                Err(e) => {
                    claims().lock().unwrap().remove(&path);
                    eprintln!("cannot open {}: {e:#}", kind.name);
                }
            }
        }
    }

    /// Input since the last call. Call often; it also looks for new accessories now and then.
    fn poll(&mut self) -> Vec<Input> {
        if self.last_scan.is_none_or(|at| at.elapsed() >= SCAN) {
            self.scan();
        }
        let mut out = Vec::new();
        self.open.retain_mut(|open| {
            let alive = open.last_keep_alive.elapsed() < KEEP_ALIVE || open.keep_alive().is_ok();
            let kept = alive && open.drain(&mut out).is_ok();
            if !kept {
                println!("{} disconnected", open.kind.name);
            }
            kept
        });
        out
    }

    fn connected(&self) -> Vec<String> {
        let mut ids: Vec<String> = self.open.iter().map(|o| o.kind.id.to_string()).collect();
        ids.dedup();
        ids
    }
}

/// Reads a deck's accessories on a thread of its own: a write to one that is asleep or dropping
/// off can wait on the driver, and that must never hold up the deck. Dropping it lets go of them,
/// so another deck can pick them up.
pub struct Accessories {
    inputs: Receiver<Input>,
    connected: Arc<Mutex<Vec<String>>>,
    stop: Arc<AtomicBool>,
}

impl Accessories {
    pub fn start() -> Self {
        let (sender, inputs) = mpsc::channel();
        let connected = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let (shown, stopped) = (connected.clone(), stop.clone());
        std::thread::spawn(move || {
            let mut reader = Reader::default();
            while !stopped.load(Ordering::Relaxed) {
                for input in reader.poll() {
                    if sender.send(input).is_err() {
                        return;
                    }
                }
                *shown.lock().unwrap() = reader.connected();
                std::thread::sleep(POLL);
            }
        });
        Self { inputs, connected, stop }
    }

    /// Input since the last call.
    pub fn inputs(&self) -> Vec<Input> {
        self.inputs.try_iter().collect()
    }

    /// Kinds connected right now, for the editor.
    pub fn connected(&self) -> Vec<String> {
        self.connected.lock().unwrap().clone()
    }
}

impl Drop for Accessories {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(s: &str) -> Vec<u8> {
        (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap()).collect()
    }

    #[test]
    fn tea_matches_captured_traffic() {
        let zero = request(0x55, &[]);
        assert_eq!(&zero[1..9], &hex("3890c499a360aaad")[..], "every capture pads with this block");
        let keep_alive = request(0xFB, &KEEP_ALIVE_MESSAGE);
        assert_eq!(&keep_alive[..9], &hex("fb24569ef228e145a1")[..]);
        let mut press = hex("553d2e482ac73d9006");
        press.resize(REPORT + 1, 0);
        assert_eq!(&message(0x55, &press).unwrap()[..4], &[0x8b, 0x10, 0x04, 0x01]);
        assert_eq!(message(0xFB, &press), None, "another kind's report id");
    }

    #[test]
    fn controls_are_named_and_never_overlap() {
        let all: Vec<(String, u8)> = KINDS.iter().flat_map(Kind::controls).collect();
        let mut indexes: Vec<u8> = all.iter().map(|(_, i)| *i).collect();
        indexes.sort();
        indexes.dedup();
        assert_eq!(indexes.len(), all.len());
        assert!(indexes.iter().all(|i| *i > 19), "the D200 family owns 0-19");
        assert_eq!(control_index("vibekey1"), Some(32));
        assert_eq!(control_index("vibekey_knob"), Some(35));
        assert_eq!(control_index("dial7"), Some(46));
        assert_eq!(control_index("dial_knob"), Some(47));
        assert_eq!(control_index("dial8"), None);
        assert_eq!(device_of(35), "vibekey");
        assert_eq!(device_of(47), "dial");
        assert_eq!(device_of(17), "deck");
        assert_eq!(device_of(36), "deck", "between kinds");
        let dial = kinds().into_iter().find(|k| k.id == "dial").unwrap();
        assert_eq!(dial.controls.len(), 8);
        assert!(dial.controls.last().unwrap().knob);
    }

    #[test]
    fn keys_and_knob_become_deck_input() {
        let dial = &KINDS[1];
        let mut knob = KnobState::default();
        let mut feed = |code, down| input(dial, &mut knob, Event::Key { code, down });
        assert_eq!(feed(0x06, true), Some(Input::Key { index: 44, down: true }), "left lower is the fifth key");
        assert_eq!(feed(0x0a, true), Some(Input::Knob { index: 47, gesture: Knob::Right }));
        assert_eq!(feed(0x07, true), None, "a press waits for its release");
        assert_eq!(feed(0x07, false), Some(Input::Knob { index: 47, gesture: Knob::Click }));
        assert_eq!(feed(0x07, true), None);
        assert_eq!(feed(0x09, true), Some(Input::Knob { index: 47, gesture: Knob::PressLeft }));
        assert_eq!(feed(0x07, false), None, "turning while pressed is not also a click");
        assert_eq!(feed(0x09, true), Some(Input::Knob { index: 47, gesture: Knob::Left }));
        assert_eq!(feed(0x7f, true), None);
    }

    #[test]
    fn reports_parse() {
        assert_eq!(parse(&[0x8b, 0x10, 0x72, 0x01, 0x04]), Some(Event::Key { code: 0x72, down: true }));
        assert_eq!(parse(&[0x8b, 0x0b, 0x01, 0xff, 0xff]), Some(Event::Woke));
        assert_eq!(parse(&[0x06, 0x01, 0x23, 0x10, 0x01]), None, "keep-alive answer");
    }
}
