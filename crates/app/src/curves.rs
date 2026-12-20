//! Frequency-response math for the EQ / crossover graph.
//!
//! Magnitudes only, summed in dB (as the vendor client does, see
//! docs/device-model.md section 6). PEQ bands use real RBJ biquads evaluated
//! at fs = 48 kHz; crossovers use the exact Butterworth / Linkwitz-Riley
//! magnitude formulas and the vendor's Bessel approximation.

use std::f64::consts::PI;

use dspctl_proto::key::filter;

/// Sample rate of the SBD44 DSP.
pub const FS: f64 = 48_000.0;

/// ALLDSP bell Q is wider than RBJ: the user measured on this device that a
/// device bell with Q = 1.4·q behaves like an RBJ peaking filter with Q = q.
/// Bells are therefore drawn with `Q_rbj = Q_device / BELL_Q_FACTOR`.
pub const BELL_Q_FACTOR: f64 = 1.4;

/// Lowest value the graph draws (dB).
pub const FLOOR_DB: f64 = -60.0;

pub const F_MIN: f64 = 20.0;
pub const F_MAX: f64 = 20_000.0;

/// Log-spaced frequency grid from 20 Hz to 20 kHz.
pub fn log_grid(points: usize) -> Vec<f64> {
    let n = points.max(2);
    (0..n)
        .map(|i| F_MIN * (F_MAX / F_MIN).powf(i as f64 / (n - 1) as f64))
        .collect()
}

/// Position of `f` on the log axis, 0 at 20 Hz and 1 at 20 kHz.
pub fn freq_to_frac(f: f64) -> f64 {
    ((f.max(1.0) / F_MIN).ln() / (F_MAX / F_MIN).ln()).clamp(0.0, 1.0)
}

pub fn frac_to_freq(x: f64) -> f64 {
    F_MIN * (F_MAX / F_MIN).powf(x.clamp(0.0, 1.0))
}

/// Normalised biquad coefficients (a0 = 1).
#[derive(Debug, Clone, Copy)]
struct Biquad {
    b0: f64,
    b1: f64,
    b2: f64,
    a1: f64,
    a2: f64,
}

impl Biquad {
    fn new(b0: f64, b1: f64, b2: f64, a0: f64, a1: f64, a2: f64) -> Self {
        Self {
            b0: b0 / a0,
            b1: b1 / a0,
            b2: b2 / a0,
            a1: a1 / a0,
            a2: a2 / a0,
        }
    }

    /// |H(e^jw)| in dB at frequency `f`.
    fn mag_db(&self, f: f64) -> f64 {
        let w = 2.0 * PI * f / FS;
        let (c1, s1) = (w.cos(), w.sin());
        let (c2, s2) = ((2.0 * w).cos(), (2.0 * w).sin());
        // z^-1 = e^-jw
        let nr = self.b0 + self.b1 * c1 + self.b2 * c2;
        let ni = -self.b1 * s1 - self.b2 * s2;
        let dr = 1.0 + self.a1 * c1 + self.a2 * c2;
        let di = -self.a1 * s1 - self.a2 * s2;
        let num = nr * nr + ni * ni;
        let den = dr * dr + di * di;
        if num <= 0.0 || den <= 0.0 {
            return FLOOR_DB;
        }
        (10.0 * (num / den).log10()).max(FLOOR_DB)
    }
}

/// RBJ cookbook designs.
mod rbj {
    use super::*;

    fn w0(f0: f64) -> f64 {
        2.0 * PI * f0.clamp(1.0, FS * 0.49) / FS
    }

    pub fn peaking(f0: f64, q: f64, gain_db: f64) -> Biquad {
        let a = 10f64.powf(gain_db / 40.0);
        let w = w0(f0);
        let alpha = w.sin() / (2.0 * q.max(0.01));
        let c = w.cos();
        Biquad::new(
            1.0 + alpha * a,
            -2.0 * c,
            1.0 - alpha * a,
            1.0 + alpha / a,
            -2.0 * c,
            1.0 - alpha / a,
        )
    }

    pub fn notch(f0: f64, q: f64) -> Biquad {
        let w = w0(f0);
        let alpha = w.sin() / (2.0 * q.max(0.01));
        let c = w.cos();
        Biquad::new(1.0, -2.0 * c, 1.0, 1.0 + alpha, -2.0 * c, 1.0 - alpha)
    }

