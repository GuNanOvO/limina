//! Platform-neutral key-code translation tables.
//! The wire protocol keeps Linux `evdev` key codes as its canonical input
//! representation. This module provides pure, dependency-free translations
//! for platform adapters that need USB HID, Windows scan codes, or Windows
//! virtual-key codes. Mappings stay physical: dead keys, IME composition,
//! Caps Lock/Num Lock, and AltGr state are interpreted by the target OS layout
//! rather than converted to text here.

/// USB HID usage pages used by the mapping tables.
pub const HID_PAGE_KEYBOARD: u16 = 0x07;
pub const HID_PAGE_BUTTON: u16 = 0x09;
pub const HID_PAGE_CONSUMER: u16 = 0x0C;

/// A USB HID usage, including the page that gives the usage its meaning.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct HidUsage {
    pub page: u16,
    pub usage: u16,
}

impl HidUsage {
    pub const fn new(page: u16, usage: u16) -> Self {
        Self { page, usage }
    }

    pub const fn keyboard(usage: u16) -> Self {
        Self::new(HID_PAGE_KEYBOARD, usage)
    }

    pub const fn button(usage: u16) -> Self {
        Self::new(HID_PAGE_BUTTON, usage)
    }

    pub const fn consumer(usage: u16) -> Self {
        Self::new(HID_PAGE_CONSUMER, usage)
    }
}

/// Prefix bytes used by IBM PC set-1 scan codes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ScanPrefix {
    None,
    E0,
}

/// A Windows/PC set-1 scan code.
/// `E1`-prefixed sequences (Pause/Break) are not represented here; those
/// keys still have HID and virtual-key mappings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ScanCode {
    pub prefix: ScanPrefix,
    pub code: u8,
}

impl ScanCode {
    pub const fn plain(code: u8) -> Self {
        Self {
            prefix: ScanPrefix::None,
            code,
        }
    }

    pub const fn extended(code: u8) -> Self {
        Self {
            prefix: ScanPrefix::E0,
            code,
        }
    }
}

/// One canonical key together with its platform encodings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Mapping {
    pub evdev: u16,
    pub hid: HidUsage,
    /// `None` when the platform has no set-1 scan code for this key.
    pub scan: Option<ScanCode>,
    /// `None` when Windows has no distinct virtual key (for example keypad
    /// Enter shares `VK_RETURN` with the main Enter key).
    pub vk: Option<u16>,
}

const fn m(evdev: u16, hid: HidUsage, scan: Option<ScanCode>, vk: Option<u16>) -> Mapping {
    Mapping {
        evdev,
        hid,
        scan,
        vk,
    }
}

