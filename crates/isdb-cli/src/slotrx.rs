//! ISDB-S3 reception from the receive chain's `Slots` words
//! (`isdb_frontend::slots`, docs/plans/isdbs3-fpga-rx.md "Boundary"): the
//! slot blocks to the per-stream TLV assemblers and outputs of
//! [`crate::rxs3`], the tmcc blocks for the slots' stream ids, the status
//! blocks and the reader's losses to the summary ([`ChainStats`]), and
//! (`Slots` format 2) each decoded frame's sums block to the chain's slow
//! loop, which solves the equaliser's taps from them instead of reading
//! the chain's sum registers (`isdb_radio::chain`, "Sums from the
//! stream"). Format 1 (the images of builds 1–9) and format 2 streams
//! read alike.
//!
//! Three callers share [`Consumer`]:
//!
//! * `isdb rx --slots FILE` ([`run_file`]): a recorded `Slots` words file
//!   (`--slots-out`, or `isdbs3-phy` `examples/chaincheck`'s `SLOTS_OUT`);
//! * `isdb rx --symbols FILE --chain fixed` ([`run_model`]): the chain's
//!   CPU model (`isdbs3_phy::chain`) over a `Symbols` recording, its
//!   frames written as `Slots` words and read back, as the FPGA would send
//!   them: the bench version of bit-exactness (slow: about 5 s per
//!   second of signal on one thread for the model, plus the LDPC);
//! * `isdb rx --radio … --system isdbs3` on a radio whose FPGA has the
//!   chain ([`run_radio`]): `isdb_radio::Backend::capture_slots`.
//!
//! **Stream ids.** A frame's slots are decoded with the layout of the
//! TMCC decoded `lag` frames earlier (its tmcc block's `applies_from`),
//! so a slot's relative stream and stream id come from the latest tmcc
//! block whose `applies_from` is at or before the slot's frame; a stream
//! joined after that block uses the frame's own TMCC (the host receiver
//! uses each frame's own, the same on a constant allocation).
//!
//! **Block order.** The model sends a frame's slot blocks, then its tmcc
//! and status blocks. The FPGA's decoder returns its results in commit
//! order, and a frame's TMCC codeword is committed a few slots into the
//! next frame, so there frame N's trailing dummy slot blocks, its tmcc and
//! its status block come after frame N + 1's first slot blocks (the HDL's
//! bound: within one frame, `fpga/isdb_fpga/chain/finish.py`). Every block
//! carries its frame counter: the slot blocks wait per frame, and a frame
//! is released (to the assemblers, in frame order) when its own tmcc or
//! status block arrives: either order decodes the same. Slot blocks of a
//! frame that gets neither (the FPGA sends a frame's slots as they are
//! decoded; a frame it drops later, at a loss or a lost sync, never gets
//! its tmcc and status, and the model sends nothing of it) are discarded
//! when a later frame's tmcc or status arrives, a slot block two frames on
//! (a window of one frame), a loss or the end (`orphan_slots`).
//!
//! **Discontinuities.** The assemblers are closed (the TLV streams are
//! discontinuous there, counted) at a loss in the words, and wherever the
//! decoded frames are not consecutive: the chain's undecoded frames after
//! each (re)start (`lag` frames), or a gap in its frame counter.

use crate::rxs3::{Outputs, Stats, close, count_slot, push_slot};
use anyhow::{Context, Result};
use isdb_frontend::control::chain::{carrier_hz, mer_db};
use isdb_frontend::slots::{Block, Event, Reader, SlotBlock, Status};
use isdb_radio::chain::{ChainHealth, FrameHealth};
use isdb_tlv::Assembler;
use isdbs3_core::TmccInfo;
use isdbs3_core::params::{FRAME_SYMBOLS, SYMBOL_RATE};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::io::Write;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tracing::{info, warn};

/// Seconds of one frame.
pub const FRAME_SECONDS: f64 = FRAME_SYMBOLS as f64 / SYMBOL_RATE;

/// Who decoded the slots ([`Stats::decoded_by`]).
pub const BY_FPGA: &str = "FPGA receive chain (Slots)";
/// See [`BY_FPGA`].
pub const BY_FILE: &str = "recorded Slots words";
/// See [`BY_FPGA`].
pub const BY_MODEL: &str = "CPU model of the FPGA chain (isdbs3_phy::chain)";

/// What the `Slots` words and the chain's status blocks said over a run.
#[derive(Debug, Clone, Default)]
pub struct ChainStats {
    /// Words parsed.
    pub words: u64,
    /// Blocks by type.
    pub slot_blocks: u64,
    /// See `slot_blocks`.
    pub tmcc_blocks: u64,
    /// See `slot_blocks`.
    pub status_blocks: u64,
    /// See `slot_blocks` (`Slots` format 2: a decoded frame's training
    /// sums).
    pub sums_blocks: u64,
    /// Intact blocks of a type their header's format version does not
    /// define (a writer newer than this host): skipped, not a loss.
    pub unknown_blocks: u64,
    /// Dummy slots (no data).
    pub dummy_slots: u64,
    /// Losses in the words (each a discontinuity), blocks missing by the
    /// sequence numbers, words skipped, words of a truncated last block.
    pub losses: u64,
    /// See `losses`.
    pub blocks_lost: u64,
    /// See `losses`.
    pub words_skipped: u64,
    /// See `losses`.
    pub truncated_words: u64,
    /// Frames whose status came without slots (the chain had no layout:
    /// the first `lag` frames after each (re)start).
    pub frames_undecoded: u64,
    /// Frames missing from the frame counter (the chain's own gaps).
    pub frames_missing: u64,
    /// Times the decoded frames were not consecutive and the assemblers
    /// were closed (besides the losses).
    pub discontinuities: u64,
    /// Slots of a frame for which no TMCC was known (not assembled).
    pub unmapped_slots: u64,
    /// Slot blocks of frames that never got their own tmcc or status block
    /// (the FPGA sends a frame's slots as they are decoded, so a frame it
    /// drops later, at a loss or a lost sync, leaves those: discarded, as
    /// the model sends nothing of a dropped frame; or blocks lost).
    pub orphan_slots: u64,
    /// TMCC blocks whose BCH failed.
    pub tmcc_failed: u64,
    /// Slots the LDPC decoder dropped: 0 iterations, not converged (no
    /// free decoder bank, issue #28); counted in the LDPC failures too.
    pub dropped_slots: u64,
    /// Frames with the slot sync locked at their end.
    pub locked_frames: u64,
    /// The carrier register's extremes over the run (2⁻³² turn / symbol).
    pub carrier_range: Option<(i32, i32)>,
    /// The first and last frame counters.
    pub first_frame: Option<u32>,
    /// See `first_frame`.
    pub last_frame: Option<u32>,
    /// The last status block.
    pub last_status: Option<Box<Status>>,
    /// The CPU model's restarts (input losses and lost syncs) and frames
    /// cut short by them (not in a `Slots` stream: they show there as
    /// undecoded frames and gaps).
    pub restarts: Option<u64>,
    /// See `restarts`.
    pub frames_dropped: Option<u64>,
    /// The taps the radio's chain started on, and where they came from
    /// ([`StartTaps::json`]).
    pub start_taps: Option<Value>,
    /// The radio's capture: the chain's open, slow loop and counters.
    pub radio: Option<Value>,
    /// The error the radio's capture ended on (`isdb rx` exits non-zero
    /// after the summary).
    pub capture_error: Option<String>,
}

impl ChainStats {
    /// The carrier register in Hz now and over the run.
    fn carrier(&self) -> Option<(f64, f64, f64)> {
        let s = self.last_status.as_ref()?;
        let (a, b) = self.carrier_range?;
        Some((
            carrier_hz(s.carrier, SYMBOL_RATE),
            carrier_hz(a, SYMBOL_RATE),
            carrier_hz(b, SYMBOL_RATE),
        ))
    }

    /// The `chain` object of `isdb rx --json`.
    pub fn json(&self) -> Value {
        let st = self.last_status.as_ref();
        json!({
            "words": self.words,
            "blocks": {"slot": self.slot_blocks, "tmcc": self.tmcc_blocks, "status": self.status_blocks,
                "sums": self.sums_blocks, "unknown": self.unknown_blocks},
            "dummy_slots": self.dummy_slots,
            "losses": self.losses,
            "blocks_lost": self.blocks_lost,
            "words_skipped": self.words_skipped,
            "truncated_words": self.truncated_words,
            "frames_undecoded": self.frames_undecoded,
            "frames_missing": self.frames_missing,
            "discontinuities": self.discontinuities,
            "unmapped_slots": self.unmapped_slots,
            "orphan_slots": self.orphan_slots,
            "tmcc_failed": self.tmcc_failed,
            "dropped_slots": self.dropped_slots,
            "locked_frames": self.locked_frames,
            "first_frame": self.first_frame,
            "last_frame": self.last_frame,
            "restarts": self.restarts,
            "frames_dropped": self.frames_dropped,
            "carrier_hz": self.carrier().map(|c| c.0),
            "carrier_range_hz": self.carrier().map(|c| [c.1, c.2]),
            "status": st.map(|s| status_json(s)),
            "start_taps": self.start_taps,
            "radio": self.radio,
            "capture_error": self.capture_error,
        })
    }

