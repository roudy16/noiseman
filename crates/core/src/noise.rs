use crate::Kind;

const WHITE_GAIN: f32 = 0.218;
const PINK_GAIN: f32 = 0.0715;
const BLUE_GAIN: f32 = 0.120;
const VIOLET_GAIN: f32 = 0.154;
const BROWN_HZ: f32 = 15.3;
const BROWN_GAIN: f32 = 0.2183;

pub struct Noise {
    rng: u64,
    pink: [f32; 7],
    brown: f32,
    brown_a: f32,
    brown_b: f32,
    prev: f32,
}

impl Noise {
    pub fn new(sample_rate: u32, seed: u64) -> Self {
        let a = (-2.0 * std::f32::consts::PI * BROWN_HZ / sample_rate as f32).exp();
        Noise {
            rng: seed | 1,
            pink: [0.0; 7],
            brown: 0.0,
            brown_a: a,
            brown_b: BROWN_GAIN * (1.0 - a * a).sqrt(),
            prev: 0.0,
        }
    }

    /// Uniform in [-1, 1), from the top 23 bits as the mantissa of a float in [1, 2). Not `bits as f32`: x86's
    /// int-to-float conversion writes only part of its register, so it waits on whatever that register last held; in
    /// an out-of-line `pink_raw` that was the previous sample's whole filter sum, which made pink and blue about 3x
    /// slower (12 ns/sample instead of 4 on an i9-11980HK, on Windows and Linux alike).
    fn white(&mut self) -> f32 {
        self.rng ^= self.rng << 13;
        self.rng ^= self.rng >> 7;
        self.rng ^= self.rng << 17;
        f32::from_bits(0x3f80_0000 | (self.rng >> 41) as u32) * 2.0 - 3.0
    }

    // Paul Kellet's "refined" pink filter. Always inlined: pink and blue both call it, so `opt-level = "s"` keeps it
    // out of line, and the call (state through memory, xmm6/xmm7 saved on Windows) costs about 0.7 ns/sample of ~4.
    #[inline(always)]
    fn pink_raw(&mut self) -> f32 {
        let w = self.white();
        let b = &mut self.pink;
        b[0] = 0.99886 * b[0] + w * 0.0555179;
        b[1] = 0.99332 * b[1] + w * 0.0750759;
        b[2] = 0.96900 * b[2] + w * 0.153852;
        b[3] = 0.86650 * b[3] + w * 0.3104856;
        b[4] = 0.55000 * b[4] + w * 0.5329522;
        b[5] = -0.7616 * b[5] - w * 0.0168980;
        let p = b[0] + b[1] + b[2] + b[3] + b[4] + b[5] + b[6] + w * 0.5362;
        b[6] = w * 0.115926;
        p
    }

    fn diff(&mut self, x: f32) -> f32 {
        let d = x - self.prev;
        self.prev = x;
        d
    }

    pub fn next(&mut self, kind: Kind) -> f32 {
        self.sample(kind)
    }

    /// `next`, always inlined, so `Voice::fill`'s loop over one constant kind compiles to that generator alone.
    #[inline(always)]
    pub(crate) fn sample(&mut self, kind: Kind) -> f32 {
        let s = match kind {
            Kind::White => self.white() * WHITE_GAIN,
            Kind::Pink => self.pink_raw() * PINK_GAIN,
            Kind::Brown => {
                let w = self.white();
                self.brown = self.brown_a * self.brown + self.brown_b * w;
                self.brown
            }
            Kind::Blue => {
                let p = self.pink_raw();
                self.diff(p) * BLUE_GAIN
            }
            Kind::Violet => {
                let w = self.white();
                self.diff(w) * VIOLET_GAIN
            }
        };
        s.clamp(-1.0, 1.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn level_and_bounds() {
        const SR: u32 = 48_000;
        for kind in Kind::ALL {
            let mut n = Noise::new(SR, 0x9E37_79B9_7F4A_7C15);
            let (mut sum, mut sq) = (0.0f64, 0.0f64);
            let len = SR as usize * 10;
            for _ in 0..len {
                let s = n.next(kind);
                assert!(s.is_finite() && (-1.0..=1.0).contains(&s), "{kind:?}: {s}");
                sum += s as f64;
                sq += (s as f64).powi(2);
            }
            let mean = sum / len as f64;
            let db = 10.0 * (sq / len as f64).log10();
            let mean_bound = if kind == Kind::Brown { 0.03 } else { 0.01 };
            assert!((db + 18.0).abs() <= 1.5, "{kind:?}: {db:.2} dBFS");
            assert!(mean.abs() < mean_bound, "{kind:?}: mean {mean}");
        }
    }

    /// The colour itself: power at 500 Hz against 4 kHz, three octaves up, averaged over Hann-windowed 10 ms blocks.
    #[test]
    fn spectral_slope() {
        const SR: usize = 48_000;
        const BLOCK: usize = 480;
        const BLOCKS: usize = 4_000;
        let basis = |hz: f64| -> Vec<(f64, f64)> {
            let turn = |i: usize, f: f64| std::f64::consts::TAU * f * i as f64;
            let window = |i| 0.5 - 0.5 * turn(i, 1.0 / BLOCK as f64).cos();
            (0..BLOCK)
                .map(|i| turn(i, hz / SR as f64).sin_cos())
                .enumerate()
                .map(|(i, (s, c))| (s * window(i), c * window(i)))
                .collect()
        };
        let bases = [basis(500.0), basis(4_000.0)];
        for (kind, want) in
            [(Kind::Brown, -6.0), (Kind::Pink, -3.0), (Kind::White, 0.0), (Kind::Blue, 3.0), (Kind::Violet, 6.0)]
        {
            let mut n = Noise::new(SR as u32, 0x9E37_79B9_7F4A_7C15);
            let mut power = [0.0f64; 2];
            for _ in 0..BLOCKS {
                let block: [f64; BLOCK] = std::array::from_fn(|_| n.next(kind) as f64);
                for (p, basis) in power.iter_mut().zip(&bases) {
                    let (re, im) =
                        block.iter().zip(basis).fold((0.0, 0.0), |(a, b), (x, (s, c))| (a + x * s, b + x * c));
                    *p += re * re + im * im;
                }
            }
            let slope = 10.0 * (power[1] / power[0]).log10() / 3.0;
            assert!((slope - want).abs() <= 0.5, "{kind:?}: {slope:.2} dB/octave, not {want}");
        }
    }
}
