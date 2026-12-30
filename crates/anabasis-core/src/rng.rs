//! The deterministic generator that the choice of a schedule and the walk of `explore` share.

/// Cross-platform deterministic SplitMix64 PRNG keyed by `--seed`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SplitMix64 {
    state: u64,
}

impl SplitMix64 {
    /// Creates a new generator initialized with `seed`.
    pub fn new(seed: u64) -> Self {
        Self { state: seed }
    }

    /// Generates the next pseudo-random `u64`.
    pub fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    /// Generates a uniform `f64` in `[0.0, 1.0)` using the top 53 bits.
    pub fn next_f64(&mut self) -> f64 {
        ((self.next_u64() >> 11) as f64) * (1.0 / ((1u64 << 53) as f64))
    }

    /// Generates a uniform index in `0..upper` without modulo bias.
    pub fn gen_range(&mut self, upper: usize) -> usize {
        assert!(upper > 0, "SplitMix64::gen_range requires upper > 0");
        let u = upper as u64;
        let zone = u64::MAX - (u64::MAX % u);
        loop {
            let v = self.next_u64();
            if v < zone {
                return (v % u) as usize;
            }
        }
    }

    /// Samples an index from `weights` proportionally to positive finite weights.
    /// Falls back to uniform selection if all weights are non-positive.
    pub fn pick_weighted(&mut self, weights: &[f64]) -> usize {
        assert!(
            !weights.is_empty(),
            "pick_weighted requires non-empty slice"
        );
        let total: f64 = weights
            .iter()
            .copied()
            .filter(|w| w.is_finite() && *w > 0.0)
            .sum();
        if !total.is_finite() || total <= 0.0 {
            return self.gen_range(weights.len());
        }
        let target = self.next_f64() * total;
        let mut acc = 0.0;
        let mut last_positive = 0usize;
        for (idx, &w) in weights.iter().enumerate() {
            if w.is_finite() && w > 0.0 {
                last_positive = idx;
                acc += w;
                if target < acc {
                    return idx;
                }
            }
        }
        last_positive
    }
}