/// Canonical mappings, sorted by `evdev` code. Keeping one table makes the
/// forward and reverse maps impossible to drift apart.
pub const MAPPINGS: &[Mapping] = &[
    m(
        1,
        HidUsage::keyboard(0x29),
        Some(ScanCode::plain(0x01)),
        Some(0x1B),
    ), // Esc
    m(
        2,
        HidUsage::keyboard(0x1E),
        Some(ScanCode::plain(0x02)),
        Some(0x31),
    ), // 1
    m(
        3,
        HidUsage::keyboard(0x1F),
        Some(ScanCode::plain(0x03)),
        Some(0x32),
    ), // 2
    m(
        4,
        HidUsage::keyboard(0x20),
        Some(ScanCode::plain(0x04)),
        Some(0x33),
    ), // 3
    m(
        5,
        HidUsage::keyboard(0x21),
        Some(ScanCode::plain(0x05)),
        Some(0x34),
    ), // 4
    m(
        6,
        HidUsage::keyboard(0x22),
        Some(ScanCode::plain(0x06)),
        Some(0x35),
    ), // 5
    m(
        7,
        HidUsage::keyboard(0x23),
        Some(ScanCode::plain(0x07)),
        Some(0x36),
    ), // 6
    m(
        8,
        HidUsage::keyboard(0x24),
        Some(ScanCode::plain(0x08)),
        Some(0x37),
    ), // 7
    m(
        9,
        HidUsage::keyboard(0x25),
        Some(ScanCode::plain(0x09)),
        Some(0x38),
    ), // 8
    m(
        10,
        HidUsage::keyboard(0x26),
        Some(ScanCode::plain(0x0A)),
        Some(0x39),
    ), // 9
    m(
        11,
        HidUsage::keyboard(0x27),
        Some(ScanCode::plain(0x0B)),
        Some(0x30),
    ), // 0
    m(
        12,
        HidUsage::keyboard(0x2D),
        Some(ScanCode::plain(0x0C)),
        Some(0xBD),
    ), // -
    m(
        13,
        HidUsage::keyboard(0x2E),
        Some(ScanCode::plain(0x0D)),
        Some(0xBB),
    ), // =
    m(
        14,
        HidUsage::keyboard(0x2A),
        Some(ScanCode::plain(0x0E)),
        Some(0x08),
    ), // Backspace
    m(
        15,
        HidUsage::keyboard(0x2B),
        Some(ScanCode::plain(0x0F)),
        Some(0x09),
    ), // Tab
    m(
        16,
        HidUsage::keyboard(0x14),
        Some(ScanCode::plain(0x10)),
        Some(0x51),
    ), // Q
    m(
        17,
        HidUsage::keyboard(0x1A),
        Some(ScanCode::plain(0x11)),
        Some(0x57),
    ), // W
    m(
        18,
        HidUsage::keyboard(0x08),
        Some(ScanCode::plain(0x12)),
        Some(0x45),
    ), // E
    m(
        19,
        HidUsage::keyboard(0x15),
        Some(ScanCode::plain(0x13)),
        Some(0x52),
    ), // R
    m(
        20,
        HidUsage::keyboard(0x17),
        Some(ScanCode::plain(0x14)),
        Some(0x54),
    ), // T
    m(
        21,
        HidUsage::keyboard(0x1C),
        Some(ScanCode::plain(0x15)),
        Some(0x59),
    ), // Y
    m(
        22,
        HidUsage::keyboard(0x18),
        Some(ScanCode::plain(0x16)),
        Some(0x55),
    ), // U
    m(
        23,
        HidUsage::keyboard(0x0C),
        Some(ScanCode::plain(0x17)),
        Some(0x49),
    ), // I
    m(
        24,
        HidUsage::keyboard(0x12),
        Some(ScanCode::plain(0x18)),
        Some(0x4F),
    ), // O
    m(
        25,
        HidUsage::keyboard(0x13),
        Some(ScanCode::plain(0x19)),
        Some(0x50),
    ), // P
    m(
        26,
        HidUsage::keyboard(0x2F),
        Some(ScanCode::plain(0x1A)),
        Some(0xDB),
    ), // [
    m(
        27,
        HidUsage::keyboard(0x30),
        Some(ScanCode::plain(0x1B)),
        Some(0xDD),
    ), // ]
    m(
        28,
        HidUsage::keyboard(0x28),
        Some(ScanCode::plain(0x1C)),
        Some(0x0D),
    ), // Enter
    m(
        29,
        HidUsage::keyboard(0xE0),
        Some(ScanCode::plain(0x1D)),
        Some(0xA2),
    ), // Left Ctrl
    m(
        30,
        HidUsage::keyboard(0x04),
        Some(ScanCode::plain(0x1E)),
        Some(0x41),
    ), // A
    m(
        31,
        HidUsage::keyboard(0x16),
        Some(ScanCode::plain(0x1F)),
        Some(0x53),
    ), // S
    m(
        32,
        HidUsage::keyboard(0x07),
        Some(ScanCode::plain(0x20)),
        Some(0x44),
    ), // D
    m(
        33,
        HidUsage::keyboard(0x09),
        Some(ScanCode::plain(0x21)),
        Some(0x46),
    ), // F
    m(
        34,
        HidUsage::keyboard(0x0A),
        Some(ScanCode::plain(0x22)),
        Some(0x47),
    ), // G
    m(
        35,
        HidUsage::keyboard(0x0B),
        Some(ScanCode::plain(0x23)),
        Some(0x48),
    ), // H
    m(
        36,
        HidUsage::keyboard(0x0D),
        Some(ScanCode::plain(0x24)),
        Some(0x4A),
    ), // J
    m(
        37,
        HidUsage::keyboard(0x0E),
        Some(ScanCode::plain(0x25)),
        Some(0x4B),
    ), // K
    m(
        38,
        HidUsage::keyboard(0x0F),
        Some(ScanCode::plain(0x26)),
        Some(0x4C),
    ), // L
    m(
        39,
        HidUsage::keyboard(0x33),
        Some(ScanCode::plain(0x27)),
        Some(0xBA),
    ), // ;
    m(
        40,
        HidUsage::keyboard(0x34),
        Some(ScanCode::plain(0x28)),
        Some(0xDE),
    ), // '
    m(
        41,
        HidUsage::keyboard(0x35),
        Some(ScanCode::plain(0x29)),
        Some(0xC0),
    ), // `
    m(
        42,
        HidUsage::keyboard(0xE1),
        Some(ScanCode::plain(0x2A)),
        Some(0xA0),
    ), // Left Shift
    m(
        43,
        HidUsage::keyboard(0x31),
        Some(ScanCode::plain(0x2B)),
        Some(0xDC),
    ), // backslash
    m(
        44,
        HidUsage::keyboard(0x1D),
        Some(ScanCode::plain(0x2C)),
        Some(0x5A),
    ), // Z
    m(
        45,
        HidUsage::keyboard(0x1B),
        Some(ScanCode::plain(0x2D)),
        Some(0x58),
    ), // X
    m(
        46,
        HidUsage::keyboard(0x06),
        Some(ScanCode::plain(0x2E)),
        Some(0x43),
    ), // C
    m(
        47,
        HidUsage::keyboard(0x19),
        Some(ScanCode::plain(0x2F)),
        Some(0x56),
    ), // V
    m(
        48,
        HidUsage::keyboard(0x05),
        Some(ScanCode::plain(0x30)),
        Some(0x42),
    ), // B
    m(
        49,
        HidUsage::keyboard(0x11),
        Some(ScanCode::plain(0x31)),
        Some(0x4E),
    ), // N
    m(
        50,
        HidUsage::keyboard(0x10),
        Some(ScanCode::plain(0x32)),
        Some(0x4D),
    ), // M
    m(
        51,
        HidUsage::keyboard(0x36),
        Some(ScanCode::plain(0x33)),
        Some(0xBC),
    ), // ,
    m(
        52,
        HidUsage::keyboard(0x37),
        Some(ScanCode::plain(0x34)),
        Some(0xBE),
    ), // .
    m(
        53,
        HidUsage::keyboard(0x38),
        Some(ScanCode::plain(0x35)),
        Some(0xBF),
    ), // /
    m(
        54,
        HidUsage::keyboard(0xE5),
        Some(ScanCode::plain(0x36)),
        Some(0xA1),
    ), // Right Shift
    m(
        55,
        HidUsage::keyboard(0x55),
        Some(ScanCode::plain(0x37)),
        Some(0x6A),
    ), // KP *
    m(
        56,
        HidUsage::keyboard(0xE2),
        Some(ScanCode::plain(0x38)),
        Some(0xA4),
    ), // Left Alt
    m(
        57,
        HidUsage::keyboard(0x2C),
        Some(ScanCode::plain(0x39)),
        Some(0x20),
    ), // Space
    m(
        58,
        HidUsage::keyboard(0x39),
        Some(ScanCode::plain(0x3A)),
        Some(0x14),
    ), // Caps Lock
    m(
        59,
        HidUsage::keyboard(0x3A),
        Some(ScanCode::plain(0x3B)),
        Some(0x70),
    ), // F1
    m(
        60,
        HidUsage::keyboard(0x3B),
        Some(ScanCode::plain(0x3C)),
        Some(0x71),
    ), // F2
    m(
        61,
        HidUsage::keyboard(0x3C),
        Some(ScanCode::plain(0x3D)),
        Some(0x72),
    ), // F3
    m(
        62,
        HidUsage::keyboard(0x3D),
        Some(ScanCode::plain(0x3E)),
        Some(0x73),
    ), // F4
    m(
        63,
        HidUsage::keyboard(0x3E),
        Some(ScanCode::plain(0x3F)),
        Some(0x74),
    ), // F5
    m(
        64,
        HidUsage::keyboard(0x3F),
        Some(ScanCode::plain(0x40)),
        Some(0x75),
    ), // F6
    m(
        65,
        HidUsage::keyboard(0x40),
        Some(ScanCode::plain(0x41)),
        Some(0x76),
    ), // F7
    m(
        66,
        HidUsage::keyboard(0x41),
        Some(ScanCode::plain(0x42)),
        Some(0x77),
    ), // F8
    m(
        67,
        HidUsage::keyboard(0x42),
        Some(ScanCode::plain(0x43)),
        Some(0x78),
    ), // F9
    m(
        68,
        HidUsage::keyboard(0x43),
        Some(ScanCode::plain(0x44)),
        Some(0x79),
    ), // F10
    m(
        69,
        HidUsage::keyboard(0x53),
        Some(ScanCode::extended(0x45)),
        Some(0x90),
    ), // Num Lock
    m(
        70,
        HidUsage::keyboard(0x47),
        Some(ScanCode::plain(0x46)),
        Some(0x91),
    ), // Scroll Lock
    m(
        71,
        HidUsage::keyboard(0x5F),
        Some(ScanCode::plain(0x47)),
        Some(0x67),
    ), // KP 7
    m(
        72,
        HidUsage::keyboard(0x60),
        Some(ScanCode::plain(0x48)),
        Some(0x68),
    ), // KP 8
    m(
        73,
        HidUsage::keyboard(0x61),
        Some(ScanCode::plain(0x49)),
        Some(0x69),
    ), // KP 9
    m(
        74,
        HidUsage::keyboard(0x56),
        Some(ScanCode::plain(0x4A)),
        Some(0x6D),
    ), // KP -
    m(
        75,
        HidUsage::keyboard(0x5C),
        Some(ScanCode::plain(0x4B)),
        Some(0x64),
    ), // KP 4
    m(
        76,
        HidUsage::keyboard(0x5D),
        Some(ScanCode::plain(0x4C)),
        Some(0x65),
    ), // KP 5
    m(
        77,
        HidUsage::keyboard(0x5E),
        Some(ScanCode::plain(0x4D)),
        Some(0x66),
    ), // KP 6
    m(
        78,
        HidUsage::keyboard(0x57),
        Some(ScanCode::plain(0x4E)),
        Some(0x6B),
    ), // KP +
    m(
        79,
        HidUsage::keyboard(0x59),
        Some(ScanCode::plain(0x4F)),
        Some(0x61),
    ), // KP 1
    m(
        80,
        HidUsage::keyboard(0x5A),
        Some(ScanCode::plain(0x50)),
        Some(0x62),
    ), // KP 2
    m(
        81,
        HidUsage::keyboard(0x5B),
        Some(ScanCode::plain(0x51)),
        Some(0x63),
    ), // KP 3
    m(
        82,
        HidUsage::keyboard(0x62),
        Some(ScanCode::plain(0x52)),
        Some(0x60),
    ), // KP 0
    m(
        83,
        HidUsage::keyboard(0x63),
        Some(ScanCode::plain(0x53)),
        Some(0x6E),
    ), // KP .
    m(
        86,
        HidUsage::keyboard(0x64),
        Some(ScanCode::plain(0x56)),
        Some(0xE2),
    ), // Non-US \
    m(
        87,
        HidUsage::keyboard(0x44),
        Some(ScanCode::plain(0x57)),
        Some(0x7A),
    ), // F11
    m(
        88,
        HidUsage::keyboard(0x45),
        Some(ScanCode::plain(0x58)),
        Some(0x7B),
    ), // F12
    m(
        96,
        HidUsage::keyboard(0x58),
        Some(ScanCode::extended(0x1C)),
        None,
    ), // KP Enter
    m(
        97,
        HidUsage::keyboard(0xE4),
        Some(ScanCode::extended(0x1D)),
        Some(0xA3),
    ), // Right Ctrl
    m(
        98,
        HidUsage::keyboard(0x54),
        Some(ScanCode::extended(0x35)),
        Some(0x6F),
    ), // KP /
    m(
        99,
        HidUsage::keyboard(0x46),
        Some(ScanCode::extended(0x37)),
        Some(0x2C),
    ), // Print Screen / SysRq
    m(
        100,
        HidUsage::keyboard(0xE6),
        Some(ScanCode::extended(0x38)),
        Some(0xA5),
    ), // Right Alt
    m(
        102,
        HidUsage::keyboard(0x4A),
        Some(ScanCode::extended(0x47)),
        Some(0x24),
    ), // Home
    m(
        103,
        HidUsage::keyboard(0x52),
        Some(ScanCode::extended(0x48)),
        Some(0x26),
    ), // Up
    m(
        104,
        HidUsage::keyboard(0x4B),
        Some(ScanCode::extended(0x49)),
        Some(0x21),
    ), // Page Up
    m(
        105,
        HidUsage::keyboard(0x50),
        Some(ScanCode::extended(0x4B)),
        Some(0x25),
    ), // Left
    m(
        106,
        HidUsage::keyboard(0x4F),
        Some(ScanCode::extended(0x4D)),
        Some(0x27),
    ), // Right
    m(
        107,
        HidUsage::keyboard(0x4D),
        Some(ScanCode::extended(0x4F)),
        Some(0x23),
    ), // End
    m(
        108,
        HidUsage::keyboard(0x51),
        Some(ScanCode::extended(0x50)),
        Some(0x28),
    ), // Down
    m(
        109,
        HidUsage::keyboard(0x4E),
        Some(ScanCode::extended(0x51)),
        Some(0x22),
    ), // Page Down
    m(
        110,
        HidUsage::keyboard(0x49),
        Some(ScanCode::extended(0x52)),
        Some(0x2D),
    ), // Insert
    m(
        111,
        HidUsage::keyboard(0x4C),
        Some(ScanCode::extended(0x53)),
        Some(0x2E),
    ), // Delete
    m(113, HidUsage::keyboard(0x7F), None, Some(0xAD)), // Mute
    m(114, HidUsage::keyboard(0x81), None, Some(0xAE)), // Volume Down
    m(115, HidUsage::keyboard(0x80), None, Some(0xAF)), // Volume Up
    m(
        117,
        HidUsage::keyboard(0x67),
        Some(ScanCode::plain(0x59)),
        Some(0x92),
    ), // KP =
    m(119, HidUsage::keyboard(0x48), None, Some(0x13)), // Pause
    m(
        125,
        HidUsage::keyboard(0xE3),
        Some(ScanCode::extended(0x5B)),
        Some(0x5B),
    ), // Left Meta
    m(
        126,
        HidUsage::keyboard(0xE7),
        Some(ScanCode::extended(0x5C)),
        Some(0x5C),
    ), // Right Meta
    m(
        127,
        HidUsage::keyboard(0x65),
        Some(ScanCode::extended(0x5D)),
        Some(0x5D),
    ), // Compose / Application (Menu)
    m(128, HidUsage::consumer(0x226), None, Some(0xA9)), // Browser Stop
    m(139, HidUsage::consumer(0x40), None, None),       // Menu
    m(158, HidUsage::consumer(0x224), None, Some(0xA6)), // Browser Back
    m(159, HidUsage::consumer(0x225), None, Some(0xA7)), // Browser Forward
    m(163, HidUsage::consumer(0xB5), None, Some(0xB0)), // Next Track
    m(164, HidUsage::consumer(0xCD), None, Some(0xB3)), // Play/Pause
    m(165, HidUsage::consumer(0xB6), None, Some(0xB1)), // Previous Track
    m(166, HidUsage::consumer(0xB7), None, Some(0xB2)), // Stop
    m(172, HidUsage::consumer(0x223), None, Some(0xAC)), // Browser Home
    m(173, HidUsage::consumer(0x227), None, Some(0xA8)), // Browser Refresh
    m(
        183,
        HidUsage::keyboard(0x68),
        Some(ScanCode::plain(0x64)),
        Some(0x7C),
    ), // F13
    m(
        184,
        HidUsage::keyboard(0x69),
        Some(ScanCode::plain(0x65)),
        Some(0x7D),
    ), // F14
    m(
        185,
        HidUsage::keyboard(0x6A),
        Some(ScanCode::plain(0x66)),
        Some(0x7E),
    ), // F15
    m(
        186,
        HidUsage::keyboard(0x6B),
        Some(ScanCode::plain(0x67)),
        Some(0x7F),
    ), // F16
    m(
        187,
        HidUsage::keyboard(0x6C),
        Some(ScanCode::plain(0x68)),
        Some(0x80),
    ), // F17
    m(
        188,
        HidUsage::keyboard(0x6D),
        Some(ScanCode::plain(0x69)),
        Some(0x81),
    ), // F18
    m(
        189,
        HidUsage::keyboard(0x6E),
        Some(ScanCode::plain(0x6A)),
        Some(0x82),
    ), // F19
    m(
        190,
        HidUsage::keyboard(0x6F),
        Some(ScanCode::plain(0x6B)),
        Some(0x83),
    ), // F20
    m(
        191,
        HidUsage::keyboard(0x70),
        Some(ScanCode::plain(0x6C)),
        Some(0x84),
    ), // F21
    m(
        192,
        HidUsage::keyboard(0x71),
        Some(ScanCode::plain(0x6D)),
        Some(0x85),
    ), // F22
    m(
        193,
        HidUsage::keyboard(0x72),
        Some(ScanCode::plain(0x6E)),
        Some(0x86),
    ), // F23
    m(
        194,
        HidUsage::keyboard(0x73),
        Some(ScanCode::plain(0x76)),
        Some(0x87),
    ), // F24
    m(0x110, HidUsage::button(1), None, Some(0x01)),    // BTN_LEFT
    m(0x111, HidUsage::button(2), None, Some(0x02)),    // BTN_RIGHT
    m(0x112, HidUsage::button(3), None, Some(0x04)),    // BTN_MIDDLE
    m(0x113, HidUsage::button(4), None, Some(0x05)),    // BTN_SIDE
    m(0x114, HidUsage::button(5), None, Some(0x06)),    // BTN_EXTRA
    m(0x115, HidUsage::button(6), None, None),          // BTN_FORWARD
    m(0x116, HidUsage::button(7), None, None),          // BTN_BACK
    m(0x117, HidUsage::button(8), None, None),          // BTN_TASK
];