    /// The summary lines (after `rxs3::report`'s).
    pub fn report(&self) {
        info!(
            target: "isdb::rx",
            words = self.words,
            slot_blocks = self.slot_blocks,
            tmcc_blocks = self.tmcc_blocks,
            status_blocks = self.status_blocks,
            losses = self.losses,
            blocks_lost = self.blocks_lost,
            words_skipped = self.words_skipped,
            "slots: {} words in {} slot, {} tmcc and {} status blocks; {} loss(es) ({} blocks missing, {} words skipped){}",
            self.words,
            self.slot_blocks,
            self.tmcc_blocks,
            self.status_blocks,
            self.losses,
            self.blocks_lost,
            self.words_skipped,
            if self.truncated_words > 0 {
                format!("; {} words of a truncated last block", self.truncated_words)
            } else {
                String::new()
            }
        );
        info!(
            target: "isdb::rx",
            frames_undecoded = self.frames_undecoded,
            frames_missing = self.frames_missing,
            discontinuities = self.discontinuities,
            unmapped_slots = self.unmapped_slots,
            "chain: {} frame(s) without a layout (the first after each (re)start), {} missing from the frame counter; {} discontinuit(ies) in the TLV streams besides the losses{}{}",
            self.frames_undecoded,
            self.frames_missing,
            self.discontinuities,
            if self.unmapped_slots > 0 {
                format!("; {} slots without a known TMCC, not assembled", self.unmapped_slots)
            } else {
                String::new()
            },
            match (self.restarts, self.frames_dropped) {
                (Some(r), Some(d)) => format!("; the model restarted {r} time(s), {d} frame(s) cut short"),
                _ => String::new(),
            }
        );
        if self.dropped_slots > 0 {
            warn!(
                target: "isdb::rx",
                dropped_slots = self.dropped_slots,
                "chain: {} slot(s) dropped by the LDPC decoder (0 iterations, not converged: no free decoder bank, issue #28), counted among the LDPC failures; the image's decoder state, not the signal",
                self.dropped_slots
            );
        }
        if let Some(e) = &self.capture_error {
            warn!(target: "isdb::rx", "chain: the radio's capture ended on an error: {e}");
        }
        if let (Some(s), Some((now, lo, hi))) = (&self.last_status, self.carrier()) {
            info!(
                target: "isdb::rx",
                carrier_hz = now,
                carrier_min_hz = lo,
                carrier_max_hz = hi,
                n0 = s.n0,
                mer_db = mer_db(s.n0),
                taps_from = s.taps_from.map(i64::from),
                "chain status at frame {}: carrier register {:+.1} Hz ({:+.1} … {:+.1} Hz over the run; the chain tracks it), n0 {} (MER {:.2} dB), taps {} (centre {:?}), sync {} at offset {} (peak/mean {:.1}, {} stray, {} missed markers); counters: {} frames ({} undecoded), {} slots, LDPC failed {}, BCH failed {}, mean {:.3} iterations",
                s.frame,
                now,
                lo,
                hi,
                s.n0,
                mer_db(s.n0),
                s.taps_from
                    .map_or_else(|| "as started (identity or the host's)".into(), |f| format!("solved from frame {f}")),
                s.taps[5],
                if s.locked { "locked" } else { "searching" },
                s.offset,
                peak_to_mean(s),
                s.stray_markers,
                s.missed_markers,
                s.frames,
                s.frames_undecoded,
                s.slots,
                s.ldpc_failed,
                s.bch_failed,
                s.iterations as f64 / f64::from(s.slots.saturating_sub(s.ldpc_failed).max(1))
            );
        }
    }
}

/// The last status block in `--json`.
fn status_json(s: &Status) -> Value {
    let sync = json!({
        "locked": s.locked,
        "offset": s.offset,
        "ssync_parity": s.ssync_parity,
        "peak": s.peak,
        "peak_pos": s.peak_pos,
        "peak_to_mean": peak_to_mean(s),
        "stray_markers": s.stray_markers,
        "missed_markers": s.missed_markers,
    });
    let counters = json!({
        "frames": s.frames,
        "frames_undecoded": s.frames_undecoded,
        "tmcc_failed": s.tmcc_failed,
        "slots": s.slots,
        "ldpc_failed": s.ldpc_failed,
        "bch_failed": s.bch_failed,
        "iterations": s.iterations,
        "mean_iterations": s.iterations as f64 / f64::from(s.slots.saturating_sub(s.ldpc_failed).max(1)),
    });
    json!({
        "frame": s.frame,
        "carrier_register": s.carrier,
        "carrier_hz": carrier_hz(s.carrier, SYMBOL_RATE),
        "agc": s.agc,
        "n0_q20": s.n0,
        "mer_db": mer_db(s.n0),
        "llr_scale": s.llr_scale,
        "learned_from": s.learned_from,
        "taps": s.taps,
        "taps_from": s.taps_from,
        "sums_frame": s.sums_frame,
        "constellation_points": s.constellation.iter().map(Vec::len).collect::<Vec<_>>(),
        "sync": sync,
        "counters": counters,
    })
}

/// The sync statistic: the period's peak over its mean accumulator value.
fn peak_to_mean(s: &Status) -> f64 {
    f64::from(s.peak) * 9_296.0 / (s.sum.max(1) as f64)
}

/// The `Slots` words of a run through the TLV assemblers (module
/// documentation).
#[derive(Debug, Default)]
pub struct Consumer {
    asm: BTreeMap<u16, Assembler>,
    /// TMCCs by the first frame their layout applies to.
    in_force: BTreeMap<u32, TmccInfo>,
    /// The last frame's own TMCC.
    own: Option<(u32, TmccInfo)>,
    /// The slot blocks of the frames being received (at most two: the
    /// window of one frame, module documentation "Block order").
    pending: BTreeMap<u32, Vec<SlotBlock>>,
    last_decoded: Option<u32>,
    started: bool,
    /// Where each frame's status goes for the slow loop (`run_radio`).
    health: Option<Arc<ChainHealth>>,
    /// The last frame flushed and its (slots, LDPC failed, dropped).
    flushed: Option<(u32, [u32; 3])>,
}

impl Consumer {
    /// A consumer at the start of a stream that reports each frame to
    /// `health` (the chain's slow loop judges the taps it writes on them:
    /// `isdb_radio::chain`, "Revert").
    pub fn with_health(health: Arc<ChainHealth>) -> Self {
        Self {
            health: Some(health),
            ..Self::default()
        }
    }

    /// A consumer at the start of a stream.
    pub fn new() -> Self {
        Self::default()
    }

    fn chain(stats: &mut Stats) -> &mut ChainStats {
        stats.chain.get_or_insert_with(ChainStats::default)
    }

    /// One reader event.
    ///
    /// # Errors
    ///
    /// Writing an output.
    pub fn event(&mut self, e: Event, out: &mut Outputs, stats: &mut Stats) -> Result<()> {
        match e {
            Event::Block { block, .. } => {
                self.started = true;
                self.block(block, out, stats)
            }
            Event::Loss { blocks, words } => {
                let c = Self::chain(stats);
                c.blocks_lost += blocks;
                c.words_skipped += words;
                if !self.started {
                    // joined mid-block: nothing lost from the output yet
                    return Ok(());
                }
                c.losses += 1;
                warn!(
                    target: "isdb::rx",
                    blocks_lost = blocks,
                    words_skipped = words,
                    "slots loss: {blocks} block(s) missing, {words} words skipped: a discontinuity in the TLV streams"
                );
                self.flush_all(out, stats)?;
                self.end_stretch(stats);
                Ok(())
            }
            Event::Truncated { words } => {
                Self::chain(stats).truncated_words += words;
                Ok(())
            }
            Event::Unknown {
                seq, kind, version, ..
            } => {
                // an intact block of a newer writer: skipped, not a loss
                let c = Self::chain(stats);
                c.unknown_blocks += 1;
                if c.unknown_blocks == 1 {
                    warn!(
                        target: "isdb::rx",
                        seq,
                        kind,
                        version,
                        "slots block {seq} of type {kind} is not defined in Slots format {version}: skipped (an image newer than this host?)"
                    );
                }
                Ok(())
            }
        }
    }

    /// Close the assemblers: the streams are discontinuous here.
    fn end_stretch(&mut self, stats: &mut Stats) {
        close(std::mem::take(&mut self.asm), stats);
        self.last_decoded = None;
    }