    /// Band-pass with 0 dB peak gain.
    pub fn band_pass(f0: f64, q: f64) -> Biquad {
        let w = w0(f0);
        let alpha = w.sin() / (2.0 * q.max(0.01));
        let c = w.cos();
        Biquad::new(alpha, 0.0, -alpha, 1.0 + alpha, -2.0 * c, 1.0 - alpha)
    }

    pub fn low_pass(f0: f64, q: f64) -> Biquad {
        let w = w0(f0);
        let alpha = w.sin() / (2.0 * q.max(0.01));
        let c = w.cos();
        Biquad::new(
            (1.0 - c) / 2.0,
            1.0 - c,
            (1.0 - c) / 2.0,
            1.0 + alpha,
            -2.0 * c,
            1.0 - alpha,
        )
    }

    pub fn high_pass(f0: f64, q: f64) -> Biquad {
        let w = w0(f0);
        let alpha = w.sin() / (2.0 * q.max(0.01));
        let c = w.cos();
        Biquad::new(
            (1.0 + c) / 2.0,
            -(1.0 + c),
            (1.0 + c) / 2.0,
            1.0 + alpha,
            -2.0 * c,
            1.0 - alpha,
        )
    }

    /// Shelf with slope parameter `s` (0 < s <= 1; 1 = steepest without overshoot).
    pub fn shelf(f0: f64, s: f64, gain_db: f64, high: bool) -> Biquad {
        let a = 10f64.powf(gain_db / 40.0);
        let w = w0(f0);
        let (c, sn) = (w.cos(), w.sin());
        let s = s.clamp(0.05, 1.0);
        let alpha = sn / 2.0 * ((a + 1.0 / a) * (1.0 / s - 1.0) + 2.0).max(0.0).sqrt();
        let k = 2.0 * a.sqrt() * alpha;
        if high {
            Biquad::new(
                a * ((a + 1.0) + (a - 1.0) * c + k),
                -2.0 * a * ((a - 1.0) + (a + 1.0) * c),
                a * ((a + 1.0) + (a - 1.0) * c - k),
                (a + 1.0) - (a - 1.0) * c + k,
                2.0 * ((a - 1.0) - (a + 1.0) * c),
                (a + 1.0) - (a - 1.0) * c - k,
            )
        } else {
            Biquad::new(
                a * ((a + 1.0) - (a - 1.0) * c + k),
                2.0 * a * ((a - 1.0) - (a + 1.0) * c),
                a * ((a + 1.0) - (a - 1.0) * c - k),
                (a + 1.0) + (a - 1.0) * c + k,
                -2.0 * ((a - 1.0) + (a + 1.0) * c),
                (a + 1.0) + (a - 1.0) * c - k,
            )
        }
    }
}

/// One PEQ band as stored on the unit (engineering values).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Band {
    pub kind: u8,
    pub freq: f64,
    /// Device Q (raw / 10).
    pub q: f64,
    pub gain_db: f64,
    pub on: bool,
}

/// Shelf "Q" is a slope parameter on this device: the stored value is shown
/// as `30 / Q` dB/oct (device-model section 3.3). Map it onto the RBJ shelf
/// slope `S`, where S = 1 is the steepest monotonic shelf (about 12 dB/oct at
/// the midpoint for large gains): S = slope / 10, clamped to 0.1..1.
pub fn shelf_slope_s(device_q: f64) -> f64 {
    let slope = 30.0 / device_q.max(0.1);
    (slope / 10.0).clamp(0.1, 1.0)
}

/// Shelf slope in dB/oct as the vendor UI displays it.
pub fn shelf_slope_db_oct(device_q: f64) -> f64 {
    30.0 / device_q.max(0.1)
}

/// Bandwidth in octaves for a (RBJ) Q.
pub fn q_to_octaves(q: f64) -> f64 {
    2.0 / std::f64::consts::LN_2 * (1.0 / (2.0 * q.max(0.01))).asinh()
}

/// Whether gain is meaningful for this PEQ type (the vendor suppresses gain
/// writes for notch, all-pass, high-pass and low-pass).
pub fn type_has_gain(kind: u8) -> bool {
    matches!(kind, filter::BELL | filter::LOW_SHELF | filter::HIGH_SHELF)
}