fn by_evdev(code: u16) -> Option<&'static Mapping> {
    MAPPINGS
        .binary_search_by_key(&code, |mapping| mapping.evdev)
        .ok()
        .map(|index| &MAPPINGS[index])
}

/// Translate an `evdev` key or button code to its USB HID usage.
pub fn evdev_to_hid(code: u16) -> Option<HidUsage> {
    by_evdev(code).map(|mapping| mapping.hid)
}

/// Translate a USB HID usage back to an `evdev` code.
pub fn hid_to_evdev(usage: HidUsage) -> Option<u16> {
    MAPPINGS
        .iter()
        .find(|mapping| mapping.hid == usage)
        .map(|mapping| mapping.evdev)
}

/// Translate an `evdev` key code to an IBM PC set-1 scan code.
pub fn evdev_to_scan(code: u16) -> Option<ScanCode> {
    by_evdev(code).and_then(|mapping| mapping.scan)
}

/// Translate an IBM PC set-1 scan code back to an `evdev` code.
pub fn scan_to_evdev(scan: ScanCode) -> Option<u16> {
    MAPPINGS
        .iter()
        .find(|mapping| mapping.scan == Some(scan))
        .map(|mapping| mapping.evdev)
}

/// Translate an `evdev` key or button code to a Windows virtual-key code.
pub fn evdev_to_vk(code: u16) -> Option<u16> {
    by_evdev(code).and_then(|mapping| mapping.vk)
}