    fn block(&mut self, b: Block, out: &mut Outputs, stats: &mut Stats) -> Result<()> {
        match b {
            Block::Slot(s) => {
                let c = Self::chain(stats);
                c.slot_blocks += 1;
                c.dummy_slots += u64::from(s.dummy);
                // a frame two before this one has had its window: release it
                // (its tmcc and status blocks were lost or never sent)
                self.flush_before(s.frame.wrapping_sub(1), out, stats)?;
                self.pending.entry(s.frame).or_default().push(s);
            }
            Block::Tmcc(t) => {
                let c = Self::chain(stats);
                c.tmcc_blocks += 1;
                if t.bch.is_some() && t.bits.len() == isdb_frontend::slots::TMCC_BITS {
                    let info = TmccInfo::parse(&t.bits);
                    stats.tmcc_ok += 1;
                    stats.tmcc = Some(info.clone());
                    self.in_force.insert(t.applies_from, info.clone());
                    // a few frames of history are enough (lag ≤ 2)
                    while self.in_force.len() > 8 {
                        self.in_force.pop_first();
                    }
                    self.own = Some((t.frame, info));
                } else {
                    c.tmcc_failed += 1;
                }
                // the frame's slots came before its TMCC (and any earlier
                // frame's still waiting is released first)
                self.flush_through(t.frame, out, stats)?;
            }
            Block::Status(s) => {
                self.flush_through(s.frame, out, stats)?;
                self.status(&s, stats);
            }
            Block::Sums(b) => {
                Self::chain(stats).sums_blocks += 1;
                // the slow loop's solve (the stream path); its status
                // block came just before
                if let Some(h) = &self.health {
                    h.sums(b.to_training());
                }
            }
        }
        Ok(())
    }

    fn status(&mut self, s: &Status, stats: &mut Stats) {
        stats.frames += 1;
        let decoded = self.last_decoded == Some(s.frame);
        if let Some(h) = &self.health {
            let [slots, failed, dropped] = self
                .flushed
                .filter(|f| f.0 == s.frame)
                .map_or([0; 3], |f| f.1);
            h.frame(FrameHealth {
                frame: s.frame,
                taps_from: s.taps_from,
                n0: s.n0,
                decoded,
                slots,
                failed,
                dropped,
                carrier: s.carrier,
                locked: s.locked,
            });
        }
        let c = Self::chain(stats);
        c.status_blocks += 1;
        if let Some(l) = c.last_frame {
            let gap = s.frame.wrapping_sub(l);
            if gap > 1 && gap < u32::MAX / 2 {
                c.frames_missing += u64::from(gap - 1);
            }
        }
        c.first_frame.get_or_insert(s.frame);
        c.last_frame = Some(s.frame);
        c.locked_frames += u64::from(s.locked);
        c.carrier_range = Some(c.carrier_range.map_or((s.carrier, s.carrier), |(a, b)| {
            (a.min(s.carrier), b.max(s.carrier))
        }));
        c.last_status = Some(Box::new(s.clone()));
        if decoded {
            stats.add_mer(mer_db(s.n0));
        } else {
            c.frames_undecoded += 1;
        }
        // the chain's carrier register is the drift it tracks in the
        // symbols: the host receiver's `tracked` figures
        let hz = carrier_hz(s.carrier, SYMBOL_RATE);
        stats.tracked_hz = hz;
        stats.tracked_range_hz = if stats.frames == 1 {
            (hz, hz)
        } else {
            (
                stats.tracked_range_hz.0.min(hz),
                stats.tracked_range_hz.1.max(hz),
            )
        };
    }

    /// `frame`'s tmcc or status block: the frames waiting before it are
    /// orphans (frame counters compared within a window: a frame "before"
    /// is less than half the counter's range behind), its own slots go to
    /// the assemblers.
    fn flush_through(&mut self, frame: u32, out: &mut Outputs, stats: &mut Stats) -> Result<()> {
        self.flush_before(frame, out, stats)?;
        if let Some(slots) = self.pending.remove(&frame) {
            self.flush(frame, slots, out, stats)?;
        }
        Ok(())
    }

    /// The waiting frames before `frame`: orphans (no tmcc or status of
    /// their own), discarded.
    fn flush_before(&mut self, frame: u32, _out: &mut Outputs, stats: &mut Stats) -> Result<()> {
        while let Some(&f) = self.pending.keys().next()
            && frame.wrapping_sub(f).cast_signed() > 0
        {
            let slots = self.pending.remove(&f).unwrap_or_default();
            self.orphans(f, &slots, stats);
        }
        Ok(())
    }

    /// Every waiting frame (a loss, the end): orphans.
    fn flush_all(&mut self, _out: &mut Outputs, stats: &mut Stats) -> Result<()> {
        while let Some((f, slots)) = self.pending.pop_first() {
            self.orphans(f, &slots, stats);
        }
        Ok(())
    }

    fn orphans(&mut self, frame: u32, slots: &[SlotBlock], stats: &mut Stats) {
        let n = slots.len() as u64;
        Self::chain(stats).orphan_slots += n;
        warn!(
            target: "isdb::rx",
            frame,
            blocks = n,
            "{n} slot block(s) of frame {frame} without its tmcc and status block (a frame dropped after its first slots, or blocks lost): discarded"
        );
    }

    /// A frame's slots to the assemblers.
    fn flush(
        &mut self,
        frame: u32,
        slots: Vec<SlotBlock>,
        out: &mut Outputs,
        stats: &mut Stats,
    ) -> Result<()> {
        let mut n = [0u32; 3];
        for s in slots.iter().filter(|s| !s.dummy) {
            n[0] += 1;
            if !s.converged {
                // 0 iterations: the decoder took no bank for it (#28)
                n[if s.iterations == 0 { 2 } else { 1 }] += 1;
            }
        }
        self.flushed = Some((frame, n));
        Self::chain(stats).dropped_slots += u64::from(n[2]);
        let info = self
            .in_force
            .range(..=frame)
            .next_back()
            .map(|(_, t)| t)
            .or(self.own.as_ref().filter(|o| o.0 == frame).map(|o| &o.1))
            .cloned();
        let Some(info) = info else {
            let n = slots.iter().filter(|s| !s.dummy).count() as u64;
            Self::chain(stats).unmapped_slots += n;
            warn!(
                target: "isdb::rx",
                frame,
                slots = n,
                "slots of frame {frame} arrived without a TMCC for their layout: {n} slots not assembled"
            );
            self.end_stretch(stats);
            return Ok(());
        };
        if self
            .last_decoded
            .is_some_and(|l| frame != l.wrapping_add(1))
        {
            Self::chain(stats).discontinuities += 1;
            self.end_stretch(stats);
        }
        for s in slots.iter().filter(|s| !s.dummy) {
            let Some((slot, head, data)) = isdbs3_phy::chain::out::slot_data(s) else {
                continue;
            };
            count_slot(
                stats,
                s.converged.then_some(usize::from(s.iterations)),
                s.bch.map(usize::from),
            );
            let rel = info.slot_stream[usize::from(slot) % info.slot_stream.len()];
            let id = info.stream_id[usize::from(rel & 0x0F)];
            push_slot(id, data.as_deref(), head, &mut self.asm, out, stats)?;
        }
        self.last_decoded = Some(frame);
        Ok(())
    }

    /// The end of the stream: the last frame's slots and the assemblers.
    ///
    /// # Errors
    ///
    /// Writing an output.
    pub fn finish(&mut self, out: &mut Outputs, stats: &mut Stats) -> Result<()> {
        self.flush_all(out, stats)?;
        self.end_stretch(stats);
        Ok(())
    }
}

/// Seconds of signal the stream covered: its frame counter's span.
fn seconds(stats: &Stats) -> f64 {
    stats
        .chain
        .as_ref()
        .map_or(0.0, |c| match (c.first_frame, c.last_frame) {
            (Some(a), Some(b)) => f64::from(b.wrapping_sub(a).wrapping_add(1)) * FRAME_SECONDS,
            _ => 0.0,
        })
}

/// A status line every second of signal.
struct StatusLines {
    on: bool,
    next: f64,
    t0: std::time::Instant,
}

impl StatusLines {
    fn new(on: bool) -> Self {
        Self {
            on,
            next: 1.0,
            t0: std::time::Instant::now(),
        }
    }

