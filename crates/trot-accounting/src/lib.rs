//! Platform-independent walking accounting. Native and browser/Wasm use this
//! implementation; transports and persistence never define counter rules.

pub const SESSION_DEBOUNCE_S: f64 = 3.0;
pub const METRICS: [(i64, f64, f64); 4] = [
    (50, 8.0, 60.0),
    (600, 2.0, 150.0),
    (200, 1.0, 20.0),
    (100, 1.0, 60.0),
];

/// Emit increments over a counter stream; seed is the last accepted earlier
/// counter. Callers own time buckets, session attribution and retention floors.
pub fn increments(
    values: &[i64],
    spike: i64,
    reset_max: i64,
    seed: Option<i64>,
    mut emit: impl FnMut(usize, i64),
) {
    let mut previous = seed;
    let mut skip_next = false;
    for (i, &v) in values.iter().enumerate() {
        if skip_next {
            skip_next = false;
            continue;
        }
        // Judge short excursions against the last accepted reading, including
        // a seed at the start of a new window. Two similar outliers must be
        // skipped together or their internal delta will leak into the bank.
        if let (Some(p), Some(&next)) = (previous, values.get(i + 1)) {
            let high = v.saturating_sub(p) > spike;
            let low = p.saturating_sub(v) > spike;
            if (high && v.saturating_sub(next) > spike) || (low && next.saturating_sub(v) > spike) {
                continue;
            }
            if let Some(&recovery) = values.get(i + 2) {
                let peak = v.min(next);
                let trough = v.max(next);
                let high_pair = peak.saturating_sub(p) > spike
                    && peak.saturating_sub(recovery) > spike
                    && recovery <= p.saturating_add(spike);
                let low_pair = p.saturating_sub(trough) > spike
                    && recovery.saturating_sub(trough) > spike
                    && recovery >= p.saturating_sub(spike);
                if v.abs_diff(next) <= spike as u64 && (high_pair || low_pair) {
                    skip_next = true;
                    continue;
                }
            }
        }
        match previous {
            None => {
                if i + 1 < values.len() && v.saturating_sub(values[i + 1]) > spike {
                    continue;
                }
                if v > 0 {
                    emit(i, v);
                }
                previous = Some(v);
            }
            Some(p) => {
                if v > p {
                    emit(i, v.saturating_sub(p));
                    previous = Some(v);
                } else if v < p && (v <= reset_max || (v as i128) * 2 < p as i128) {
                    previous = Some(v);
                }
            }
        }
    }
}

#[derive(Debug, Default, Clone)]
pub struct FieldGate {
    /// The envelope anchor: an accepted (value, ts). The allowed value at
    /// `now` is `value + ceiling × (now − ts) + burst`.
    anchor: Option<(u32, f64)>,
    /// Keep the original anchor while up to two low readings may still
    /// be stale. Store the first low reading, its time and the run length.
    pending_reset: Option<(u32, f64, u8)>,
}

impl FieldGate {
    pub fn anchor(&self) -> Option<(u32, f64)> {
        self.anchor
    }
    /// Admit or refuse `v` at `now`. Refusal means "strip the field from
    /// this sample"; the anchor is left untouched so a genuinely absurd
    /// stream stays refused (and counted) instead of ratcheting the
    /// envelope up.
    pub fn admit(&mut self, v: u32, now: f64, ceiling: f64, burst: f64) -> bool {
        let Some((mut av, mut ats)) = self.anchor else {
            // First reading of this connection: the baseline. The stored
            // layer judges stale-high openers (`deglitch_walk`); the gate
            // has no context to.
            self.anchor = Some((v, now));
            return true;
        };
        if let Some((pv, pts, count)) = self.pending_reset.take() {
            if (v as f64) <= pv as f64 + ceiling * (now - pts) + burst {
                if count == 1 {
                    self.pending_reset = Some((pv, pts, 2));
                    return true;
                }
                // A third consistent low confirms a new counter series.
                self.anchor = Some((pv, pts));
                (av, ats) = (pv, pts);
            }
        }
        let allowed = av as f64 + ceiling * (now - ats) + burst;
        if v as f64 > allowed {
            return false;
        }
        if v < av {
            // Decreases ALWAYS pass (resets are the storage layer's to
            // judge); a deep one starts the short reset deferral.
            if (v as u64) * 2 < av as u64 {
                self.pending_reset = Some((v, now, 1));
            }
        } else if v == av {
            // Idle counter: keep the envelope tight — without this, an idle
            // hour would grow `allowed` by ceiling × 3600 and blind the gate.
            self.anchor = Some((v, now));
        } else if now - ats >= 60.0 {
            self.anchor = Some((v, now));
        }
        true
    }
}

