//! `LARP_FEED_MERGE=report|verify|1|ab`:
//! one send of the fed heap's copies as copies that write no byte twice, in
//! one copy-queue list, instead of [`crate::host::copy_runs`]' runs (one list,
//! Close and `ExecuteCommandLists` each).
//!
//! What the card reads does not change. Today a send's copies run in the
//! order queued (runs in order on the copy queue; a copy wholly written by
//! later copies is left out), so each byte of the card buffer ends as the
//! last copy queued that writes it has it. The plan ([`plan`]) gives each
//! byte that same copy as its source, at the same place of the same upload
//! piece (a copy is only ever cut, source and destination by the same
//! amount, never widened), so the bytes written and their values are the
//! same; no two pieces share a byte, so their order in the list does not
//! matter. Pieces that touch in the card buffer AND whose sources touch in
//! the same upload buffer are one copy (no gap bytes: the upload memory
//! between pieces is other pieces' bytes or the 16-byte rounding, not the
//! heap's, so a gap is never copied).
//!
//! Modes (off unset): `report` plans every send beside today's path and
//! counts (nothing changes); `verify` sends the plan and checks every send
//! against an independent replay of the order queued; `1` sends the plan;
//! `ab` sends the plan on every other send and today's runs on the others
//! (one flight times both paths).

use std::collections::{BTreeMap, BinaryHeap};
use std::sync::OnceLock;

use windows::core::Interface;

use super::Queued;
use crate::host::{CopyClass, CopyRef};
use windows::Win32::Graphics::Direct3D12::ID3D12Resource;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Mode {
    Off,
    Report,
    Verify,
    Live,
    Ab,
}

/// `LARP_FEED_MERGE`.
pub(crate) fn mode() -> Mode {
    static MODE: OnceLock<Mode> = OnceLock::new();
    *MODE.get_or_init(|| {
        let v = std::env::var("LARP_FEED_MERGE").unwrap_or_default().trim().to_ascii_lowercase();
        let m = match v.as_str() {
            "" | "0" | "off" => Mode::Off,
            "report" => Mode::Report,
            "verify" => Mode::Verify,
            "1" | "on" => Mode::Live,
            "ab" => Mode::Ab,
            other => {
                tracing::warn!("LARP_FEED_MERGE: {other:?} is not report, verify, 1 or ab; off");
                Mode::Off
            }
        };
        if m != Mode::Off {
            tracing::info!(
                "LARP_FEED_MERGE={v}: the fed heap's copies of a send planned as copies that write no byte twice (each byte \
                 from the last copy queued that writes it, as today), joined where they touch in both the card buffer and \
                 the upload buffer, sent as one copy-queue list; {}",
                match m {
                    Mode::Report => "report: planned beside today's path, nothing changes",
                    Mode::Verify => "verify: the plan is sent and every send checked against a replay of the order queued",
                    Mode::Live => "live",
                    _ => "ab: the plan on every other send, today's runs on the others",
                }
            );
        }
        m
    })
}

/// A send's plan.
pub(super) struct Plan<'a> {
    /// Sorted by place in the card buffer, apart.
    pub(super) pieces: Vec<CopyRef<'a>>,
    /// Copies with a byte of their own (today's copies sent, `copy_runs`
    /// leaving out those wholly written by later ones), and their bytes.
    pub(super) kept: u64,
    pub(super) kept_bytes: u64,
}

/// Copies `queued`, in the order queued, as pieces apart: each byte of the
/// card buffer from the last copy queued that writes it. A sweep over the
/// copies by place with the copies over the place in a heap by their order
/// queued (the latest on top); a piece ends where its copy ends or the next
/// copy begins.
pub(super) fn plan<'a>(queued: &'a [Queued], buffer: &'a ID3D12Resource) -> Plan<'a> {
    let n = queued.len();
    let mut pieces: Vec<CopyRef<'_>> = Vec::with_capacity(n);
    let mut order: Vec<u32> = (0..n as u32).filter(|&i| queued[i as usize].len > 0).collect();
    order.sort_unstable_by_key(|&i| (queued[i as usize].at, i));
    let mut seen = vec![false; n];
    let (mut kept, mut kept_bytes) = (0u64, 0u64);
    // (order queued, end)
    let mut over: BinaryHeap<(u32, u64)> = BinaryHeap::new();
    let mut k = 0usize;
    let mut pos = 0u64;
    loop {
        if over.is_empty() {
            let Some(&i) = order.get(k) else { break };
            pos = queued[i as usize].at;
        }
        while let Some(&i) = order.get(k) {
            let q = &queued[i as usize];
            if q.at > pos {
                break;
            }
            over.push((i, q.at + q.len));
            k += 1;
        }
        while let Some(&(_, end)) = over.peek() {
            if end > pos {
                break;
            }
            over.pop();
        }
        let Some(&(i, end)) = over.peek() else { continue };
        let next = order.get(k).map_or(u64::MAX, |&j| queued[j as usize].at);
        let stop = end.min(next);
        let q = &queued[i as usize];
        if !seen[i as usize] {
            seen[i as usize] = true;
            kept += 1;
            kept_bytes += q.len;
        }
        let offset = q.offset + (pos - q.at);
        let len = stop - pos;
        match pieces.last_mut() {
            Some(last)
                if last.at + last.len == pos
                    && last.offset + last.len == offset
                    && last.from.as_raw() == q.buffer.as_raw() =>
            {
                last.len += len;
            }
            _ => pieces.push(CopyRef { class: CopyClass::Heap, to: buffer, from: &q.buffer, offset, at: pos, len }),
        }
        pos = stop;
    }
    Plan { pieces, kept, kept_bytes }
}