    fn after(&mut self, stats: &Stats) {
        let secs = seconds(stats);
        if !self.on || secs < self.next {
            return;
        }
        self.next = secs.floor() + 1.0;
        let c = stats.chain.as_ref();
        info!(
            target: "isdb::rx",
            seconds = secs,
            wall_s = self.t0.elapsed().as_secs_f64(),
            frames = stats.frames,
            slots = stats.slots,
            ldpc_failed = stats.ldpc_failed,
            bch_failed = stats.bch_failed,
            losses = c.map_or(0, |c| c.losses),
            mer_db = stats.mer_db().unwrap_or(f64::NAN),
            "{secs:.2} s of signal after {:.2} s: {} frames ({} undecoded); {} slots, LDPC failed {}, BCH failed {}; losses {}; MER {}; carrier {:+.1} Hz",
            self.t0.elapsed().as_secs_f64(),
            stats.frames,
            c.map_or(0, |c| c.frames_undecoded),
            stats.slots,
            stats.ldpc_failed,
            stats.bch_failed,
            c.map_or(0, |c| c.losses),
            stats.mer_db().map_or("-".into(), |m| format!("{m:.1} dB")),
            stats.tracked_hz
        );
    }
}

/// Words from `bytes` (a file's or a radio's) through a [`Consumer`] until
/// the source ends or `stop`; `seconds` (> 0) bounds the signal (frames)
/// and sets `enough` when reached. Returns the seconds of signal.
#[allow(clippy::too_many_arguments)]
fn consume(
    bytes: crate::symstream::Bytes,
    mut c: Consumer,
    seconds_max: f64,
    status: bool,
    stop: &AtomicBool,
    enough: Option<&AtomicBool>,
    mut tee: Option<&mut dyn Write>,
    out: &mut Outputs,
    stats: &mut Stats,
) -> Result<f64> {
    let t0 = std::time::Instant::now();
    let mut reader = Reader::new();
    let mut ev = Vec::new();
    let mut lines = StatusLines::new(status);
    Consumer::chain(stats);
    for chunk in bytes {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        if let Some(t) = tee.as_mut() {
            t.write_all(&chunk).context("write --slots-out")?;
        }
        Consumer::chain(stats).words += (chunk.len() / 2) as u64;
        reader.feed_bytes(&chunk, &mut ev);
        for e in ev.drain(..) {
            c.event(e, out, stats)?;
        }
        stats.wall_s = t0.elapsed().as_secs_f64();
        lines.after(stats);
        if seconds_max > 0.0 && seconds(stats) >= seconds_max {
            if let Some(e) = enough {
                e.store(true, Ordering::SeqCst);
            }
            break;
        }
    }
    reader.finish(&mut ev);
    for e in ev.drain(..) {
        c.event(e, out, stats)?;
    }
    c.finish(out, stats)?;
    stats.wall_s = t0.elapsed().as_secs_f64();
    Ok(seconds(stats))
}

/// `isdb rx --slots FILE`: a recorded `Slots` words file.
///
/// # Errors
///
/// Reading the file or writing an output.
pub fn run_file(
    path: &str,
    seconds_max: f64,
    status: bool,
    stop: &AtomicBool,
    out: &mut Outputs,
    stats: &mut Stats,
) -> Result<f64> {
    stats.decoded_by = BY_FILE;
    let bytes = crate::symstream::file_bytes(std::path::Path::new(path))?;
    consume(
        bytes,
        Consumer::new(),
        seconds_max,
        status,
        stop,
        None,
        None,
        out,
        stats,
    )
}

/// The `OUT.json` sidecar of a `Slots` words file.
pub fn sidecar(path: &std::path::Path, source: &str, extra: Value, overwrite: bool) -> Result<()> {
    let mut p = path.as_os_str().to_owned();
    p.push(".json");
    let mut f = crate::capture::create(std::path::Path::new(&p), overwrite)?;
    let mut meta = json!({
        "format": "isdb-rs Slots",
        "format_version": isdb_frontend::slots::SLOTS_VERSION,
        "source": source,
        "system": isdbs3_phy::frontend::system().name,
        "symbol_rate_hz": SYMBOL_RATE,
    });
    if let (Some(m), Value::Object(e)) = (meta.as_object_mut(), extra) {
        m.extend(e);
    }
    f.write_all(serde_json::to_string_pretty(&meta)?.as_bytes())?;
    f.write_all(b"\n")?;
    Ok(())
}

/// `isdb rx --symbols FILE --chain fixed`: the chain's CPU model over a
/// `Symbols` words file, each frame's `Slots` words read back by the
/// [`Consumer`] (and written to `slots_out`).
///
/// # Errors
///
/// Reading the file or writing an output.
pub fn run_model(
    path: &str,
    seconds_max: f64,
    status: bool,
    stop: &AtomicBool,
    mut slots_out: Option<&mut dyn Write>,
    out: &mut Outputs,
    stats: &mut Stats,
) -> Result<f64> {
    use isdbs3_phy::chain::input::{Input, for_each};
    use isdbs3_phy::chain::{Chain, ChainOptions, Output};
    stats.decoded_by = BY_MODEL;
    let t0 = std::time::Instant::now();
    let f = std::fs::File::open(path).with_context(|| format!("open {path}"))?;
    let opt = ChainOptions::default();
    let lag = opt.layout_lag;
    let mut chain = Chain::new(opt);
    let mut writer = isdb_frontend::slots::Writer::new();
    let mut reader = Reader::new();
    let mut c = Consumer::new();
    let mut lines = StatusLines::new(status);
    let (mut outs, mut words, mut ev) = (Vec::new(), Vec::new(), Vec::new());
    let mut w = crate::symstream::WordStats::default();
    let (mut restarts, mut dropped, mut block_len) = (0u64, 0u64, 0u64);
    let mut err: Option<anyhow::Error> = None;
    Consumer::chain(stats);
    let mut back_s = 0.0;
    for_each(f, |item| {
        let t = std::time::Instant::now();
        match item {
            Input::Loss(n) => {
                w.losses += 1;
                w.blocks_lost += n / block_len.max(1);
                chain.loss(n, &mut outs);
            }
            Input::Symbols(s, gain) => {
                w.blocks += 1;
                w.symbols += s.len() as u64;
                block_len = s.len() as u64;
                chain.set_agc(gain);
                for x in s {
                    chain.push(x, &mut outs);
                }
            }
        }
        back_s += t.elapsed().as_secs_f64();
        for o in outs.drain(..) {
            match o {
                Output::Frame(fr) => {
                    isdbs3_phy::chain::out::write_frame(&fr, lag, &mut writer, &mut words);
                }
                Output::Dropped { .. } => dropped += 1,
                Output::Restart { sync_lost } => {
                    restarts += 1;
                    info!(
                        target: "isdb::rx",
                        seconds = chain.symbols() as f64 / SYMBOL_RATE,
                        sync_lost,
                        "{:.3} s: the chain restarts ({})",
                        chain.symbols() as f64 / SYMBOL_RATE,
                        if sync_lost { "sync lost" } else { "input loss" }
                    );
                }
                Output::Head(_) | Output::Symbol(_) | Output::Carrier(_) => {}
            }
        }
        if words.is_empty() {
            return !stop.load(Ordering::Relaxed);
        }
        let r = (|| -> Result<()> {
            if let Some(o) = slots_out.as_mut() {
                let b: Vec<u8> = words.iter().flat_map(|x| x.to_le_bytes()).collect();
                o.write_all(&b).context("write --slots-out")?;
            }
            Consumer::chain(stats).words += words.len() as u64;
            reader.feed(&words, &mut ev);
            words.clear();
            for e in ev.drain(..) {
                c.event(e, out, stats)?;
            }
            Ok(())
        })();
        if let Err(e) = r {
            err = Some(e);
            return false;
        }
        stats.back_s = back_s;
        stats.wall_s = t0.elapsed().as_secs_f64();
        stats.words = Some(w);
        lines.after(stats);
        let secs = chain.symbols() as f64 / SYMBOL_RATE;
        !(stop.load(Ordering::Relaxed) || seconds_max > 0.0 && secs >= seconds_max)
    })
    .with_context(|| format!("read {path}"))?;
    if let Some(e) = err {
        return Err(e);
    }
    reader.finish(&mut ev);
    for e in ev.drain(..) {
        c.event(e, out, stats)?;
    }
    c.finish(out, stats)?;
    let ch = Consumer::chain(stats);
    ch.restarts = Some(restarts);
    ch.frames_dropped = Some(dropped);
    w.stopped = stop.load(Ordering::Relaxed);
    stats.words = Some(w);
    stats.back_s = back_s;
    stats.wall_s = t0.elapsed().as_secs_f64();
    let secs = chain.symbols() as f64 / SYMBOL_RATE;
    info!(
        target: "isdb::rx",
        seconds = secs,
        model_s = back_s,
        "the chain model took {back_s:.1} s for {secs:.3} s of signal ({:.2} s per s, LDPC on all cores included)",
        back_s / secs.max(1e-9)
    );
    Ok(secs)
}

/// The last good equaliser taps of a capture of this process (the next
/// capture starts on them).
static LAST_GOOD_TAPS: std::sync::Mutex<Option<isdb_frontend::control::chain::Taps>> =
    std::sync::Mutex::new(None);

