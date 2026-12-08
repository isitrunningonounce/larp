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

/// Read once from Streamline's startup, before any presents or key polls.
pub(super) fn init() {
    let startup = std::env::var("LARP_FG_BARS").ok();
    select(initial_selection(startup.as_deref()));
}

fn initial_selection(value: Option<&str>) -> u8 {
    match value.map(str::trim) {
        None | Some("all") => ALL,
        Some("off") => 0,
        Some("1") => RESET,
        Some("2") => MASK,
        Some("3") => EXTENT,
        Some("4") => RESTORE,
        _ => 0,
    }
}

#[cfg(test)]
#[test]
fn startup_selection_defaults_to_all_and_accepts_each_candidate() {
    assert_eq!(initial_selection(None), ALL);
    assert_eq!(initial_selection(Some("off")), 0);
    assert_eq!(initial_selection(Some("invalid")), 0);
    assert_eq!(initial_selection(Some("all")), ALL);
    assert_eq!(initial_selection(Some("1")), RESET);
    assert_eq!(initial_selection(Some("2")), MASK);
    assert_eq!(initial_selection(Some("3")), EXTENT);
    assert_eq!(initial_selection(Some("4")), RESTORE);
}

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

impl Rows {
    /// Round toward the outside of the frame so masking stays within the bars.
    pub(super) fn at(self, height: u32) -> [u32; 2] {
        [self.top, self.bottom].map(|n| (u64::from(n) * u64::from(height) / u64::from(self.height)) as u32)
    }
}

/// Mask the copied inputs for this present. Title resources are untouched.
pub(super) fn mask(
    f: &crate::dlssfg::ForStreamline,
    rows: Rows,
    hudless: Option<&ID3D12Resource>,
) -> bool {
    use crate::host::transition;
    let Some(host) = crate::host::host() else { return false };
    let Ok(run) = host.new_list() else { return false };
    let input = D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE;
    let depth_desc = unsafe { f.depth.GetDesc() };
    let far = if f.depth_inverted { 0.0f32 } else { 1.0 };
    let vector_rows = rows.at(f.vectors_size[1]);
    let Some(vectors) = Upload::for_texture(&host.device, &f.vectors, f.vectors_size, vector_rows, &[]) else {
        return false;
    };
    let depth_rows = rows.at(f.render[1]);
    let depth = if depth_desc.Flags.contains(D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL) {
        let format = match depth_desc.Format.0 {
            19 | 20 => 20, // R32G8X24 / D32_FLOAT_S8X24
            39 | 40 => 40, // R32 / D32_FLOAT
            44 | 45 => 45, // R24G8 / D24_UNORM_S8
            53 | 55 => 55, // R16 / D16_UNORM
            _ => return false,
        };
        let desc = D3D12_DESCRIPTOR_HEAP_DESC {
            Type: D3D12_DESCRIPTOR_HEAP_TYPE_DSV,
            NumDescriptors: 1,
            ..Default::default()
        };
        let Ok(heap) = (unsafe { host.device.CreateDescriptorHeap::<ID3D12DescriptorHeap>(&desc) }) else {
            return false;
        };
        let handle = unsafe { heap.GetCPUDescriptorHandleForHeapStart() };
        let view = D3D12_DEPTH_STENCIL_VIEW_DESC {
            Format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT(format),
            ViewDimension: D3D12_DSV_DIMENSION_TEXTURE2D,
            ..Default::default()
        };
        unsafe { host.device.CreateDepthStencilView(&f.depth, Some(&view), handle) };
        let [w, h] = f.render.map(|n| n as i32);
        let [top, bottom] = depth_rows.map(|n| n as i32);
        let rects = [
            windows::Win32::Foundation::RECT { left: 0, top: 0, right: w, bottom: top },
            windows::Win32::Foundation::RECT { left: 0, top: h - bottom, right: w, bottom: h },
        ];
        Some((heap, handle, rects))
    } else {
        None
    };
    let depth_upload = if depth.is_none() {
        let pixel = match depth_desc.Format.0 {
            39 | 41 => far.to_le_bytes().to_vec(),
            53 | 56 => (if far == 0.0 { 0u16 } else { u16::MAX }).to_le_bytes().to_vec(),
            54 => (if far == 0.0 { 0u16 } else { 0x3c00 }).to_le_bytes().to_vec(),
            _ => return false,
        };
        let Some(upload) = Upload::for_texture(&host.device, &f.depth, f.render, depth_rows, &pixel) else {
            return false;
        };
        Some(upload)
    } else {
        None
    };
    let hud_upload = if let Some(hud) = hudless {
        let desc = unsafe { hud.GetDesc() };
        let Ok(width) = u32::try_from(desc.Width) else { return false };
        let size = [width, desc.Height];
        let pixel: &[u8] = match desc.Format.0 {
            28 | 87 => &[0, 0, 0, 255],
            24 => &[0, 0, 0, 192],
            10 => &[0, 0, 0, 0, 0, 0, 0, 60],
            _ => return false,
        };
        let Some(upload) = Upload::for_texture(&host.device, hud, size, rows.at(desc.Height), pixel) else {
            return false;
        };
        Some((hud, upload))
    } else {
        None
    };
    // SAFETY: these are layer-owned 2D copies. Their producing lists precede
    // this list on the graphics queue. The list returns each to its tag state.
    unsafe {
        if let Some((_, handle, rects)) = depth.as_ref() {
            run.list.ResourceBarrier(&[transition(&f.depth, input, D3D12_RESOURCE_STATE_DEPTH_WRITE)]);
            run.list.ClearDepthStencilView(*handle, D3D12_CLEAR_FLAG_DEPTH, far, 0, Some(rects));
            run.list.ResourceBarrier(&[transition(&f.depth, D3D12_RESOURCE_STATE_DEPTH_WRITE, input)]);
        }
        if let Some(upload) = depth_upload.as_ref() {
            upload.copy(&run.list, &f.depth, input);
        }
        vectors.copy(&run.list, &f.vectors, input);
        if let Some((hud, upload)) = hud_upload.as_ref() {
            upload.copy(&run.list, hud, D3D12_RESOURCE_STATE_COPY_DEST);
        }
    }
    run.close();
    host.execute(&[&run]);
    true
}

