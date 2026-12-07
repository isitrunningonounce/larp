//! GIMZZY: the supported V4 defaults can be enabled together.

const DEFAULTS: &[(&str, &str)] = &[
    ("LARP_CARD_WAIT", "1"),
    ("LARP_FEED_MERGE", "1"),
    ("LARP_FEED_ON_STALL", "1"),
    ("LARP_HOOK_CATCH", "1"),
    ("LARP_INTERP_HIGH_HALF", "1"),
    ("LARP_MESH_EXACT", "1"),
    ("LARP_ONE_MAKER", "1"),
    ("LARP_RECSET_GUARD", "1"),
    ("LARP_WEATHER_FIX", "1"),
];

pub(super) fn apply() {
    if std::env::var_os("LARP_V4_SET").is_none_or(|value| value != "1") {
        return;
    }
    for &(name, value) in DEFAULTS {
        if std::env::var_os(name).is_none() {
            // SAFETY: called at process entry before the app starts any threads.
            unsafe { std::env::set_var(name, value) };
        }
    }
}