fn last_good_taps() -> Option<isdb_frontend::control::chain::Taps> {
    *LAST_GOOD_TAPS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn set_last_good_taps(t: isdb_frontend::control::chain::Taps) {
    *LAST_GOOD_TAPS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(t);
}

/// Where the radio's chain got the taps it starts on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TapsSource {
    /// Solved from the acquisition's IQ probe
    /// (`isdbs3_phy::chain::probe::probe_taps`).
    Probe,
    /// The last good set of an earlier capture of this process.
    Process,
    /// The identity.
    Identity,
}

impl TapsSource {
    /// Its name in `--json`.
    pub fn name(self) -> &'static str {
        match self {
            Self::Probe => "probe",
            Self::Process => "process",
            Self::Identity => "identity",
        }
    }
}

/// The taps the radio's chain starts on (`ChainInit::taps`, loaded with
/// INIT bit 0, and the slow loop's first good set), where they came from,
/// and the probe's solve.
#[derive(Debug, Clone, PartialEq)]
pub struct StartTaps {
    /// The taps (Q2.14).
    pub taps: isdb_frontend::control::chain::Taps,
    /// Where they came from.
    pub source: TapsSource,
    /// The probe's frame whose sums were solved and its training
    /// symbols (`None`: no frame of the probe gave sums).
    pub frame: Option<(u32, u32)>,
    /// The probe's solve on its sums: its [`isdb_radio::chain::fit`] and
    /// the identity's.
    pub fit: Option<(f64, f64)>,
    /// Seconds the probe's solve took (front end and chain model).
    pub solve_s: f64,
    /// Why the probe's taps were not used.
    pub fallback: Option<String>,
}

/// Training MER of a [`isdb_radio::chain::fit`], dB.
fn fit_db(f: f64) -> f64 {
    10.0 * (1.0 / (1.0 - f)).log10()
}

impl StartTaps {
    /// `solved from the acquisition's probe (…)` and the like.
    pub fn describe(&self) -> String {
        match (self.source, self.frame, self.fit) {
            (TapsSource::Probe, Some((f, n)), Some((fit, id))) => format!(
                "solved from the acquisition's probe (its frame {f}, {n} training symbols: training MER {:.2} dB, {:.2} dB on the identity) in {:.2} s",
                fit_db(fit),
                fit_db(id),
                self.solve_s
            ),
            (s, ..) => format!(
                "{} ({})",
                match s {
                    TapsSource::Process => "the last good set of this process",
                    _ => "identity",
                },
                self.fallback.as_deref().unwrap_or("no probe")
            ),
        }
    }

    /// `chain.start_taps` in `--json`.
    pub fn json(&self) -> Value {
        json!({
            "source": self.source.name(),
            "taps": self.taps,
            "probe_frame": self.frame.map(|f| f.0),
            "training_symbols": self.frame.map(|f| f.1),
            "fit": self.fit.map(|f| f.0),
            "training_mer_db": self.fit.map(|f| fit_db(f.0)),
            "identity_training_mer_db": self.fit.map(|f| fit_db(f.1)),
            "solve_s": self.solve_s,
            "fallback": self.fallback,
        })
    }
}

/// The start taps from the probe's solve (`probe`: its result, or the
/// error it failed on) when its sums pass the slow loop's checks
/// ([`isdb_radio::chain::SumsCheck`]: R's shape and the fit) and the
/// solve its residual bound (the default [`isdb_radio::chain::Gate`]'s),
/// the rules a first solve of the chain's own sums is held to; else
/// `last_good` (this process's), else the identity.
pub fn choose_start_taps(
    probe: std::result::Result<Option<isdbs3_phy::chain::probe::ProbeTaps>, String>,
    solve_s: f64,
    last_good: Option<isdb_frontend::control::chain::Taps>,
) -> StartTaps {
    use isdb_radio::chain::{Gate, SumsCheck, check_sums, fit, identity, residual};
    let mut s = StartTaps {
        taps: identity(),
        source: TapsSource::Identity,
        frame: None,
        fit: None,
        solve_s,
        fallback: None,
    };
    let why = match probe {
        Err(e) => format!("the probe's solve failed: {e}"),
        Ok(None) => "no frame of the probe gave training sums".into(),
        Ok(Some(p)) => {
            let ts = isdbs3_phy::chain::eq::to_training(&p.sums);
            let check = SumsCheck::default();
            let f = fit(&ts, &p.taps);
            s.frame = Some((p.sums.frame, p.sums.count));
            s.fit = Some((f, fit(&ts, &identity())));
            let r = residual(&ts, &p.taps);
            match check_sums(&ts, &check) {
                Some(fault) => format!("the probe's sums failed the checks: {fault}"),
                None if f.is_nan() || f > check.fit => {
                    format!("the probe's solve has a fit of {f:.4}, above {}", check.fit)
                }
                None if r.is_nan() || r > Gate::default().residual => {
                    format!("the probe's solve has a residual of {r:.3}")
                }
                None => {
                    s.taps = p.taps;
                    s.source = TapsSource::Probe;
                    return s;
                }
            }
        }
    };
    s.fallback = Some(why);
    if let Some(t) = last_good {
        s.taps = t;
        s.source = TapsSource::Process;
    }
    s
}