/// Translate a Windows virtual-key code back to an `evdev` code.
pub fn vk_to_evdev(vk: u16) -> Option<u16> {
    MAPPINGS
        .iter()
        .find(|mapping| mapping.vk == Some(vk))
        .map(|mapping| mapping.evdev)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ModifierRole {
    Control,
    Shift,
    Alt,
    Super,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ModifierSide {
    Left,
    Right,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Modifier {
    pub role: ModifierRole,
    pub side: ModifierSide,
}

impl Modifier {
    pub const fn pc_name(self) -> &'static str {
        match self.role {
            ModifierRole::Control => "Ctrl",
            ModifierRole::Shift => "Shift",
            ModifierRole::Alt => "Alt",
            ModifierRole::Super => "Super",
        }
    }

    pub const fn mac_name(self) -> &'static str {
        match self.role {
            ModifierRole::Control => "Control",
            ModifierRole::Shift => "Shift",
            ModifierRole::Alt => "Option",
            ModifierRole::Super => "Command",
        }
    }
}

pub fn modifier(code: u16) -> Option<Modifier> {
    let (role, side) = match code {
        29 => (ModifierRole::Control, ModifierSide::Left),
        97 => (ModifierRole::Control, ModifierSide::Right),
        42 => (ModifierRole::Shift, ModifierSide::Left),
        54 => (ModifierRole::Shift, ModifierSide::Right),
        56 => (ModifierRole::Alt, ModifierSide::Left),
        100 => (ModifierRole::Alt, ModifierSide::Right),
        125 => (ModifierRole::Super, ModifierSide::Left),
        126 => (ModifierRole::Super, ModifierSide::Right),
        _ => return None,
    };
    Some(Modifier { role, side })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MacModifier {
    Control,
    Shift,
    Option,
    Command,
}

/// Map a physical modifier role to the macOS key it represents.
pub const fn mac_modifier(role: ModifierRole) -> MacModifier {
    match role {
        ModifierRole::Control => MacModifier::Control,
        ModifierRole::Shift => MacModifier::Shift,
        ModifierRole::Alt => MacModifier::Option,
        ModifierRole::Super => MacModifier::Command,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModifierConvention {
    Pc,
    Mac,
}

/// Human-readable modifier name used by UI and configuration diagnostics.
pub fn modifier_name(code: u16, convention: ModifierConvention) -> Option<&'static str> {
    modifier(code).map(|modifier| match convention {
        ModifierConvention::Pc => modifier.pc_name(),
        ModifierConvention::Mac => modifier.mac_name(),
    })
}

/// Resolve a human-readable key name to an `evdev` key code.
/// This is intentionally a small configuration vocabulary, not a layout
/// engine: names are US-keyboard physical keys and common media/power keys.
pub fn evdev_from_name(name: &str) -> Option<u16> {
    let name = name.trim().to_ascii_lowercase();
    let code = match name.as_str() {
        "esc" | "escape" => 1,
        "1" => 2,
        "2" => 3,
        "3" => 4,
        "4" => 5,
        "5" => 6,
        "6" => 7,
        "7" => 8,
        "8" => 9,
        "9" => 10,
        "0" => 11,
        "minus" => 12,
        "equal" => 13,
        "backspace" => 14,
        "tab" => 15,
        "q" => 16,
        "w" => 17,
        "e" => 18,
        "r" => 19,
        "t" => 20,
        "y" => 21,
        "u" => 22,
        "i" => 23,
        "o" => 24,
        "p" => 25,
        "leftbrace" | "[" => 26,
        "rightbrace" | "]" => 27,
        "enter" | "return" => 28,
        "leftctrl" | "leftcontrol" => 29,
        "a" => 30,
        "s" => 31,
        "d" => 32,
        "f" => 33,
        "g" => 34,
        "h" => 35,
        "j" => 36,
        "k" => 37,
        "l" => 38,
        "semicolon" | ";" => 39,
        "apostrophe" | "\'" => 40,
        "grave" | "`" => 41,
        "leftshift" => 42,
        "backslash" | "\\" => 43,
        "z" => 44,
        "x" => 45,
        "c" => 46,
        "v" => 47,
        "b" => 48,
        "n" => 49,
        "m" => 50,
        "comma" | "," => 51,
        "period" | "dot" | "." => 52,
        "slash" | "/" => 53,
        "rightshift" => 54,
        "kpasterisk" => 55,
        "leftalt" => 56,
        "space" => 57,
        "capslock" => 58,
        "f1" => 59,
        "f2" => 60,
        "f3" => 61,
        "f4" => 62,
        "f5" => 63,
        "f6" => 64,
        "f7" => 65,
        "f8" => 66,
        "f9" => 67,
        "f10" => 68,
        "numlock" => 69,
        "scrolllock" => 70,
        "kp7" => 71,
        "kp8" => 72,
        "kp9" => 73,
        "kpminus" => 74,
        "kp4" => 75,
        "kp5" => 76,
        "kp6" => 77,
        "kpplus" => 78,
        "kp1" => 79,
        "kp2" => 80,
        "kp3" => 81,
        "kp0" => 82,
        "kpdot" => 83,
        "f11" => 87,
        "f12" => 88,
        "kpenter" => 96,
        "rightctrl" | "rightcontrol" => 97,
        "kpslash" => 98,
        "printscreen" | "print" | "sysrq" => 99,
        "rightalt" => 100,
        "home" => 102,
        "up" => 103,
        "pageup" | "pgup" => 104,
        "left" => 105,
        "right" => 106,
        "end" => 107,
        "down" => 108,
        "pagedown" | "pgdn" => 109,
        "insert" | "ins" => 110,
        "delete" | "del" => 111,
        "mute" => 113,
        "volumedown" => 114,
        "volumeup" => 115,
        "power" => 116,
        "kpequal" => 117,
        "pause" => 119,
        "sleep" => 142,
        "wakeup" | "wake" => 143,
        "suspend" => 205,
        "leftmeta" | "leftsuper" | "super" | "win" | "command" => 125,
        "rightmeta" | "rightsuper" => 126,
        "menu" => 127,
        "nextsong" | "nexttrack" => 163,
        "playpause" => 164,
        "prevsong" | "previoustrack" => 165,
        "stopcd" => 166,
        "f13" => 183,
        "f14" => 184,
        "f15" => 185,
        "f16" => 186,
        "f17" => 187,
        "f18" => 188,
        "f19" => 189,
        "f20" => 190,
        "f21" => 191,
        "f22" => 192,
        "f23" => 193,
        "f24" => 194,
        _ => return None,
    };
    Some(code)
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY_ESC: u16 = 1;
    const KEY_1: u16 = 2;
    const KEY_A: u16 = 30;
    const KEY_COMPOSE: u16 = 127;
    const KEY_LEFTCTRL: u16 = 29;
    const KEY_LEFTSHIFT: u16 = 42;
    const KEY_LEFTALT: u16 = 56;
    const KEY_LEFTMETA: u16 = 125;
    const KEY_RIGHTCTRL: u16 = 97;
    const KEY_RIGHTSHIFT: u16 = 54;
    const KEY_RIGHTALT: u16 = 100;
    const KEY_RIGHTMETA: u16 = 126;
    const KEY_LEFT: u16 = 105;
    const KEY_UP: u16 = 103;
    const KEY_RIGHT: u16 = 106;
    const KEY_DOWN: u16 = 108;
    const KEY_INSERT: u16 = 110;
    const KEY_DELETE: u16 = 111;
    const KEY_HOME: u16 = 102;
    const KEY_END: u16 = 107;
    const KEY_PAGEUP: u16 = 104;
    const KEY_PAGEDOWN: u16 = 109;
    const KEY_KP0: u16 = 82;
    const KEY_KP1: u16 = 79;
    const KEY_KP9: u16 = 73;
    const KEY_KPENTER: u16 = 96;
    const KEY_KPSLASH: u16 = 98;
    const KEY_KPASTERISK: u16 = 55;
    const KEY_KPMINUS: u16 = 74;
    const KEY_KPPLUS: u16 = 78;
    const KEY_KPDOT: u16 = 83;
    const KEY_MUTE: u16 = 113;
    const KEY_VOLUMEDOWN: u16 = 114;
    const KEY_VOLUMEUP: u16 = 115;
    const KEY_NEXTSONG: u16 = 163;
    const KEY_PLAYPAUSE: u16 = 164;
    const KEY_PREVIOUSSONG: u16 = 165;
    const KEY_STOPCD: u16 = 166;
    const BTN_LEFT: u16 = 0x110;
    const BTN_RIGHT: u16 = 0x111;
    const BTN_MIDDLE: u16 = 0x112;
    const BTN_SIDE: u16 = 0x113;
    const BTN_EXTRA: u16 = 0x114;
    const KEY_F13: u16 = 183;
    const KEY_F24: u16 = 194;

    #[test]
    fn common_keys_have_expected_hid_scan_and_vk_codes() {
        assert_eq!(evdev_to_hid(KEY_A), Some(HidUsage::keyboard(0x04)));
        assert_eq!(evdev_to_hid(KEY_1), Some(HidUsage::keyboard(0x1E)));
        assert_eq!(evdev_to_hid(KEY_ESC), Some(HidUsage::keyboard(0x29)));
        assert_eq!(evdev_to_hid(KEY_LEFT), Some(HidUsage::keyboard(0x50)));
        assert_eq!(evdev_to_scan(KEY_LEFT), Some(ScanCode::extended(0x4B)));
        assert_eq!(evdev_to_vk(KEY_LEFT), Some(0x25));
        assert_eq!(evdev_to_scan(KEY_A), Some(ScanCode::plain(0x1E)));
        assert_eq!(evdev_to_vk(KEY_A), Some(0x41));
    }

    #[test]
    fn layout_toggles_and_altgr_keep_physical_identity() {
        // Caps Lock, Num Lock, and AltGr are physical keys here. Layout and
        // IME state are interpreted by the target OS, not encoded in text.
        for (evdev, vk, scan, hid) in [
            (
                58u16,
                0x14u16,
                ScanCode::plain(0x3A),
                HidUsage::keyboard(0x39),
            ),
            (69, 0x90, ScanCode::extended(0x45), HidUsage::keyboard(0x53)),
            (
                100,
                0xA5,
                ScanCode::extended(0x38),
                HidUsage::keyboard(0xE6),
            ),
        ] {
            assert_eq!(evdev_to_vk(evdev), Some(vk));
            assert_eq!(evdev_to_scan(evdev), Some(scan));
            assert_eq!(evdev_to_hid(evdev), Some(hid));
            assert_eq!(vk_to_evdev(vk), Some(evdev));
            assert_eq!(scan_to_evdev(scan), Some(evdev));
            assert_eq!(hid_to_evdev(hid), Some(evdev));
        }
        assert_eq!(modifier(100).map(|m| m.role), Some(ModifierRole::Alt));
        assert_eq!(
            modifier(KEY_LEFTALT).map(|m| m.role),
            Some(ModifierRole::Alt)
        );
        assert_ne!(KEY_LEFTALT, KEY_RIGHTALT);
    }

    #[test]
    fn left_and_right_modifiers_are_distinct() {
        assert_eq!(evdev_to_hid(KEY_LEFTCTRL), Some(HidUsage::keyboard(0xE0)));
        assert_eq!(evdev_to_hid(KEY_RIGHTCTRL), Some(HidUsage::keyboard(0xE4)));
        assert_eq!(evdev_to_hid(KEY_LEFTSHIFT), Some(HidUsage::keyboard(0xE1)));
        assert_eq!(evdev_to_hid(KEY_RIGHTSHIFT), Some(HidUsage::keyboard(0xE5)));
        assert_eq!(evdev_to_hid(KEY_LEFTALT), Some(HidUsage::keyboard(0xE2)));
        assert_eq!(evdev_to_hid(KEY_RIGHTALT), Some(HidUsage::keyboard(0xE6)));
        assert_eq!(evdev_to_hid(KEY_LEFTMETA), Some(HidUsage::keyboard(0xE3)));
        assert_eq!(evdev_to_hid(KEY_RIGHTMETA), Some(HidUsage::keyboard(0xE7)));

        assert_eq!(evdev_to_scan(KEY_RIGHTCTRL), Some(ScanCode::extended(0x1D)));
        assert_eq!(evdev_to_scan(KEY_RIGHTALT), Some(ScanCode::extended(0x38)));
        assert_eq!(evdev_to_scan(KEY_LEFTMETA), Some(ScanCode::extended(0x5B)));
        assert_eq!(evdev_to_scan(KEY_RIGHTMETA), Some(ScanCode::extended(0x5C)));
        assert_eq!(evdev_to_vk(KEY_RIGHTALT), Some(0xA5));
        assert_eq!(evdev_to_vk(KEY_RIGHTMETA), Some(0x5C));
    }

    #[test]
    fn extended_navigation_keys_use_e0_scan_codes() {
        for (evdev, scan, vk) in [
            (KEY_UP, 0x48, 0x26),
            (KEY_DOWN, 0x50, 0x28),
            (KEY_LEFT, 0x4B, 0x25),
            (KEY_RIGHT, 0x4D, 0x27),
            (KEY_INSERT, 0x52, 0x2D),
            (KEY_DELETE, 0x53, 0x2E),
            (KEY_HOME, 0x47, 0x24),
            (KEY_END, 0x4F, 0x23),
            (KEY_PAGEUP, 0x49, 0x21),
            (KEY_PAGEDOWN, 0x51, 0x22),
        ] {
            assert_eq!(
                evdev_to_scan(evdev),
                Some(ScanCode::extended(scan)),
                "evdev {evdev}"
            );
            assert_eq!(evdev_to_vk(evdev), Some(vk), "evdev {evdev}");
        }
    }

    #[test]
    fn keypad_codes_are_complete_and_unambiguous() {
        for (evdev, hid, scan, vk) in [
            (KEY_KP0, 0x62, ScanCode::plain(0x52), 0x60),
            (KEY_KP1, 0x59, ScanCode::plain(0x4F), 0x61),
            (KEY_KP9, 0x61, ScanCode::plain(0x49), 0x69),
            (KEY_KPDOT, 0x63, ScanCode::plain(0x53), 0x6E),
            (KEY_KPSLASH, 0x54, ScanCode::extended(0x35), 0x6F),
            (KEY_KPASTERISK, 0x55, ScanCode::plain(0x37), 0x6A),
            (KEY_KPMINUS, 0x56, ScanCode::plain(0x4A), 0x6D),
            (KEY_KPPLUS, 0x57, ScanCode::plain(0x4E), 0x6B),
        ] {
            assert_eq!(evdev_to_hid(evdev), Some(HidUsage::keyboard(hid)));
            assert_eq!(evdev_to_scan(evdev), Some(scan));
            assert_eq!(evdev_to_vk(evdev), Some(vk));
        }
        assert_eq!(evdev_to_hid(KEY_KPENTER), Some(HidUsage::keyboard(0x58)));
        assert_eq!(evdev_to_scan(KEY_KPENTER), Some(ScanCode::extended(0x1C)));
        assert_eq!(evdev_to_vk(KEY_KPENTER), None);
    }

    #[test]
    fn numlock_is_extended_and_menu_uses_the_application_key() {
        assert_eq!(evdev_to_scan(69), Some(ScanCode::extended(0x45)));
        assert_eq!(evdev_from_name("menu"), Some(KEY_COMPOSE));
    }

    #[test]
    fn menu_uses_the_canonical_linux_compose_code() {
        assert_eq!(evdev_to_hid(KEY_COMPOSE), Some(HidUsage::keyboard(0x65)));
        assert_eq!(evdev_to_scan(KEY_COMPOSE), Some(ScanCode::extended(0x5D)));
        assert_eq!(evdev_to_vk(KEY_COMPOSE), Some(0x5D));
        assert_eq!(evdev_to_hid(139), Some(HidUsage::consumer(0x40)));
        assert_eq!(evdev_to_scan(139), None);
        assert_eq!(evdev_to_vk(139), None);
    }

    #[test]
    fn extended_function_keys_keep_their_scan_codes() {
        for (evdev, scan) in [
            (KEY_F13, 0x64),
            (184, 0x65),
            (185, 0x66),
            (186, 0x67),
            (187, 0x68),
            (188, 0x69),
            (189, 0x6A),
            (190, 0x6B),
            (191, 0x6C),
            (192, 0x6D),
            (193, 0x6E),
            (KEY_F24, 0x76),
        ] {
            assert_eq!(
                evdev_to_scan(evdev),
                Some(ScanCode::plain(scan)),
                "evdev {evdev}"
            );
        }
    }

    #[test]
    fn media_and_mouse_keys_use_their_hid_pages_and_vk_codes() {
        for (evdev, hid, vk) in [
            (KEY_MUTE, HidUsage::keyboard(0x7F), 0xAD),
            (KEY_VOLUMEDOWN, HidUsage::keyboard(0x81), 0xAE),
            (KEY_VOLUMEUP, HidUsage::keyboard(0x80), 0xAF),
            (KEY_NEXTSONG, HidUsage::consumer(0xB5), 0xB0),
            (KEY_PLAYPAUSE, HidUsage::consumer(0xCD), 0xB3),
            (KEY_PREVIOUSSONG, HidUsage::consumer(0xB6), 0xB1),
            (KEY_STOPCD, HidUsage::consumer(0xB7), 0xB2),
        ] {
            assert_eq!(evdev_to_hid(evdev), Some(hid), "evdev {evdev}");
            assert_eq!(evdev_to_vk(evdev), Some(vk), "evdev {evdev}");
        }

        for (evdev, usage, vk) in [
            (BTN_LEFT, 1, 0x01),
            (BTN_RIGHT, 2, 0x02),
            (BTN_MIDDLE, 3, 0x04),
            (BTN_SIDE, 4, 0x05),
            (BTN_EXTRA, 5, 0x06),
        ] {
            assert_eq!(evdev_to_hid(evdev), Some(HidUsage::button(usage)));
            assert_eq!(evdev_to_vk(evdev), Some(vk));
        }
    }

    #[test]
    fn every_mapping_round_trips_through_its_encodings() {
        assert!(
            MAPPINGS
                .windows(2)
                .all(|pair| pair[0].evdev < pair[1].evdev),
            "MAPPINGS must stay sorted and unique by evdev code"
        );
        for mapping in MAPPINGS {
            assert_eq!(
                evdev_to_hid(mapping.evdev),
                Some(mapping.hid),
                "forward HID for evdev {}",
                mapping.evdev
            );
            assert_eq!(
                evdev_to_scan(mapping.evdev),
                mapping.scan,
                "forward scan for evdev {}",
                mapping.evdev
            );
            assert_eq!(
                evdev_to_vk(mapping.evdev),
                mapping.vk,
                "forward VK for evdev {}",
                mapping.evdev
            );
            assert_eq!(
                hid_to_evdev(mapping.hid),
                Some(mapping.evdev),
                "HID {:?} for evdev {}",
                mapping.hid,
                mapping.evdev
            );
            if let Some(scan) = mapping.scan {
                assert_eq!(
                    scan_to_evdev(scan),
                    Some(mapping.evdev),
                    "scan {scan:?} for evdev {}",
                    mapping.evdev
                );
            }
            if let Some(vk) = mapping.vk {
                assert_eq!(
                    vk_to_evdev(vk),
                    Some(mapping.evdev),
                    "VK {vk:#04x} for evdev {}",
                    mapping.evdev
                );
            }
        }
    }

    #[test]
    fn dead_key_triggers_stay_physical_for_target_layout_composition() {
        // Layouts such as US-International use these physical keys as dead
        // keys. The mapping must preserve the key and its release boundary;
        // composing an accented character is entirely the target layout's job.
        for (evdev, scan, vk) in [
            (26u16, ScanCode::plain(0x1A), 0xDBu16), // [ / dead diaeresis
            (27, ScanCode::plain(0x1B), 0xDD),       // ] / dead acute
            (39, ScanCode::plain(0x27), 0xBA),       // ; / dead ogonek
            (40, ScanCode::plain(0x28), 0xDE),       // ' / dead acute
            (41, ScanCode::plain(0x29), 0xC0),       // ` / dead grave
            (43, ScanCode::plain(0x2B), 0xDC),       // \ / dead circumflex
            (86, ScanCode::plain(0x56), 0xE2),       // 102nd / non-US \
        ] {
            assert_eq!(evdev_to_scan(evdev), Some(scan), "evdev {evdev}");
            assert_eq!(evdev_to_vk(evdev), Some(vk), "evdev {evdev}");
            assert_eq!(scan_to_evdev(scan), Some(evdev), "scan {scan:?}");
            assert_eq!(vk_to_evdev(vk), Some(evdev), "vk {vk:#04x}");
            assert_eq!(
                evdev_to_hid(evdev).and_then(hid_to_evdev),
                Some(evdev),
                "hid round trip for evdev {evdev}"
            );
        }
    }

    #[test]
    fn altgr_and_compose_sequences_preserve_physical_order_and_release() {
        // AltGr is a real right-alt modifier, never a synthesized left Ctrl.
        assert_eq!(vk_to_evdev(0xA5), Some(KEY_RIGHTALT));
        assert_eq!(evdev_to_scan(KEY_RIGHTALT), Some(ScanCode::extended(0x38)));
        assert_eq!(evdev_to_vk(KEY_RIGHTALT), Some(0xA5));
        assert_ne!(modifier(KEY_RIGHTALT), modifier(KEY_LEFTALT));

        // AltGr + dead-key trigger + arbitrary letter + compose/menu each map
        // independently, so the target layout and IME see the same order.
        let sequence = [KEY_RIGHTALT, 40, KEY_A, KEY_COMPOSE];
        let mapped: Vec<(u16, Option<ScanCode>, Option<u16>)> = sequence
            .into_iter()
            .map(|evdev| (evdev, evdev_to_scan(evdev), evdev_to_vk(evdev)))
            .collect();
        assert_eq!(
            mapped[0],
            (KEY_RIGHTALT, Some(ScanCode::extended(0x38)), Some(0xA5))
        );
        assert_eq!(mapped[1], (40, Some(ScanCode::plain(0x28)), Some(0xDE)));
        assert_eq!(mapped[2], (KEY_A, Some(ScanCode::plain(0x1E)), Some(0x41)));
        assert_eq!(
            mapped[3],
            (KEY_COMPOSE, Some(ScanCode::extended(0x5D)), Some(0x5D))
        );
        assert_eq!(
            scan_to_evdev(ScanCode::extended(0x5D)),
            Some(KEY_COMPOSE),
            "compose/menu must survive as its physical key for target IME handling"
        );
    }

    #[test]
    fn modifier_habit_names_follow_pc_and_mac_conventions() {
        assert_eq!(
            modifier(KEY_LEFTMETA),
            Some(Modifier {
                role: ModifierRole::Super,
                side: ModifierSide::Left
            })
        );
        assert_eq!(mac_modifier(ModifierRole::Super), MacModifier::Command);
        assert_eq!(mac_modifier(ModifierRole::Alt), MacModifier::Option);
        assert_eq!(mac_modifier(ModifierRole::Control), MacModifier::Control);
        assert_eq!(
            modifier_name(KEY_LEFTMETA, ModifierConvention::Mac),
            Some("Command")
        );
        assert_eq!(
            modifier_name(KEY_LEFTALT, ModifierConvention::Mac),
            Some("Option")
        );
        assert_eq!(
            modifier_name(KEY_RIGHTCTRL, ModifierConvention::Mac),
            Some("Control")
        );
        assert_eq!(
            modifier_name(KEY_LEFTSHIFT, ModifierConvention::Pc),
            Some("Shift")
        );
        assert_eq!(
            modifier_name(KEY_RIGHTMETA, ModifierConvention::Pc),
            Some("Super")
        );
        assert_eq!(modifier_name(KEY_A, ModifierConvention::Pc), None);
    }

    #[test]
    fn configuration_names_resolve_common_keys_and_aliases() {
        assert_eq!(evdev_from_name("Power"), Some(116));
        assert_eq!(evdev_from_name("printscreen"), Some(99));
        assert_eq!(evdev_from_name("DEL"), Some(111));
        assert_eq!(evdev_from_name("PageUp"), Some(104));
        assert_eq!(evdev_from_name("super"), Some(125));
        assert_eq!(evdev_from_name("F24"), Some(194));
        assert_eq!(evdev_from_name("not-a-key"), None);
    }

    #[test]
    fn unknown_codes_return_none() {
        assert_eq!(evdev_to_hid(0xFFFF), None);
        assert_eq!(hid_to_evdev(HidUsage::keyboard(0xFFFF)), None);
        assert_eq!(evdev_to_scan(0xFFFF), None);
        assert_eq!(scan_to_evdev(ScanCode::plain(0xFF)), None);
        assert_eq!(evdev_to_vk(0xFFFF), None);
        assert_eq!(vk_to_evdev(0xFFFF), None);
    }
}
