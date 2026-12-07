//! ZiZc3's VI-Patch vignette option, as ported by Darner (GPL-3.0).
//! The expected image bytes must match before either branch is changed.

/// `cmp byte [rip+...], 1 ; jne +27h`: `SPOTMETER_aiming`'s block.
const AIM: (usize, &[u8]) = (0x49_6aaf, &[0x80, 0x3d, 0xf6, 0x0f, 0x70, 0x07, 0x01, 0x75, 0x27]);
/// `test al, 40h ; sete cl ; or cl, bl ; test cl, 1 ; jne +43h`: `SPOTMETER_fast`'s block.
const FAST: (usize, &[u8]) = (0x49_6b47, &[0xa8, 0x40, 0x0f, 0x94, 0xc1, 0x08, 0xd9, 0xf6, 0xc1, 0x01, 0x75, 0x43]);

fn asked(name: &str) -> bool {
    std::env::var_os(name).is_some_and(|v| v == "1")
}

/// The image's bytes at `at`, if they are `bytes`.
fn matches(base: usize, size: usize, at: usize, bytes: &[u8]) -> bool {
    if at.checked_add(bytes.len()).is_none_or(|end| end > size) {
        return false;
    }
    // SAFETY: inside the mapped image (checked against its size).
    unsafe { std::slice::from_raw_parts((base + at) as *const u8, bytes.len()) == bytes }
}

/// Apply the requested effects before any title thread runs.
pub fn install(base: usize, size: usize) {
    if asked("LARP_NO_AIM_VIGNETTE") {
        println!("title patch    {}", aim_vignette(base, size));
    }
}

fn aim_vignette(base: usize, size: usize) -> String {
    if !matches(base, size, AIM.0, AIM.1) || !matches(base, size, FAST.0, FAST.1) {
        return "LARP_NO_AIM_VIGNETTE left out: the title's bytes are not the ones expected (another build?)".into();
    }
    for (at, bytes) in [AIM, FAST] {
        let jne = base + at + bytes.len() - 2;
        // SAFETY: a `jne rel8` of this image, compared above; `jmp rel8` may stand there; no
        // title code runs yet.
        if let Err(e) = unsafe { larp_loader::patch(jne, &[0x75], &[0xeb]) } {
            return format!("LARP_NO_AIM_VIGNETTE: title+{:#x} not patched: {e}", jne - base);
        }
    }
    "no vignette when aiming or moving fast (LARP_NO_AIM_VIGNETTE=1)".into()
}