/// Live from a radio whose FPGA has the chain: acquire on a short IQ
/// capture (as for the symbol front end), configure the front end and
/// the chain (`Backend::capture_slots`, the slow loop on its timer
/// thread), and decode its `Slots` words until `seconds` of signal (or
/// Ctrl-C); with `slots_out` the words are recorded too.
///
/// # Errors
///
/// The acquisition, the capture's set-up, or writing an output.
#[allow(clippy::too_many_arguments)]
pub fn run_radio(
    backend: &'static dyn isdb_radio::Backend,
    cfg: &isdb_radio::RadioConfig,
    taps: usize,
    seconds_max: f64,
    carrier_offset_hz: Option<f64>,
    status: bool,
    stop: &std::sync::Arc<AtomicBool>,
    slots_out: Option<&mut dyn Write>,
    out: &mut Outputs,
    stats: &mut Stats,
) -> Result<f64> {
    use isdbs3_phy::frontend::Trim;
    stats.decoded_by = BY_FPGA;
    let rs = isdbs3_phy::frontend::system().symbol_rate_hz;
    let mut acq = None;
    let cap_stop = std::sync::Arc::new(AtomicBool::new(false));
    // known taps at START (#28: without INIT bit 0 the chain keeps the
    // taps of the run before, which may be a bad set): solved from the
    // acquisition's probe, else the last good set of an earlier capture
    // of this process, else the identity (chosen in the acquisition,
    // loaded by the capture thread)
    let chosen: Arc<std::sync::Mutex<Option<StartTaps>>> = Arc::default();
    let chosen_c = Arc::clone(&chosen);
    // the consumer reports each decoded frame to the slow loop, which
    // judges the taps it writes on them (and takes a bad set back)
    let health = Arc::new(ChainHealth::new());
    let health_c = Arc::clone(&health);
    let stream = crate::symstream::start_radio_with(
        backend,
        cfg,
        rs,
        &cap_stop,
        |x, fs| {
            let p = isdbs3_phy::frontend::acquire(x, fs, carrier_offset_hz, Trim::Auto)?;
            if p.sync_snr_db < crate::rxs3::MIN_ACQUIRE_SNR_DB {
                warn!(
                    target: "isdb::rx",
                    carrier_offset_hz = p.carrier_offset_hz,
                    sync_snr_db = p.sync_snr_db,
                    "carrier {:+.0} Hz gives a sync Es/N0 of {:.2} dB, below {} dB: no lock",
                    p.carrier_offset_hz,
                    p.sync_snr_db,
                    crate::rxs3::MIN_ACQUIRE_SNR_DB
                );
                return Ok(None);
            }
            let mut d = isdbs3_phy::frontend::design(fs, p.carrier_offset_hz);
            d.trim = p.trim;
            d.taps = taps;
            let params = isdb_frontend::Params::design(&d)?;
            acq = Some(p);
            // the equaliser's taps from the same probe, through the front
            // end's and the chain's models with these parameters
            let t = std::time::Instant::now();
            let probe = isdbs3_phy::chain::probe::probe_taps(x, &params).map_err(|e| e.to_string());
            let start = choose_start_taps(probe, t.elapsed().as_secs_f64(), last_good_taps());
            let what = format!(
                "carrier {:+.0} Hz, trim {:+.3} symbol, sync Es/N0 {:.2} dB there; FPGA front end ({taps} taps) and receive chain; equaliser start taps {}",
                p.carrier_offset_hz,
                p.trim,
                p.sync_snr_db,
                start.describe()
            );
            *chosen
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(start);
            Ok(Some((params, what)))
        },
        move |b, cfg, p, w, stop| {
            let start = chosen_c
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .as_ref()
                .map_or_else(isdb_radio::chain::identity, |s| s.taps);
            let init = isdb_frontend::control::chain::ChainInit {
                taps: Some(start),
                ..isdb_frontend::control::chain::ChainInit::default()
            };
            let slow = isdb_radio::chain::SlowLoopOptions {
                health: Some(health_c),
                start: Some(start),
                ..isdb_radio::chain::SlowLoopOptions::new(isdbs3_phy::chain::eq::solve_training, rs)
            };
            b.capture_slots(cfg, p, &init, Some(slow), u64::MAX, w, stop)
        },
    )?;
    if let Some(p) = acq {
        stats.carrier_offset_hz = p.carrier_offset_hz;
        stats.trim = p.trim;
    }
    if let Some(s) = chosen
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .as_ref()
    {
        // the acquisition's line says which taps; the identity is warned
        if s.source == TapsSource::Identity {
            warn!(
                target: "isdb::rx",
                source = s.source.name(),
                solve_s = s.solve_s,
                "the chain starts on taps {}: the decoder works harder until the slow loop's first solve is in force (about 1 s)",
                s.describe()
            );
        }
        Consumer::chain(stats).start_taps = Some(s.json());
    }
    // the decoder ends the capture once `seconds` of frames are in
    let enough = std::sync::Arc::clone(&cap_stop);
    let (secs, capture) = crate::symstream::finish_radio_with(
        stream,
        0.0,
        stop,
        &cap_stop,
        |c: &isdb_radio::SlotsCapture| &c.stream,
        |rx| {
            consume(
                rx,
                Consumer::with_health(health),
                seconds_max,
                status,
                stop,
                Some(&enough),
                slots_out,
                out,
                stats,
            )
        },
    );
    let secs = secs?;
    let c = match capture {
        Ok(c) => c,
        Err(e) => {
            // #28: a stream that dried up (a refill timed out) is an error
            // of the run: the summary says so, with the chain's state the
            // backend read then, and `isdb rx` exits non-zero
            // (ChainStats::capture_error)
            warn!(target: "isdb::rx", "the capture ended: {e:#}");
            Consumer::chain(stats).capture_error = Some(format!("{e:#}"));
            return Ok(secs);
        }
    };
    {
        let ch = Consumer::chain(stats);
        ch.radio = Some(json!({
            "open": c.open.describe(),
            "sums_source": c.slow_loop.as_ref().map_or("none", |l| l.sums_source.name()),
            "features": c.open.features,
            "loaded": c.open.loaded,
            "slow_loop": c.slow_loop.as_ref().map(|l| json!({
                "ticks": l.ticks,
                "solves": l.solves,
                "singular": l.singular,
                "solves_rejected": l.solves_rejected,
                "sums_source": l.sums_source.name(),
                "sums_blocks": l.sums_blocks,
                "sums_stalls": l.sums_stalls,
                "sums_fallback": l.sums_fallback,
                "torn_reads": l.torn,
                "unsettled_reads": l.unsettled,
                "words_read": l.words_read,
                "rereads": l.rereads,
                "captures_rejected": l.captures_rejected,
                "captures_rejected_by": l.captures_rejected_by,
                "reverts": l.reverts,
                "recoveries": l.recoveries,
                "unverified": l.unverified,
                "last_good_frame": l.last_good_frame,
                "last_frame": l.last_frame,
                "last_taps": l.last_taps,
                "carrier_register": l.carrier,
                "error": l.error,
            })),
            "counters": c.counters.map(|k| json!({
                "frames": k.frames,
                "frames_undecoded": k.frames_undecoded,
                "tmcc_failed": k.tmcc_failed,
                "slots": k.slots,
                "ldpc_failed": k.ldpc_failed,
                "bch_failed": k.bch_failed,
                "iterations": k.iterations,
            })),
            "words": c.stream.words,
            // not polled on the Slots path (#27): the blocks' sequence numbers
            // count the losses (chain.blocks_lost)
            "overflows": Value::Null,
        }));
        if let Some(l) = &c.slow_loop {
            if let Some(t) = l.last_good {
                set_last_good_taps(t);
            }
            info!(
                target: "isdb::rx",
                solves = l.solves,
                solves_rejected = l.solves_rejected,
                ticks = l.ticks,
                captures_rejected = l.captures_rejected,
                rereads = l.rereads,
                sums_source = l.sums_source.name(),
                sums_stalls = l.sums_stalls,
                "the equaliser's slow loop wrote taps {} time(s) in {} ticks, training sums from the {} ({} solve(s) rejected by its gate, {} capture(s) by the checks on the sums{}; {} of {} register reads read again after a foreign value, {} torn){}{}",
                l.solves,
                l.ticks,
                match l.sums_source {
                    isdb_radio::chain::SumsSource::Stream if l.sums_stalls == 0 =>
                        format!("Slots stream ({} sums blocks, no sum register read)", l.sums_blocks),
                    isdb_radio::chain::SumsSource::Stream => format!(
                        "Slots stream ({} sums blocks; {} stall(s), {} decoded frames without a sums block: the sums then read from the sum registers{})",
                        l.sums_blocks,
                        l.sums_stalls,
                        isdb_radio::chain::SUMS_STALL_FRAMES,
                        if l.sums_fallback {
                            ", still at the end"
                        } else {
                            " until the blocks came back"
                        }
                    ),
                    isdb_radio::chain::SumsSource::Registers => "sum registers".to_string(),
                },
                l.solves_rejected,
                l.captures_rejected,
                if l.captures_rejected_by.is_empty() {
                    String::new()
                } else {
                    format!(
                        ": {}",
                        l.captures_rejected_by
                            .iter()
                            .map(|(k, v)| format!("{v} {k}"))
                            .collect::<Vec<_>>()
                            .join(", ")
                    )
                },
                l.rereads,
                l.words_read,
                l.torn,
                if l.reverts + l.unverified + l.recoveries > 0 {
                    format!(
                        "; {} written set(s) taken back on the frames under them, {} kept unverified, {} recover(ies) from a time without a layout",
                        l.reverts, l.unverified, l.recoveries
                    )
                } else {
                    String::new()
                },
                l.error
                    .as_ref()
                    .map_or(String::new(), |e| format!("; it stopped on: {e}"))
            );
        }
    }
    Ok(secs)
}

#[cfg(test)]
mod tests {
    use super::*;
    use isdbs3_phy::chain::synth::{SynthOptions, generate};
    use isdbs3_phy::chain::{Chain, ChainOptions, Output};
    use std::sync::atomic::AtomicU64;

    /// A synthetic stream through the CPU chain, as `Slots` words.
    fn slots_words(frames: usize, loss_at: Option<usize>) -> (Vec<u16>, usize) {
        let o = SynthOptions::default();
        let s = generate(&o, frames);
        let opt = ChainOptions::default();
        let lag = opt.layout_lag;
        let mut chain = Chain::new(opt);
        let mut w = isdb_frontend::slots::Writer::new();
        let (mut out, mut words) = (Vec::new(), Vec::new());
        let mut starts = Vec::new();
        for &x in &s.symbols {
            chain.push(x, &mut out);
            for o in out.drain(..) {
                if let Output::Frame(f) = o {
                    starts.push(words.len());
                    isdbs3_phy::chain::out::write_frame(&f, lag, &mut w, &mut words);
                }
            }
        }
        if let Some(k) = loss_at {
            // drop frame k's first slot block (a loss in the words)
            let a = starts[k];
            let h = isdb_frontend::slots::Header::parse(&words[a..]).unwrap();
            words.drain(a..a + h.block_words());
        }
        (words, starts.len())
    }

    fn consume_words(words: &[u16], split: usize) -> (Stats, Vec<u8>) {
        consume_words_with(words, split, Consumer::new(), |e| e)
    }

    /// [`consume_words`] through `c`, each reader event through `edit`.
    fn consume_words_with(
        words: &[u16],
        split: usize,
        mut c: Consumer,
        edit: impl Fn(Event) -> Event,
    ) -> (Stats, Vec<u8>) {
        // a directory per call: tests run in parallel in one process, and
        // two may consume the same number of words with the same split
        static CALLS: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "isdb-slotrx-{}-{}",
            std::process::id(),
            CALLS.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("{tlv_id}.tlv").display().to_string();
        let mut out = Outputs::new(Some(&path), &[]).unwrap();
        let mut stats = Stats::default();
        let mut r = Reader::new();
        let mut ev = Vec::new();
        let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
        for ch in bytes.chunks(split) {
            r.feed_bytes(ch, &mut ev);
            for e in ev.drain(..) {
                c.event(edit(e), &mut out, &mut stats).unwrap();
            }
        }
        r.finish(&mut ev);
        for e in ev.drain(..) {
            c.event(edit(e), &mut out, &mut stats).unwrap();
        }
        c.finish(&mut out, &mut stats).unwrap();
        out.flush().unwrap();
        drop(out);
        // the background writers have finished once the outputs are gone
        let tlv = std::fs::read(dir.join("b070.tlv")).unwrap_or_default();
        std::fs::remove_dir_all(&dir).unwrap();
        (stats, tlv)
    }

