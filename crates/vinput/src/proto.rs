use std::sync::atomic::{AtomicI32, AtomicU32, AtomicUsize};

// Shared-memory protocol between host and sidecar DLL.
// Host and DLL include this exact file so the repr(C) layout never diverges.

pub const SHM_MAGIC: u32 = 0x5056_4531;
pub const ABI_VERSION: u32 = 4;
pub const TEXT_CAP: usize = 256;

pub const CMD_CLICK: u32 = 1;
pub const CMD_KEY: u32 = 2;
pub const CMD_TEXT: u32 = 3;
pub const CMD_FOCUS: u32 = 4;
pub const CMD_SCROLL: u32 = 5;
pub const CMD_DRAG: u32 = 6;

pub const MOD_CTRL: u32 = 1;
pub const MOD_SHIFT: u32 = 2;
pub const MOD_ALT: u32 = 4;

#[repr(C)]
pub struct SharedState {
    pub magic: AtomicU32,
    pub abi_version: AtomicU32,
    pub enabled: AtomicU32,
    pub init_stage: AtomicU32,

    pub cmd_kind: AtomicU32,
    pub root_hwnd: AtomicUsize,
    pub target_hwnd: AtomicUsize,
    pub x: AtomicI32,
    pub y: AtomicI32,
    pub button: AtomicU32,
    pub count: AtomicU32,
    pub vk: AtomicU32,
    pub mods: AtomicU32,
    pub text: [u16; TEXT_CAP],
    pub text_len: AtomicU32,

    pub cmd_requested: AtomicU32,
    pub cmd_done: AtomicU32,
    pub cmd_result: AtomicI32,

    pub focus_blocked: AtomicU32,
    pub cursor_virt_hits: AtomicU32,
    pub key_virt_hits: AtomicU32,
    pub last_text_after_len: AtomicU32,
    pub last_text_expected_len: AtomicU32,

    // Added in ABI v4: virtual focus and extended mouse coordinates.
    pub focus_hwnd: AtomicUsize,
    pub x2: AtomicI32,
    pub y2: AtomicI32,
    pub scroll_dx: AtomicI32,
    pub scroll_dy: AtomicI32,
    pub owner_pid: AtomicU32,
}
