//! Live experiments for letterboxed Streamline presents.

use std::sync::atomic::{AtomicU8, AtomicU64, Ordering::Relaxed};

use windows::Win32::Graphics::Direct3D12::*;

pub(super) const RESET: u8 = 1;
pub(super) const MASK: u8 = 2;
pub(super) const EXTENT: u8 = 4;
pub(super) const RESTORE: u8 = 8;
const ALL: u8 = RESET | MASK | EXTENT | RESTORE;
static ACTIVE: AtomicU8 = AtomicU8::new(0);
static HELD: AtomicU8 = AtomicU8::new(0);
static TOUCHED: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

pub(super) fn active() -> u8 {
    ACTIVE.load(Relaxed)
}

pub(super) fn touched(candidate: u8) {
    TOUCHED[candidate.trailing_zeros() as usize].fetch_add(1, Relaxed);
}

fn name(active: u8) -> &'static str {
    match active {
        RESET => "1 Reset",
        MASK => "2 Inputs",
        EXTENT => "3 Extent",
        RESTORE => "4 Restore",
        ALL => "1+2+3+4",
        _ => "Off",
    }
}

pub(in crate::slfg) fn summary() -> (&'static str, [u64; 4]) {
    (name(active()), TOUCHED.each_ref().map(|n| n.load(Relaxed)))
}

/// Poll alongside F9, with the title window in focus.
pub(super) fn poll_keys() {
    use windows::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;
    // SAFETY: queries of virtual key state. F11 / [ and F12 / ].
    let down = |key| unsafe { GetAsyncKeyState(key) } < 0;
    let keys = u8::from(down(0x7a) || down(0xdb)) | (u8::from(down(0x7b) || down(0xdd)) << 1);
    let pressed = keys & !HELD.swap(keys, Relaxed);
    if pressed & 1 != 0 {
        select(if active() == ALL { 0 } else { ALL });
    }
    if pressed & 2 != 0 {
        select(match active() {
            0 | ALL => RESET,
            RESET => MASK,
            MASK => EXTENT,
            EXTENT => RESTORE,
            _ => 0,
        });
    }
}

fn select(active: u8) {
    ACTIVE.store(active, Relaxed);
    tracing::info!(active = name(active), "Streamline letterbox candidates");
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct Rows {
    pub(super) top: u32,
    pub(super) bottom: u32,
    pub(super) height: u32,
}

pub(crate) type Readback = (ID3D12Resource, D3D12_PLACED_SUBRESOURCE_FOOTPRINT);

/// Read final colour before the layer panel. The bytes are used only to
/// find the two edges and are discarded before presenting.
pub(super) fn detect((buffer, layout): &Readback) -> Option<Rows> {
    let fp = layout.Footprint;
    let (bpp, rgb_mask) = match fp.Format.0 {
        28 | 87 => (4, 0x00ff_ffff),
        24 => (4, 0x3fff_ffff),
        10 => (8, 0x7fff_7fff_7fff),
        _ => return None,
    };
    let pitch = fp.RowPitch as usize;
    let width = fp.Width as usize * bpp;
    let offset = layout.Offset as usize;
    let end = offset + (fp.Height as usize - 1) * pitch + width;
    let mut address = std::ptr::null_mut();
    let range = D3D12_RANGE { Begin: offset, End: end };
    // SAFETY: the presented colour's copy has completed. Map covers the
    // pixel bytes through the last row, excluding its trailing padding.
    unsafe { buffer.Map(0, Some(&range), Some(&mut address)).ok()? };
    let bytes = unsafe { std::slice::from_raw_parts(address.cast::<u8>(), end) };
    let black = |y: u32| {
        let start = offset + y as usize * pitch;
        bytes[start..start + width].chunks_exact(bpp).all(|p| {
            let mut pixel = [0; 8];
            pixel[..bpp].copy_from_slice(p);
            u64::from_le_bytes(pixel) & rgb_mask == 0
        })
    };
    let rows = edges(fp.Height, black);
    unsafe { buffer.Unmap(0, Some(&D3D12_RANGE { Begin: 0, End: 0 })) };
    rows
}

fn edges(height: u32, black: impl Fn(u32) -> bool) -> Option<Rows> {
    // Cinematic bars are paired, centred and much shorter than the image.
    // Reject solid black fades and incidental black rows.
    let max = height / 4;
    let top = (0..=max).find(|&y| !black(y))?;
    let bottom = (0..=max).find(|&y| !black(height - 1 - y))?;
    let min = (height / 100).max(2);
    (top >= min && bottom >= min && top.abs_diff(bottom) <= min)
        .then_some(Rows { top, bottom, height })
}

#[cfg(test)]
#[test]
fn detects_only_paired_bars() {
    let height = 100;
    assert!(edges(height, |y| !(12..88).contains(&y)).is_some());
    assert!(edges(height, |_| true).is_none());
    assert!(edges(height, |y| y > 87).is_none());
}