    /// Valid slots of a 16APSK frame (Table 3.2-2: 96 of 120, the rest
    /// dummies).
    const VALID: u64 = 96;

    /// The consumer reports each frame to the slow loop's health: the
    /// frames under the start taps (taps_from none), decoded or not (the
    /// lag frames), their n0 and slots; slots the decoder dropped (0
    /// iterations, not converged) apart from the LDPC failures, and in the
    /// summary's `dropped_slots` (still counted as LDPC failed).
    #[test]
    fn the_consumer_reports_each_frame_to_the_slow_loop() {
        let (words, n) = slots_words(6, None);
        let n = u32::try_from(n).unwrap();
        let h = Arc::new(ChainHealth::new());
        // slots 0 and 2 of every decoded frame dropped, as with one leaked
        // decoder bank (#28)
        let drop_two = |e: Event| match e {
            Event::Block {
                block: Block::Slot(mut s),
                seq,
            } if !s.dummy && (s.slot == 0 || s.slot == 2) => {
                s.converged = false;
                s.iterations = 0;
                s.bch = None;
                Event::Block {
                    block: Block::Slot(s),
                    seq,
                }
            }
            e => e,
        };
        let (st, _) = consume_words_with(
            &words,
            65_536,
            Consumer::with_health(Arc::clone(&h)),
            drop_two,
        );
        let s = h.snapshot();
        assert_eq!(s.frames, u64::from(n));
        let c = s.current;
        assert_eq!(c.taps_from, None);
        assert_eq!((c.frames, c.undecoded), (n - 2, 2));
        let decoded = u64::from(n - 2);
        assert_eq!(c.slots, decoded * VALID);
        assert_eq!((c.failed, c.dropped), (0, decoded * 2));
        assert_eq!(c.failed_share(), Some(0.0));
        assert!(c.n0().is_some_and(|x| x > 0.0));
        let ch = st.chain.as_ref().unwrap();
        assert_eq!(ch.dropped_slots, decoded * 2);
        assert_eq!(st.ldpc_failed, decoded * 2);
        let j = ch.json();
        assert_eq!(j["dropped_slots"], json!(decoded * 2));
        assert_eq!(j["capture_error"], Value::Null);
        // each decoded frame's sums block handed to the slow loop (Slots
        // format 2: the stream path), the last one the last decoded
        // frame's, the same sums the model latched
        assert_eq!(s.sums_blocks, decoded);
        assert_eq!(s.decoded_since_sums, 0);
        assert_eq!(ch.sums_blocks, decoded);
        assert_eq!(j["blocks"]["sums"], json!(decoded));
        let last = h.latest_sums().expect("sums");
        assert_eq!(Some(last.frame), s.sums_frame);
        assert_eq!(last.frame, s.last.unwrap().frame);
        assert_eq!(last.count, 6_720);
        assert!(
            isdb_radio::chain::check_sums(&last, &isdb_radio::chain::SumsCheck::default())
                .is_none()
        );
        let carrier = st
            .chain
            .as_ref()
            .unwrap()
            .last_status
            .as_ref()
            .unwrap()
            .carrier;
        assert_eq!(s.last.unwrap().carrier, carrier);
    }

    /// The consumer counts the decoded frames since the last sums block
    /// (the slow loop's stall, `isdb_radio::chain` "Sums from the
    /// stream"): the words of a format-2 stream whose latch is held after
    /// the first decoded frame (its later sums blocks not sent: here each
    /// replaced by an intact block the reader skips, so that the sequence
    /// numbers run on as the chain's do) leave the count at the decoded
    /// frames after it and the last sums block the first frame's.
    #[test]
    fn the_consumer_counts_decoded_frames_without_a_sums_block() {
        let (words, n) = slots_words(6, None);
        let decoded = u32::try_from(n).unwrap() - 2;
        let h = Arc::new(ChainHealth::new());
        let held = |e: Event| match e {
            Event::Block {
                block: Block::Sums(b),
                seq,
            } if b.frame > 2 => Event::Unknown {
                seq,
                kind: 4,
                version: 2,
                frame: b.frame,
                payload: 465,
            },
            e => e,
        };
        consume_words_with(&words, 65_536, Consumer::with_health(Arc::clone(&h)), held);
        let s = h.snapshot();
        assert_eq!((s.sums_blocks, s.sums_frame), (1, Some(2)));
        assert_eq!(s.decoded_since_sums, decoded - 1);
        assert_eq!(s.current.frames, decoded);
    }

    /// A format-1 stream (what the images of builds 1–9 send: the same
    /// slot, tmcc and status blocks, no sums blocks) decodes exactly as
    /// the format-2 stream of the same frames: the same TLV bytes, slots,
    /// frames and summary, the sums blocks the only difference.
    #[test]
    fn a_format_1_stream_decodes_as_format_2() {
        let o = SynthOptions::default();
        let s = generate(&o, 7);
        let opt = ChainOptions::default();
        let lag = opt.layout_lag;
        let mut chain = Chain::new(opt);
        let mut blocks = Vec::new();
        let mut out = Vec::new();
        for &x in &s.symbols {
            chain.push(x, &mut out);
            for o in out.drain(..) {
                if let Output::Frame(f) = o {
                    blocks.extend(isdbs3_phy::chain::out::blocks(&f, lag));
                }
            }
        }
        let (mut w1, mut w2) = (
            isdb_frontend::slots::Writer::with_version(1),
            isdb_frontend::slots::Writer::new(),
        );
        let (mut v1, mut v2) = (Vec::new(), Vec::new());
        for b in &blocks {
            w2.write(b, &mut v2);
            if !matches!(b, Block::Sums(_)) {
                w1.write(b, &mut v1);
            }
        }
        let sums = blocks
            .iter()
            .filter(|b| matches!(b, Block::Sums(_)))
            .count() as u64;
        assert!(sums >= 1);
        let (a, tlv_a) = consume_words(&v1, 4001);
        let (b, tlv_b) = consume_words(&v2, 4003);
        assert!(a.slots > 0);
        assert_eq!(tlv_a, tlv_b);
        assert_eq!(
            (a.frames, a.slots, a.tmcc_ok, a.ldpc_failed),
            (b.frames, b.slots, b.tmcc_ok, b.ldpc_failed)
        );
        let (ca, cb) = (a.chain.as_ref().unwrap(), b.chain.as_ref().unwrap());
        assert_eq!((ca.sums_blocks, cb.sums_blocks), (0, sums));
        assert_eq!(
            (ca.losses, ca.unknown_blocks, ca.frames_undecoded),
            (cb.losses, cb.unknown_blocks, cb.frames_undecoded)
        );
        assert_eq!((cb.losses, cb.unknown_blocks), (0, 0));
        assert_eq!(ca.last_status, cb.last_status);
    }

    /// The synthetic stream (one TLV stream id B070h on all 120 slots of
    /// 16APSK 93/120, random data): every decoded frame's slots counted,
    /// the first `lag` frames undecoded, the stream id from the TMCC, the
    /// status block's counters and carrier in the summary; any split of
    /// the bytes gives the same output.
    #[test]
    fn a_synthetic_chain_stream_through_the_consumer() {
        let (words, n) = slots_words(7, None);
        assert!(n >= 4, "{n} frames out of the chain");
        let n = u64::try_from(n).unwrap();
        let decoded = n - 2;
        let (st, tlv) = consume_words(&words, 65_536);
        let c = st.chain.as_ref().unwrap();
        assert_eq!(st.frames, n);
        assert_eq!(c.frames_undecoded, 2, "lag 2");
        assert_eq!(st.slots, decoded * VALID);
        assert_eq!((st.ldpc_failed, st.bch_failed), (0, 0));
        assert_eq!(st.tmcc_ok, n);
        assert_eq!((c.losses, c.discontinuities, c.unmapped_slots), (0, 0, 0));
        // a slot block per slot, dummies included
        assert_eq!(c.slot_blocks, decoded * 120);
        assert_eq!(c.dummy_slots, decoded * (120 - VALID));
        assert_eq!((c.tmcc_blocks, c.status_blocks), (n, n));
        assert!(st.streams.contains_key(&0xB070), "{:?}", st.streams.keys());
        // the TMCC assigns all 120 slots to the stream (the dummies too)
        assert_eq!(st.streams[&0xB070].2, 120, "slots per frame");
        assert!(st.mer_db().is_some());
        let s = c.last_status.as_ref().unwrap();
        assert_eq!(
            (u64::from(s.frames), u64::from(s.slots)),
            (n, decoded * VALID)
        );
        // any split of the bytes: the same output
        let (st2, tlv2) = consume_words(&words, 777);
        assert_eq!(tlv, tlv2);
        assert_eq!(st2.slots, st.slots);
        let j = st.json();
        assert_eq!(j["decoded_by"], crate::rxs3::DECODED_BY_HOST);
        assert_eq!(j["chain"]["frames_undecoded"], 2);
        assert_eq!(j["chain"]["status"]["counters"]["slots"], decoded * VALID);
    }