impl Band {
    fn biquad(&self) -> Option<Biquad> {
        let f = self.freq;
        Some(match self.kind {
            filter::BELL => rbj::peaking(f, self.q / BELL_Q_FACTOR, self.gain_db),
            // The vendor shows notch Q x10 ("10..80"): draw with that Q.
            filter::NOTCH => rbj::notch(f, (self.q * 10.0).clamp(0.5, 250.0)),
            filter::ALLPASS => return None,
            filter::LOW_SHELF => rbj::shelf(f, shelf_slope_s(self.q), self.gain_db, false),
            filter::HIGH_SHELF => rbj::shelf(f, shelf_slope_s(self.q), self.gain_db, true),
            filter::BAND_PASS => rbj::band_pass(f, self.q),
            // The vendor shows PEQ HP/LP Q /10 ("0.5..2.0").
            filter::HIGH_PASS => rbj::high_pass(f, (self.q / 10.0).clamp(0.5, 2.0)),
            filter::LOW_PASS => rbj::low_pass(f, (self.q / 10.0).clamp(0.5, 2.0)),
            _ => return None,
        })
    }

    /// Magnitude in dB at `f` (0 when off).
    pub fn mag_db(&self, f: f64) -> f64 {
        if !self.on {
            return 0.0;
        }
        self.biquad().map(|b| b.mag_db(f)).unwrap_or(0.0)
    }
}

/// Crossover filter (struct 3/4).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Xover {
    pub high_pass: bool,
    /// Slope code: family << 4 | (order - 1).
    pub code: u8,
    pub freq: f64,
    pub on: bool,
}

impl Xover {
    pub fn order(&self) -> u32 {
        u32::from(self.code & 0x0f) + 1
    }

    /// Effective: on and not parked at the "off" end stop.
    pub fn active(&self) -> bool {
        self.on
            && if self.high_pass {
                self.freq > 19.0
            } else {
                self.freq < 20001.0
            }
    }

    pub fn mag_db(&self, f: f64) -> f64 {
        if !self.active() {
            return 0.0;
        }
        let x = if self.high_pass {
            self.freq / f
        } else {
            f / self.freq
        };
        let n = f64::from(self.order());
        let db = match self.code >> 4 {
            // Butterworth: exact, -3 dB at fc.
            0 => -10.0 * (1.0 + x.powf(2.0 * n)).log10(),
            // Linkwitz-Riley: exact, -6 dB at fc.
            2 => -20.0 * (1.0 + x.powf(n)).log10(),
            // Bessel: the vendor's approximation (device-model section 6).
            _ => {
                let q = 0.769 * 0.866f64.powf(n);
                let qp = 1.0 / (4.0 * q * q);
                -8.7 * qp * (1.0 + x.powf(n / qp)).ln()
            }
        };
        db.max(FLOOR_DB)
    }
}

/// Response of one channel.
#[derive(Debug, Clone, Default)]
pub struct Channel {
    pub bands: Vec<Band>,
    pub hpf: Option<Xover>,
    pub lpf: Option<Xover>,
}

impl Channel {
    pub fn total_db(&self, f: f64) -> f64 {
        let mut db: f64 = self.bands.iter().map(|b| b.mag_db(f)).sum();
        if let Some(h) = &self.hpf {
            db += h.mag_db(f);
        }
        if let Some(l) = &self.lpf {
            db += l.mag_db(f);
        }
        db.max(FLOOR_DB)
    }

    pub fn xover_db(&self, f: f64) -> f64 {
        self.hpf.map(|h| h.mag_db(f)).unwrap_or(0.0) + self.lpf.map(|l| l.mag_db(f)).unwrap_or(0.0)
    }
}

/// Vertical range of the graph.
#[derive(Debug, Clone, Copy)]
pub struct View {
    pub top_db: f64,
    pub bottom_db: f64,
    /// Path coordinate space (viewbox) width/height.
    pub w: f64,
    pub h: f64,
}

impl Default for View {
    fn default() -> Self {
        Self {
            top_db: 18.0,
            bottom_db: -30.0,
            w: 1000.0,
            h: 1000.0,
        }
    }
}

impl View {
    pub fn db_to_frac(&self, db: f64) -> f64 {
        ((self.top_db - db) / (self.top_db - self.bottom_db)).clamp(0.0, 1.0)
    }