/// Timed debounce shared by ingestion adapters. Missing/unstable input must not
/// be interpreted as a confirmed running transition by the caller.
pub fn held(held: &mut Option<(bool, f64)>, running: bool, now: f64) -> bool {
    match *held {
        Some((r, since)) if r == running && now >= since => now - since >= SESSION_DEBOUNCE_S,
        _ => {
            *held = Some((running, now));
            false
        }
    }
}

// A tiny Wasm ABI avoids any JS reimplementation and a runtime binding dependency.
// Buffers are allocated/freed by this module; the adapter owns their lifetimes.
#[cfg(target_arch = "wasm32")]
mod wasm {
    use super::*;
    #[no_mangle]
    pub extern "C" fn alloc(len: usize) -> *mut f64 {
        Box::into_raw(vec![0.0; len].into_boxed_slice()) as *mut f64
    }
    #[no_mangle]
    pub unsafe extern "C" fn release(ptr: *mut f64, len: usize) {
        drop(Box::from_raw(std::ptr::slice_from_raw_parts_mut(ptr, len)));
    }
    #[no_mangle]
    pub unsafe extern "C" fn bank(ptr: *mut f64, len: usize, metric: usize, seed: f64) {
        let rows = std::slice::from_raw_parts_mut(ptr, len * 2);
        let values: Vec<i64> = rows[..len].iter().map(|v| *v as i64).collect();
        rows[len..].fill(0.0);
        increments(
            &values,
            METRICS[metric].0,
            10,
            if seed.is_nan() {
                None
            } else {
                Some(seed as i64)
            },
            |i, d| rows[len + i] = d as f64,
        );
    }
    #[no_mangle]
    pub unsafe extern "C" fn gate(ptr: *mut f64, value: u32, now: f64, metric: usize) -> u32 {
        let s = std::slice::from_raw_parts_mut(ptr, 6);
        let mut gate = FieldGate {
            anchor: if s[0] != 0.0 {
                Some((s[1] as u32, s[2]))
            } else {
                None
            },
            pending_reset: if s[3] != 0.0 {
                Some((s[4] as u32, s[5], s[3] as u8))
            } else {
                None
            },
        };
        let accepted = gate.admit(value, now, METRICS[metric].1, METRICS[metric].2);
        if let Some((v, t)) = gate.anchor {
            s[0] = 1.0;
            s[1] = v as f64;
            s[2] = t;
        }
        s[3] = 0.0;
        if let Some((v, t, count)) = gate.pending_reset {
            s[3] = count as f64;
            s[4] = v as f64;
            s[5] = t;
        }
        accepted as u32
    }
    #[no_mangle]
    pub unsafe extern "C" fn debounce(ptr: *mut f64, running: u32, now: f64) -> u32 {
        let s = std::slice::from_raw_parts_mut(ptr, 3);
        let mut state = if s[0] != 0.0 {
            Some((s[1] != 0.0, s[2]))
        } else {
            None
        };
        let confirmed = held(&mut state, running != 0, now);
        if let Some((r, t)) = state {
            s[0] = 1.0;
            s[1] = r as u32 as f64;
            s[2] = t;
        }
        confirmed as u32
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_dips_do_not_suppress_recovery_but_a_real_reset_reanchors() {
        let mut gate = FieldGate::default();
        for (i, value) in [1000, 1005, 100, 101, 1010, 1015, 0, 2, 4]
            .into_iter()
            .enumerate()
        {
            assert!(gate.admit(value, i as f64, 8., 60.), "index {i}");
        }
        assert!(!gate.admit(1016, 9., 8., 60.));
        assert!(gate.admit(6, 10., 8., 60.));
    }

    #[test]
    fn seeded_tail_skips_a_stale_pair_and_credits_the_recovery() {
        let mut accepted = Vec::new();
        increments(&[346, 347, 1891, 1896], 50, 10, Some(1800), |i, delta| {
            accepted.push((i, delta))
        });
        assert_eq!(accepted, [(2, 91), (3, 5)]);
    }
}
