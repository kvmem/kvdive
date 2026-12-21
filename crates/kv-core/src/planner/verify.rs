use crate::types::WindowInfo;
use base64::Engine;
use serde::{Deserialize, Serialize};

pub const GRID_W: usize = 48;
pub const GRID_H: usize = 32;
pub const GRID_LEN: usize = GRID_W * GRID_H;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Verdict {
    Confirmed,
    Unchanged,
    Uncertain,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChangeAssessment {
    pub verdict: Verdict,
    pub signal: String,
    pub changed_cells: usize,
    pub max_delta: u8,
}

#[derive(Debug, Clone, Default)]
pub struct FrameDiff {
    pub valid: bool,
    pub changed_cells: usize,
    pub max_delta: u8,
    pub meaningful: bool,
    pub caret_only: bool,
}

pub fn decode_grid(b64: &str) -> Option<Vec<u8>> {
    let bytes = base64::engine::general_purpose::STANDARD.decode(b64).ok()?;
    if bytes.len() == GRID_LEN {
        Some(bytes)
    } else {
        None
    }
}

/// Compare two 48x32 luma grids and filter isolated <=2x2 caret blinks.
pub fn compare_frame_grid(before_b64: &str, after_b64: &str) -> FrameDiff {
    let (Some(a), Some(b)) = (decode_grid(before_b64), decode_grid(after_b64)) else {
        return FrameDiff::default();
    };
    let mut mask = vec![false; GRID_LEN];
    let mut changed = 0usize;
    let mut max_delta = 0u8;
    let mut min_x = GRID_W;
    let mut max_x = 0usize;
    let mut min_y = GRID_H;
    let mut max_y = 0usize;

    for y in 0..GRID_H {
        for x in 0..GRID_W {
            let i = y * GRID_W + x;
            let d = a[i].abs_diff(b[i]);
            if d > max_delta {
                max_delta = d;
            }
            if d >= 14 {
                mask[i] = true;
                changed += 1;
                min_x = min_x.min(x);
                max_x = max_x.max(x);
                min_y = min_y.min(y);
                max_y = max_y.max(y);
            }
        }
    }
    if changed == 0 {
        return FrameDiff {
            valid: true,
            changed_cells: 0,
            max_delta,
            meaningful: false,
            caret_only: false,
        };
    }
    let span_x = max_x - min_x + 1;
    let span_y = max_y - min_y + 1;
    let caret_only = changed <= 4 && span_x <= 2 && span_y <= 3;
    let meaningful = !caret_only && (changed >= 6 || (changed >= 3 && max_delta >= 28));
    FrameDiff {
        valid: true,
        changed_cells: changed,
        max_delta,
        meaningful,
        caret_only,
    }
}

pub fn assess_change(before: &WindowInfo, after: &WindowInfo) -> ChangeAssessment {
    if before.id != after.id {
        return ChangeAssessment {
            verdict: Verdict::Confirmed,
            signal: "window".into(),
            changed_cells: 0,
            max_delta: 0,
        };
    }
    if before.title != after.title {
        return ChangeAssessment {
            verdict: Verdict::Confirmed,
            signal: "title".into(),
            changed_cells: 0,
            max_delta: 0,
        };
    }
    if let (Some(c1), Some(c2)) = (before.clip_seq, after.clip_seq) {
        if c1 != c2 {
            return ChangeAssessment {
                verdict: Verdict::Confirmed,
                signal: "clipboard".into(),
                changed_cells: 0,
                max_delta: 0,
            };
        }
    }
    if before.control != after.control && before.control.is_some() && after.control.is_some() {
        return ChangeAssessment {
            verdict: Verdict::Confirmed,
            signal: "focus".into(),
            changed_cells: 0,
            max_delta: 0,
        };
    }
    if let (Some(f1), Some(f2)) = (before.frame.as_deref(), after.frame.as_deref()) {
        let diff = compare_frame_grid(f1, f2);
        if diff.valid {
            if diff.meaningful {
                return ChangeAssessment {
                    verdict: Verdict::Confirmed,
                    signal: "visual".into(),
                    changed_cells: diff.changed_cells,
                    max_delta: diff.max_delta,
                };
            }
            return ChangeAssessment {
                verdict: Verdict::Unchanged,
                signal: if diff.caret_only { "caret" } else { "none" }.into(),
                changed_cells: diff.changed_cells,
                max_delta: diff.max_delta,
            };
        }
    }
    ChangeAssessment {
        verdict: Verdict::Uncertain,
        signal: "unavailable".into(),
        changed_cells: 0,
        max_delta: 0,
    }
}

#[derive(Debug, Clone)]
pub struct VerifyBudget {
    limit: usize,
    misses: usize,
}

impl VerifyBudget {
    pub fn new(limit: usize) -> Self {
        Self { limit, misses: 0 }
    }
    pub fn record(&mut self, verdict: Verdict) -> bool {
        if verdict == Verdict::Confirmed {
            self.misses = 0;
            false
        } else {
            self.misses += 1;
            self.misses >= self.limit
        }
    }
    pub fn misses(&self) -> usize {
        self.misses
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encode(buf: &[u8]) -> String {
        base64::engine::general_purpose::STANDARD.encode(buf)
    }

    #[test]
    fn filters_caret_flicker_and_detects_real_visual_change() {
        let base = vec![120u8; GRID_LEN];
        let mut caret = base.clone();
        caret[10 * GRID_W + 10] = 200;
        caret[11 * GRID_W + 10] = 200;
        let d1 = compare_frame_grid(&encode(&base), &encode(&caret));
        assert!(d1.valid);
        assert!(d1.caret_only);
        assert!(!d1.meaningful);

        let mut scrolled = base.clone();
        for i in 0..80 {
            scrolled[i] = 180;
        }
        let d2 = compare_frame_grid(&encode(&base), &encode(&scrolled));
        assert!(d2.valid);
        assert!(d2.meaningful);
        assert_eq!(d2.changed_cells, 80);
    }

    #[test]
    fn budget_trips_after_three_consecutive_misses() {
        let mut b = VerifyBudget::new(3);
        assert!(!b.record(Verdict::Unchanged));
        assert!(!b.record(Verdict::Uncertain));
        assert!(b.record(Verdict::Unchanged));
        assert!(!b.record(Verdict::Confirmed));
        assert_eq!(b.misses(), 0);
    }
}