    /// The FPGA's block order (its decoder's commit order): from the
    /// third frame on, a frame's last slot blocks, its tmcc and its status
    /// block come after the next frame's first four slot blocks (the
    /// sequence numbers in the order sent). The same slots, the same TLV
    /// bytes, the same summary as the model's order.
    #[test]
    fn the_fpga_block_order_decodes_the_same() {
        let o = SynthOptions::default();
        let s = generate(&o, 7);
        let opt = ChainOptions::default();
        let lag = opt.layout_lag;
        let mut chain = Chain::new(opt);
        let mut frames: Vec<Vec<Block>> = Vec::new();
        let mut out = Vec::new();
        for &x in &s.symbols {
            chain.push(x, &mut out);
            for o in out.drain(..) {
                if let Output::Frame(f) = o {
                    frames.push(isdbs3_phy::chain::out::blocks(&f, lag));
                }
            }
        }
        assert!(frames.len() >= 5);
        let write = |order: &[Block]| {
            let mut w = isdb_frontend::slots::Writer::new();
            let mut words = Vec::new();
            for b in order {
                w.write(b, &mut words);
            }
            words
        };
        let in_order: Vec<Block> = frames.iter().flatten().cloned().collect();
        // frame k's tail (its last 3 slot blocks, if any, its tmcc and
        // status) after frame k + 1's first 4 slot blocks
        let mut moved: Vec<Block> = Vec::new();
        let mut tail: Vec<Block> = Vec::new();
        let mut late = 0;
        for f in &frames {
            let (slots, rest): (Vec<&Block>, Vec<&Block>) =
                f.iter().partition(|b| matches!(b, Block::Slot(_)));
            let head = slots.len().min(4);
            moved.extend(slots[..head].iter().copied().cloned());
            moved.append(&mut tail);
            let cut = slots.len().saturating_sub(3).max(head);
            moved.extend(slots[head..cut].iter().copied().cloned());
            tail.extend(slots[cut..].iter().copied().cloned());
            tail.extend(rest.into_iter().cloned());
            late += usize::from(head > 0);
        }
        moved.append(&mut tail);
        assert!(late >= 3, "{late} frames reordered");
        assert_ne!(moved, in_order);
        assert_eq!(moved.len(), in_order.len());
        let (a, tlv_a) = consume_words(&write(&in_order), 4096);
        let (b, tlv_b) = consume_words(&write(&moved), 4096);
        assert_eq!(tlv_a, tlv_b);
        assert!(a.slots > 0);
        assert_eq!(
            (a.frames, a.slots, a.tmcc_ok),
            (b.frames, b.slots, b.tmcc_ok)
        );
        assert_eq!(
            a.streams.get(&0xB070).map(|x| x.2),
            b.streams.get(&0xB070).map(|x| x.2)
        );
        let (ca, cb) = (a.chain.as_ref().unwrap(), b.chain.as_ref().unwrap());
        assert_eq!(
            (ca.discontinuities, ca.unmapped_slots, ca.frames_undecoded),
            (cb.discontinuities, cb.unmapped_slots, cb.frames_undecoded)
        );
        assert_eq!((cb.discontinuities, cb.unmapped_slots), (0, 0));
        // a frame the FPGA dropped after decoding its first slots: its slot
        // blocks, no tmcc or status; discarded, the rest as before
        let last = frames.iter().flatten().map(Block::frame).max().unwrap();
        let mut with_orphans = moved.clone();
        // the last frame's sums block (format 2) follows its status block
        let sums = with_orphans
            .pop_if(|b| matches!(b, Block::Sums(_)))
            .expect("the last block is a sums block");
        let Some(Block::Status(st)) = with_orphans.pop() else {
            panic!("the block before is a status")
        };
        let orphans: Vec<Block> = frames[frames.len() - 2]
            .iter()
            .filter_map(|b| match b {
                Block::Slot(x) => Some(Block::Slot(SlotBlock {
                    frame: last + 1,
                    ..x.clone()
                })),
                _ => None,
            })
            .take(10)
            .collect();
        with_orphans.extend(orphans);
        with_orphans.push(Block::Status(st));
        with_orphans.push(sums);
        let (c, tlv_c) = consume_words(&write(&with_orphans), 4096);
        assert_eq!(tlv_c, tlv_a);
        assert_eq!((c.frames, c.slots), (a.frames, a.slots));
        assert_eq!(c.chain.as_ref().unwrap().orphan_slots, 10);
    }

    /// A lost slot block is a loss: counted, the assemblers closed, the
    /// rest of the frame still decoded.
    #[test]
    fn a_loss_in_the_words_is_a_discontinuity() {
        let (whole, n) = slots_words(7, None);
        let (words, _) = slots_words(7, Some(n - 1));
        assert!(words.len() < whole.len());
        let (st, _) = consume_words(&words, 4096);
        let c = st.chain.as_ref().unwrap();
        assert_eq!(c.losses, 1);
        assert_eq!(c.blocks_lost, 1);
        assert_eq!(st.slots, (u64::try_from(n).unwrap() - 2) * VALID - 1);
    }

    /// The first training sums of a synthetic stream through the CPU
    /// chain, as the acquisition's probe would give them.
    fn probe() -> isdbs3_phy::chain::probe::ProbeTaps {
        let s = generate(
            &SynthOptions {
                snr_db: 16.0,
                ..SynthOptions::default()
            },
            5,
        );
        let mut c = Chain::new(ChainOptions {
            eq_every: 0,
            ..ChainOptions::default()
        });
        let mut out = Vec::new();
        for &x in &s.symbols {
            c.push(x, &mut out);
        }
        let sums = out
            .into_iter()
            .find_map(|o| match o {
                Output::Frame(f) => f.sums,
                _ => None,
            })
            .expect("training sums");
        isdbs3_phy::chain::probe::ProbeTaps {
            taps: isdbs3_phy::chain::eq::solve_sums(&sums).expect("a solve"),
            sums,
            samples: 0,
            symbols: c.symbols(),
        }
    }

    /// The probe's taps when its sums pass the slow loop's checks; else
    /// this process's last good set, else the identity, with the reason.
    #[test]
    fn the_chain_starts_on_the_probes_taps_when_they_pass_the_checks() {
        use isdb_radio::chain::identity;
        let p = probe();
        let s = choose_start_taps(Ok(Some(p.clone())), 0.3, Some(identity()));
        assert_eq!(s.source, TapsSource::Probe);
        assert_eq!(s.taps, p.taps);
        assert_eq!(s.frame, Some((2, 6_720)));
        let (fit, id) = s.fit.expect("the fits");
        assert!(fit >= id && fit <= 1.0, "fit {fit}, identity {id}");
        assert_eq!(s.fallback, None);
        let j = s.json();
        assert_eq!(j["source"], "probe");
        assert_eq!(j["probe_frame"], 2);
        assert!(
            s.describe()
                .starts_with("solved from the acquisition's probe (its frame 2")
        );

        // a sum read wrong (an imaginary diagonal): not used
        let mut bad = p.clone();
        bad.sums.r[0][1] = bad.sums.r[0][0] / 100;
        let mut last = identity();
        last[4] = [100, -50];
        let s = choose_start_taps(Ok(Some(bad.clone())), 0.3, Some(last));
        assert_eq!((s.source, s.taps), (TapsSource::Process, last));
        assert!(
            s.fallback.as_deref().unwrap().contains("imaginary part"),
            "{:?}",
            s.fallback
        );
        let s = choose_start_taps(Ok(Some(bad)), 0.3, None);
        assert_eq!((s.source, s.taps), (TapsSource::Identity, identity()));
        assert_eq!(s.json()["source"], "identity");

        // no sums in the probe, or its solve failed
        let s = choose_start_taps(Ok(None), 0.2, None);
        assert_eq!(s.source, TapsSource::Identity);
        assert_eq!(s.frame, None);
        assert_eq!(
            s.describe(),
            "identity (no frame of the probe gave training sums)"
        );
        let s = choose_start_taps(Err("bad parameters".into()), 0.0, None);
        assert_eq!(
            s.fallback.as_deref(),
            Some("the probe's solve failed: bad parameters")
        );
    }
}