    pub fn frac_to_db(&self, y: f64) -> f64 {
        self.top_db - y.clamp(0.0, 1.0) * (self.top_db - self.bottom_db)
    }

    /// SVG path ("M x y L ...") of `f(freq)` over `points` log-spaced points,
    /// in the viewbox `0 0 w h`.
    pub fn svg_path(&self, points: usize, f: impl Fn(f64) -> f64) -> String {
        use std::fmt::Write;
        let mut s = String::with_capacity(points * 16);
        for (i, freq) in log_grid(points).into_iter().enumerate() {
            let x = freq_to_frac(freq) * self.w;
            // Allow drawing a little outside so clipped curves leave the frame.
            let db = f(freq).clamp(self.bottom_db - 6.0, self.top_db + 6.0);
            let y = (self.top_db - db) / (self.top_db - self.bottom_db) * self.h;
            let _ = write!(s, "{}{x:.1} {y:.1} ", if i == 0 { "M " } else { "L " });
        }
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bell(f: f64, q: f64, g: f64) -> Band {
        Band {
            kind: filter::BELL,
            freq: f,
            q,
            gain_db: g,
            on: true,
        }
    }

    #[test]
    fn bell_peak_equals_gain_at_f0() {
        for (f0, g) in [(100.0, 6.0), (1000.0, -9.0), (8000.0, 12.0)] {
            let b = bell(f0, 1.4, g);
            assert!((b.mag_db(f0) - g).abs() < 0.01, "{f0} {}", b.mag_db(f0));
            assert!(b.mag_db(f0 * 8.0).abs() < g.abs());
        }
    }

    #[test]
    fn bell_q_calibration() {
        // Device Q 1.4 must look like RBJ Q 1.0.
        let dev = bell(1000.0, 1.4, 6.0);
        let reference = rbj::peaking(1000.0, 1.0, 6.0);
        for f in [250.0, 500.0, 707.0, 1414.0, 2000.0, 4000.0] {
            assert!((dev.mag_db(f) - reference.mag_db(f)).abs() < 1e-9);
        }
    }

    #[test]
    fn bell_off_is_flat() {
        let mut b = bell(1000.0, 1.0, 12.0);
        b.on = false;
        assert_eq!(b.mag_db(1000.0), 0.0);
    }

    #[test]
    fn notch_is_deep_at_f0() {
        let b = Band {
            kind: filter::NOTCH,
            freq: 1000.0,
            q: 3.0,
            gain_db: 0.0,
            on: true,
        };
        assert!(b.mag_db(1000.0) < -40.0);
        assert!(b.mag_db(2000.0).abs() < 0.5);
    }

    #[test]
    fn shelves_reach_gain() {
        let lo = Band {
            kind: filter::LOW_SHELF,
            freq: 200.0,
            q: 3.0,
            gain_db: 6.0,
            on: true,
        };
        assert!((lo.mag_db(20.0) - 6.0).abs() < 0.3);
        assert!(lo.mag_db(10_000.0).abs() < 0.1);
        assert!((lo.mag_db(200.0) - 3.0).abs() < 0.2);
        let hi = Band {
            kind: filter::HIGH_SHELF,
            freq: 4000.0,
            q: 3.0,
            gain_db: -6.0,
            on: true,
        };
        assert!((hi.mag_db(19_000.0) + 6.0).abs() < 0.5);
        assert!(hi.mag_db(50.0).abs() < 0.1);
    }

    #[test]
    fn band_pass_peaks_at_zero() {
        let b = Band {
            kind: filter::BAND_PASS,
            freq: 1000.0,
            q: 2.0,
            gain_db: 0.0,
            on: true,
        };
        assert!(b.mag_db(1000.0).abs() < 0.01);
        assert!(b.mag_db(100.0) < -12.0);
    }

    #[test]
    fn peq_hp_lp() {
        // Stored Q 7.1 -> shown 0.71: Butterworth-like, -3 dB at f0.
        let hp = Band {
            kind: filter::HIGH_PASS,
            freq: 100.0,
            q: 7.07,
            gain_db: 0.0,
            on: true,
        };
        assert!((hp.mag_db(100.0) + 3.0).abs() < 0.1);
        let lp = Band {
            kind: filter::LOW_PASS,
            freq: 1000.0,
            q: 7.07,
            gain_db: 0.0,
            on: true,
        };
        assert!((lp.mag_db(1000.0) + 3.0).abs() < 0.1);
        assert!(lp.mag_db(4000.0) < -20.0);
    }

    #[test]
    fn allpass_is_flat() {
        let b = Band {
            kind: filter::ALLPASS,
            freq: 1000.0,
            q: 1.0,
            gain_db: 6.0,
            on: true,
        };
        assert_eq!(b.mag_db(1000.0), 0.0);
    }

    #[test]
    fn linkwitz_riley_minus_6_at_fc() {
        for code in [0x21, 0x23, 0x27] {
            let x = Xover {
                high_pass: true,
                code,
                freq: 100.0,
                on: true,
            };
            assert!((x.mag_db(100.0) + 6.02).abs() < 0.01, "{code:#x}");
            let x = Xover {
                high_pass: false,
                code,
                freq: 100.0,
                on: true,
            };
            assert!((x.mag_db(100.0) + 6.02).abs() < 0.01);
        }
    }

    #[test]
    fn butterworth_minus_3_at_fc_and_slope() {
        for code in [0x00, 0x01, 0x02, 0x03] {
            let x = Xover {
                high_pass: false,
                code,
                freq: 1000.0,
                on: true,
            };
            assert!((x.mag_db(1000.0) + 3.01).abs() < 0.01);
            // Asymptotic slope: 6 dB/oct per order.
            let n = f64::from(x.order());
            // Measure above the knee but before the -60 dB plot floor.
            let (a, b) = if n < 3.0 {
                (8000.0, 16000.0)
            } else {
                (2000.0, 4000.0)
            };
            let slope = x.mag_db(a) - x.mag_db(b);
            assert!((slope - 6.02 * n).abs() < 0.2, "{code:#x} {slope}");
        }
        let lr24 = Xover {
            high_pass: true,
            code: 0x23,
            freq: 100.0,
            on: true,
        };
        let slope = lr24.mag_db(50.0) - lr24.mag_db(25.0);
        assert!((slope - 24.08).abs() < 0.6, "{slope}");
    }

    #[test]
    fn bessel_is_gentler_than_butterworth_near_fc() {
        let bes = Xover {
            high_pass: false,
            code: 0x13,
            freq: 1000.0,
            on: true,
        };
        let bw = Xover {
            high_pass: false,
            code: 0x03,
            freq: 1000.0,
            on: true,
        };
        assert!(bes.mag_db(1000.0) < 0.0);
        assert!(bes.mag_db(500.0) < bw.mag_db(500.0));
    }

    #[test]
    fn xover_off_end_stops() {
        assert_eq!(
            Xover {
                high_pass: true,
                code: 3,
                freq: 19.0,
                on: true
            }
            .mag_db(20.0),
            0.0
        );
        assert_eq!(
            Xover {
                high_pass: false,
                code: 3,
                freq: 20001.0,
                on: true
            }
            .mag_db(20000.0),
            0.0
        );
        assert_eq!(
            Xover {
                high_pass: true,
                code: 3,
                freq: 100.0,
                on: false
            }
            .mag_db(50.0),
            0.0
        );
    }

    #[test]
    fn total_sums() {
        let ch = Channel {
            bands: vec![bell(1000.0, 1.4, 6.0), bell(1000.0, 1.4, 3.0)],
            hpf: Some(Xover {
                high_pass: true,
                code: 0x23,
                freq: 1000.0,
                on: true,
            }),
            lpf: None,
        };
        assert!((ch.total_db(1000.0) - (9.0 - 6.02)).abs() < 0.02);
    }

    #[test]
    fn grid_and_path() {
        let g = log_grid(3);
        assert!((g[0] - 20.0).abs() < 1e-9 && (g[2] - 20000.0).abs() < 1e-6);
        assert!((freq_to_frac(frac_to_freq(0.37)) - 0.37).abs() < 1e-12);
        let v = View::default();
        let p = v.svg_path(4, |_| 0.0);
        assert!(p.starts_with("M 0.0 375.0 L"));
        assert!((v.frac_to_db(v.db_to_frac(-7.5)) + 7.5).abs() < 1e-9);
    }

    #[test]
    fn octaves() {
        assert!((q_to_octaves(1.414) - 1.0).abs() < 0.01);
    }
}
