//! Linear-interpolation sample-rate converter.
//!
//! Voice quality is fine with linear interpolation and it is stateful across
//! calls, so partial input buffers are handled correctly.

/// Converts f32 mono audio between fixed sample rates, keeping state across
/// `process` calls.
pub struct Resampler {
    from: u32,
    to: u32,
    /// Fractional position between `prev` and the next input sample.
    pos: f64,
    prev: f32,
}

impl Resampler {
    pub fn new(from: u32, to: u32) -> Self {
        Self {
            from: from.max(1),
            to: to.max(1),
            pos: 0.0,
            prev: 0.0,
        }
    }

    pub fn ratio(&self) -> f64 {
        self.from as f64 / self.to as f64
    }

    /// Resample one mono block. Output length is approximately
    /// `input.len() * to / from` (streaming, so it may differ by a sample).
    pub fn process(&mut self, input: &[f32]) -> Vec<f32> {
        if self.from == self.to {
            return input.to_vec();
        }
        let step = self.ratio();
        let mut out = Vec::with_capacity((input.len() as f64 / step) as usize + 2);

        if input.is_empty() {
            return out;
        }

        // Walk the virtual input timeline: positions are expressed in input
        // samples; `pos` can be fractional and carries across calls.
        let mut p = self.pos;
        while p < input.len() as f64 {
            let i = p.floor() as usize;
            let frac = (p - i as f64) as f32;
            let s0 = if i == 0 { self.prev } else { input[i - 1] };
            let s1 = input[i];
            out.push(s0 + (s1 - s0) * frac);
            p += step;
        }
        self.pos = p - input.len() as f64;
        self.prev = *input.last().expect("checked non-empty");
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn passthrough_when_rates_match() {
        let mut r = Resampler::new(48000, 48000);
        let input = vec![0.5f32; 960];
        assert_eq!(r.process(&input), input);
    }

    #[test]
    fn downsampling_produces_fewer_samples() {
        let mut r = Resampler::new(48000, 16000);
        let out = r.process(&vec![0.25f32; 4800]);
        assert!((out.len() as i64 - 1600).abs() <= 2);
    }

    #[test]
    fn streaming_state_is_continuous() {
        // Two half blocks should produce (almost) exactly one full block.
        let mut r = Resampler::new(44100, 48000);
        let a = r.process(&vec![0.1f32; 441]);
        let b = r.process(&vec![0.1f32; 441]);
        assert!((a.len() + b.len() - 480).abs() <= 2);
    }
}
