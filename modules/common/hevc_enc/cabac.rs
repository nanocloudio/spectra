//! The arithmetic encoder and context modelling [spec r03 §8.1, §8.2]
//! (H.265 9.3.2.2, 9.3.4.3 inverted, the informative encoder of 9.3.5), and
//! the half-bit counter of the decision layer [spec r03 §9.1, D-26].

use super::bits::{BitWriter, ByteSink};
use super::tables::{INIT_VALUES, INIT_VALUES_P, NUM_CTX, RLPS, TLPS};

/// Where the syntax writers send bins: the arithmetic encoder, or a
/// counter of half bits.
pub trait Bins {
    /// A regular (context-coded) bin with flat context index `ctx`.
    fn regular(&mut self, ctx: usize, b: u32);
    /// A bypass bin.
    fn bypass(&mut self, b: u32);
    /// `n` bypass bins: the low `n` bits of `v`, most significant first.
    fn bypass_bits(&mut self, v: u32, n: u32) {
        let mut i = n;
        while i > 0 {
            i -= 1;
            self.bypass((v >> i) & 1);
        }
    }
}

/// One context variable: probability state and most probable symbol.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Ctx {
    pub s: u8,
    pub mps: u8,
}

/// Context initialisation [spec r03 §8.2] for an 8-bit `initValue` at
/// `SliceQpY = qp`; returns `(state, mps)`.
pub fn init_ctx(init_value: u8, qp: i32) -> Ctx {
    let m = (init_value as i32 >> 4) * 5 - 45;
    let n = ((init_value as i32 & 15) << 3) - 16;
    let q = qp.clamp_lo_hi(0, 51);
    let pre = (((m * q) >> 4) + n).clamp_lo_hi(1, 126);
    if pre <= 63 {
        Ctx {
            s: (63 - pre) as u8,
            mps: 0,
        }
    } else {
        Ctx {
            s: (pre - 64) as u8,
            mps: 1,
        }
    }
}

/// `clip(lo, hi, v)` without `Ord::clamp` (whose inverted-range panic is a
/// PIC hazard).
pub trait ClampLoHi {
    fn clamp_lo_hi(self, lo: Self, hi: Self) -> Self;
}

impl ClampLoHi for i32 {
    #[inline]
    fn clamp_lo_hi(self, lo: i32, hi: i32) -> i32 {
        if self < lo {
            lo
        } else if self > hi {
            hi
        } else {
            self
        }
    }
}

/// Every context of the slice, initialised at `qp` with initType 0 (I
/// slices) or 1 (P slices, `p`) [spec r03 §8.2, §8.5].
pub fn init_contexts(qp: i32, p: bool) -> [Ctx; NUM_CTX] {
    let table = if p { &INIT_VALUES_P } else { &INIT_VALUES };
    let mut c = [Ctx::default(); NUM_CTX];
    for (i, v) in table.iter().enumerate() {
        c[i] = init_ctx(*v, qp);
    }
    c
}

/// The arithmetic encoding engine [spec r03 §8.1].
pub struct Cabac<S: ByteSink> {
    pub w: BitWriter<S>,
    pub ctx: [Ctx; NUM_CTX],
    low: u32,
    range: u32,
    first: bool,
    outstanding: u32,
}

impl<S: ByteSink> Cabac<S> {
    /// §8.1.1, with the contexts of `qp` (§8.2): initType 1 for a P slice.
    pub fn new(w: BitWriter<S>, qp: i32, p: bool) -> Self {
        Self {
            w,
            ctx: init_contexts(qp, p),
            low: 0,
            range: 510,
            first: true,
            outstanding: 0,
        }
    }

    /// Resume with saved state (the slice is written one CTU per step).
    pub fn resume(w: BitWriter<S>, st: &CabacState) -> Self {
        Self {
            w,
            ctx: st.ctx,
            low: st.low,
            range: st.range,
            first: st.first,
            outstanding: st.outstanding,
        }
    }

    /// The engine's state, without the writer.
    pub fn state(&self) -> CabacState {
        CabacState {
            ctx: self.ctx,
            low: self.low,
            range: self.range,
            first: self.first,
            outstanding: self.outstanding,
        }
    }

    #[inline]
    fn put_bit(&mut self, v: u32) {
        if self.first {
            self.first = false;
        } else {
            self.w.bit(v);
        }
        while self.outstanding > 0 {
            self.w.bit(1 - v);
            self.outstanding -= 1;
        }
    }

    #[inline]
    fn renorm(&mut self) {
        while self.range < 256 {
            if self.low < 256 {
                self.put_bit(0);
            } else if self.low >= 512 {
                self.low -= 512;
                self.put_bit(1);
            } else {
                self.low -= 256;
                self.outstanding += 1;
            }
            self.range <<= 1;
            self.low <<= 1;
        }
    }

    /// §8.1.4: a terminate bin; `1` flushes, and the last bit written is
    /// the `rbsp_stop_one_bit` (§6.3).
    pub fn terminate(&mut self, b: u32) {
        self.range -= 2;
        if b == 0 {
            self.renorm();
        } else {
            self.low += self.range;
            self.range = 2;
            self.renorm();
            self.put_bit((self.low >> 9) & 1);
            self.w.put(((self.low >> 7) & 3) | 1, 2);
        }
    }
}

impl<S: ByteSink> Bins for Cabac<S> {
    /// §8.1.2.
    #[inline]
    fn regular(&mut self, ctx: usize, b: u32) {
        let c = &mut self.ctx[ctx];
        let lps = RLPS[c.s as usize][((self.range >> 6) & 3) as usize] as u32;
        self.range -= lps;
        if b != c.mps as u32 {
            self.low += self.range;
            self.range = lps;
            if c.s == 0 {
                c.mps = 1 - c.mps;
            }
            c.s = TLPS[c.s as usize];
        } else if c.s < 62 {
            c.s += 1;
        }
        self.renorm();
    }

    /// §8.1.3.
    #[inline]
    fn bypass(&mut self, b: u32) {
        self.low <<= 1;
        if b != 0 {
            self.low += self.range;
        }
        if self.low >= 1024 {
            self.put_bit(1);
            self.low -= 1024;
        } else if self.low < 512 {
            self.put_bit(0);
        } else {
            self.low -= 512;
            self.outstanding += 1;
        }
    }
}

/// The engine's state between steps.
#[derive(Clone, Copy, Debug)]
pub struct CabacState {
    pub ctx: [Ctx; NUM_CTX],
    pub low: u32,
    pub range: u32,
    pub first: bool,
    pub outstanding: u32,
}

impl Default for CabacState {
    fn default() -> Self {
        Self {
            ctx: [Ctx::default(); NUM_CTX],
            low: 0,
            range: 510,
            first: true,
            outstanding: 0,
        }
    }
}

/// Half bits of a syntax fragment [spec r03 §9.1, D-26]: each regular bin
/// 1, each bypass bin 2, no arithmetic coding and no context state.
#[derive(Clone, Copy, Debug, Default)]
pub struct HalfBits(pub u32);

impl Bins for HalfBits {
    #[inline]
    fn regular(&mut self, _ctx: usize, _b: u32) {
        self.0 += 1;
    }

    #[inline]
    fn bypass(&mut self, _b: u32) {
        self.0 += 2;
    }

    #[inline]
    fn bypass_bits(&mut self, _v: u32, n: u32) {
        self.0 += 2 * n;
    }
}