struct Upload {
    buffer: ID3D12Resource,
    layout: D3D12_PLACED_SUBRESOURCE_FOOTPRINT,
    size: [u32; 2],
    rows: [u32; 2],
}

impl Upload {
    fn for_texture(
        device: &ID3D12Device,
        texture: &ID3D12Resource,
        size: [u32; 2],
        rows: [u32; 2],
        pixel: &[u8],
    ) -> Option<Self> {
        if rows.contains(&0) {
            return None;
        }
        let mut desc = unsafe { texture.GetDesc() };
        if desc.Dimension != D3D12_RESOURCE_DIMENSION_TEXTURE2D
            || desc.DepthOrArraySize != 1
            || desc.MipLevels != 1
            || desc.SampleDesc.Count != 1
            || u64::from(size[0]) > desc.Width
            || size[1] > desc.Height
        {
            return None;
        }
        desc.Width = u64::from(size[0]);
        // Use the full subresource layout so partially copied rows have
        // exactly the pitch of the texture format, including any alignment.
        let mut layout = D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default();
        let mut row_count = 0;
        let mut row_bytes = 0;
        unsafe {
            device.GetCopyableFootprints(
                &desc, 0, 1, 0, Some(&mut layout), Some(&mut row_count), Some(&mut row_bytes), None,
            );
        }
        if row_count != desc.Height || row_bytes == 0 { return None }
        if !pixel.is_empty() && row_bytes != u64::from(size[0]) * pixel.len() as u64 {
            return None;
        }
        layout.Footprint.Height = rows[0].max(rows[1]);
        let total = u64::from(layout.Footprint.RowPitch) * u64::from(layout.Footprint.Height);
        let heap = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_UPLOAD, ..Default::default() };
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: total,
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            ..Default::default()
        };
        let mut buffer: Option<ID3D12Resource> = None;
        // SAFETY: a CPU-writable upload buffer; the footprint fits the allocation.
        unsafe {
            device.CreateCommittedResource(
                &heap, D3D12_HEAP_FLAG_NONE, &desc, D3D12_RESOURCE_STATE_GENERIC_READ, None, &mut buffer,
            ).ok()?;
            let buffer = buffer?;
            let mut addr = std::ptr::null_mut();
            buffer.Map(0, Some(&D3D12_RANGE { Begin: 0, End: 0 }), Some(&mut addr)).ok()?;
            let bytes = std::slice::from_raw_parts_mut(addr.cast::<u8>(), total as usize);
            if pixel.is_empty() {
                bytes.fill(0);
            } else {
                for row in bytes.chunks_exact_mut(layout.Footprint.RowPitch as usize) {
                    for texel in row[..row_bytes as usize].chunks_exact_mut(pixel.len()) {
                        texel.copy_from_slice(pixel);
                    }
                }
            }
            buffer.Unmap(0, None);
            Some(Self { buffer, layout, size, rows })
        }
    }

    unsafe fn copy(&self, list: &ID3D12GraphicsCommandList, dest: &ID3D12Resource, state: D3D12_RESOURCE_STATES) {
        use crate::host::transition;
        let source = D3D12_TEXTURE_COPY_LOCATION {
            pResource: unsafe { std::mem::transmute_copy(&self.buffer) },
            Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { PlacedFootprint: self.layout },
        };
        let target = D3D12_TEXTURE_COPY_LOCATION {
            pResource: unsafe { std::mem::transmute_copy(dest) },
            Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
        };
        unsafe {
            if state != D3D12_RESOURCE_STATE_COPY_DEST {
                list.ResourceBarrier(&[transition(dest, state, D3D12_RESOURCE_STATE_COPY_DEST)]);
            }
            let [w, h] = self.size;
            for (y, count) in [(0, self.rows[0]), (h - self.rows[1], self.rows[1])] {
                let box_ = D3D12_BOX { left: 0, top: 0, front: 0, right: w, bottom: count, back: 1 };
                list.CopyTextureRegion(&target, 0, y, 0, &source, Some(&box_));
            }
            if state != D3D12_RESOURCE_STATE_COPY_DEST {
                list.ResourceBarrier(&[transition(dest, D3D12_RESOURCE_STATE_COPY_DEST, state)]);
            }
        }
    }
}

pub(super) fn tag_extent(rows: Option<Rows>, size: [u32; 2]) -> super::abi::Extent {
    let Some(rows) = rows else { return super::abi::Extent::sized(size) };
    let [width, height] = size;
    let [top, bottom] = rows.at(height);
    super::abi::Extent { top, left: 0, width, height: height - top - bottom }
}

#[cfg(test)]
#[test]
fn extent_scales_at_each_input_resolution() {
    let rows = Some(Rows { top: 120, bottom: 120, height: 1080 });
    let extent = tag_extent(rows, [1280, 720]);
    assert_eq!((extent.top, extent.left, extent.width, extent.height), (80, 0, 1280, 560));
}
