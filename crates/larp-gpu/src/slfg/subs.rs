//! Live experiments for subtitle separation in Streamline.

use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering::Relaxed};

pub(super) const EARLY: u8 = 1;
pub(super) const UI: u8 = 2;
pub(super) const REAL_ROWS: u8 = 4;
const ALL: u8 = EARLY | UI | REAL_ROWS;
static ACTIVE: AtomicU8 = AtomicU8::new(0);
static HELD: AtomicU8 = AtomicU8::new(0);
static USED: AtomicBool = AtomicBool::new(false);
static TOUCHED: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

pub(super) fn init() {
    let value = std::env::var("LARP_FG_SUBS").ok();
    select(startup(value.as_deref()));
}

fn startup(value: Option<&str>) -> u8 {
    match value.map(str::trim) {
        Some("all") => ALL,
        None | Some("1") => EARLY,
        Some("2") => UI,
        Some("3") => REAL_ROWS,
        _ => 0,
    }
}

pub(super) fn active() -> u8 {
    ACTIVE.load(Relaxed)
}

pub(super) fn touched(candidate: u8) {
    TOUCHED[candidate.trailing_zeros() as usize].fetch_add(1, Relaxed);
}

pub(super) fn summary() -> Option<(&'static str, [u64; 3])> {
    USED.load(Relaxed).then(|| (name(active()), TOUCHED.each_ref().map(|n| n.load(Relaxed))))
}

fn name(active: u8) -> &'static str {
    match active {
        EARLY => "1 Early HUD-less",
        UI => "2 UI colour",
        REAL_ROWS => "3 Real rows",
        ALL => "1+2+3",
        _ => "Off",
    }
}

fn select(active: u8) {
    ACTIVE.store(active, Relaxed);
    USED.fetch_or(active != 0, Relaxed);
    tracing::info!(active = name(active), "Streamline subtitle candidates");
}

/// Poll only while the title owns the foreground window. The transition
/// bit catches short taps that finish between two polls.
pub(super) fn poll_keys() {
    use windows::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;
    // SAFETY: queries of virtual key state. F3 / comma and F4 / period.
    let values = [0x72, 0xbc, 0x73, 0xbe].map(|key| unsafe { GetAsyncKeyState(key) } as u16);
    let mut held = 0;
    let mut tapped = 0;
    for (i, state) in values.into_iter().enumerate() {
        held |= (u8::from(state & 0x8000 != 0)) << i;
        tapped |= (u8::from(state & 1 != 0)) << i;
    }
    let previous = HELD.swap(held, Relaxed);
    let pressed = (held | tapped) & !previous;
    if pressed & 0b0011 != 0 {
        select(if active() == ALL { 0 } else { ALL });
    }
    if pressed & 0b1100 != 0 {
        select(match active() {
            0 | ALL => EARLY,
            EARLY => UI,
            UI => REAL_ROWS,
            _ => 0,
        });
    }
}

/// Make a premultiplied UI plane in Streamline's colour space. The title
/// has no separately identified subtitle layer. Treat pixels changed by
/// the late composite as opaque real-frame pixels in the subtitle band.
pub(super) fn ui_plane(
    shown: &crate::resource::HostTexture,
    early: &windows::Win32::Graphics::Direct3D12::ID3D12Resource,
    colour: super::abi::Extent,
    size: [u32; 2],
    slot: &mut Option<windows::Win32::Graphics::Direct3D12::ID3D12Resource>,
) -> Option<windows::Win32::Graphics::Direct3D12::ID3D12Resource> {
    use windows::Win32::Graphics::Direct3D12::*;
    use windows::Win32::Graphics::Dxgi::Common::*;
    let host = crate::host::host()?;
    // SAFETY: both resources are live layer inputs.
    let desc = unsafe { shown.texture.GetDesc() };
    let bare = unsafe { early.GetDesc() };
    if (desc.Width, desc.Height) != (u64::from(size[0]), size[1])
        || (bare.Width, bare.Height) != (desc.Width, desc.Height)
        || desc.Flags.contains(D3D12_RESOURCE_FLAG_DENY_SHADER_RESOURCE)
        || desc.SampleDesc.Count != 1
        || desc.DepthOrArraySize != 1
        || desc.MipLevels != 1
    {
        return None;
    }
    let format = crate::host::swap_format(desc.Format)?;
    if bare.Format != format {
        return None;
    }
    let output_format = if format == DXGI_FORMAT_R16G16B16A16_FLOAT {
        format
    } else {
        DXGI_FORMAT_R8G8B8A8_UNORM
    };
    let shader_read = D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE;
    if slot.as_ref().is_none_or(|output| {
        let made = unsafe { output.GetDesc() };
        (made.Width, made.Height, made.Format) != (desc.Width, desc.Height, output_format)
    }) {
        let output = D3D12_RESOURCE_DESC {
            Format: output_format,
            Flags: D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
            Alignment: 0,
            ..desc
        };
        *slot = Some(crate::dlssfg::texture(&output, shader_read)?);
    }
    let output = slot.as_ref()?;
    let run = host.new_list().ok()?;
    let (to, back) = crate::barriers::bracket(shown, crate::barriers::ACCESS_SHADER_RESOURCE);
    use crate::host::transition;
    crate::barriers::record_textures(&run.list, &to);
    // SAFETY: the source pair is in shader-read state for this dispatch;
    // our output is transitioned to UAV and then back for Streamline.
    unsafe {
        run.list.ResourceBarrier(&[
            transition(early, D3D12_RESOURCE_STATE_COPY_DEST, shader_read),
            transition(output, shader_read, D3D12_RESOURCE_STATE_UNORDERED_ACCESS),
        ]);
    }
    let result = crate::mvfg::ui_plane(&run.list, &shown.texture, early, output, size, format, subtitle_band(colour));
    unsafe {
        run.list.ResourceBarrier(&[
            transition(output, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, shader_read),
            transition(early, shader_read, D3D12_RESOURCE_STATE_COPY_DEST),
        ]);
    }
    crate::barriers::record_textures(&run.list, &back);
    run.close();
    if let Err(why) = result {
        static SAID: std::sync::Once = std::sync::Once::new();
        SAID.call_once(|| tracing::warn!(%why, "Streamline subtitle UI plane unavailable"));
        return None;
    }
    host.execute(&[&run]);
    Some(output.clone())
}

fn subtitle_band(colour: super::abi::Extent) -> [u32; 2] {
    let bottom = colour.top + colour.height;
    [bottom - colour.height / 5, bottom]
}

#[cfg(test)]
#[test]
fn subtitle_band_excludes_the_letterbox_rows() {
    assert_eq!(subtitle_band(super::abi::Extent { top: 100, left: 0, width: 1920, height: 880 }), [804, 980]);
}

/// Keep the real frame's lower fifth of the active image above the bar.
/// This is a fixed band workaround, not a subtitle draw boundary.
pub(super) fn real_rows(rows: super::bars::Rows) -> super::bars::Rows {
    let band = subtitle_band(super::bars::tag_extent(Some(rows), [1, rows.height]));
    super::bars::Rows { bottom: rows.height - band[0], ..rows }
}

#[cfg(test)]
#[test]
fn subtitles_default_to_early_hudless_and_offer_three_start_values() {
    assert_eq!(startup(None), EARLY);
    assert_eq!(startup(Some("off")), 0);
    assert_eq!(startup(Some("all")), ALL);
    assert_eq!(startup(Some("1")), EARLY);
    assert_eq!(startup(Some("2")), UI);
    assert_eq!(startup(Some("3")), REAL_ROWS);
}