/// The check's counts of one send (must-be-zero ones first).
#[derive(Default)]
pub(super) struct Checked {
    /// Bytes the order queued writes that no piece writes.
    pub(super) not_covered: u64,
    /// Bytes a piece writes from another source than the last copy queued
    /// that writes them (a later copy not winning).
    pub(super) not_last: u64,
    /// Pieces that share a byte with the one before or are out of place
    /// order (the list's order would matter).
    pub(super) overlapping: u64,
    /// Bytes pieces write that no copy queued writes (gap bytes).
    pub(super) extra: u64,
    /// Copies and bytes checked.
    pub(super) copies: u64,
    pub(super) bytes: u64,
}

/// `[from, to)` without the ranges of `spans` (start -> end, apart).
fn holes(spans: &BTreeMap<u64, u64>, from: u64, to: u64, out: &mut Vec<(u64, u64)>) {
    out.clear();
    let mut at = from;
    if let Some((_, &e)) = spans.range(..=from).next_back() {
        at = at.max(e);
    }
    for (&s, &e) in spans.range(from..to) {
        if at >= to {
            break;
        }
        if s > at {
            out.push((at, s));
        }
        at = at.max(e);
    }
    if at < to {
        out.push((at, to));
    }
}

fn add_span(spans: &mut BTreeMap<u64, u64>, mut from: u64, mut to: u64) {
    if let Some((&a, &b)) = spans.range(..=from).next_back()
        && b >= from
    {
        from = a;
        to = to.max(b);
    }
    let inside: Vec<u64> = spans.range(from..=to).map(|(&a, _)| a).collect();
    for a in inside {
        if let Some(b) = spans.remove(&a) {
            to = to.max(b);
        }
    }
    spans.insert(from, to);
}

/// `verify`: the plan against a replay of `queued` in the order queued,
/// worked out apart from [`plan`] (latest first, each copy's bytes not yet
/// written by a later one): each such byte must be written by exactly one
/// piece, from the same upload buffer at the same offset; pieces must be
/// apart; no piece may write a byte no copy writes.
pub(super) fn check(queued: &[Queued], plan: &Plan<'_>) -> Checked {
    let mut c = Checked::default();
    let pieces = &plan.pieces;
    for w in pieces.windows(2) {
        if w[0].at + w[0].len > w[1].at {
            c.overlapping += 1;
        }
    }
    let mut later: BTreeMap<u64, u64> = BTreeMap::new();
    let mut parts: Vec<(u64, u64)> = Vec::new();
    let mut matched = 0u64;
    for q in queued.iter().rev() {
        if q.len == 0 {
            continue;
        }
        c.copies += 1;
        let (a, b) = (q.at, q.at + q.len);
        holes(&later, a, b, &mut parts);
        for &(x, y) in &parts {
            c.bytes += y - x;
            let mut inside = 0u64;
            let mut j = pieces.partition_point(|p| p.at + p.len <= x);
            while let Some(p) = pieces.get(j) {
                if p.at >= y {
                    break;
                }
                let ov = (p.at + p.len).min(y) - p.at.max(x);
                inside += ov;
                if p.from.as_raw() == q.buffer.as_raw() && p.offset.wrapping_sub(p.at) == q.offset.wrapping_sub(q.at) {
                    matched += ov;
                } else {
                    c.not_last += ov;
                }
                j += 1;
            }
            c.not_covered += (y - x).saturating_sub(inside);
        }
        add_span(&mut later, a, b);
    }
    let planned: u64 = pieces.iter().map(|p| p.len).sum();
    c.extra = planned.saturating_sub(matched + c.not_last);
    c
}
