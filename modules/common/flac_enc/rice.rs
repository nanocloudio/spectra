//! Residual coding decisions [spec r01 §10]: partition orders (§10.1), the
//! exact Rice cost table (§10.3), the partition cost with its escape
//! (§10.4) and the order and method choice (§10.5).
//!
//! The table holds, for each partition at the finest order `P*`, the sums
//! `S(k) = Σ (u >> k)` for `k = 0 … Kc`, the residual count `n` and the
//! largest folded residual `U`, in a row of `KM + 3` words (`S(0 … KM)`,
//! `n`, `U`). Coarser orders merge rows in place.

use super::lpc::bitlen;

/// Largest 4-bit Rice parameter; 15 is the escape [spec r01 §10.2].
pub const K_MAX_4: u32 = 14;
/// Largest 5-bit Rice parameter; 31 is the escape [spec r01 §10.2].
pub const K_MAX_5: u32 = 30;
/// Bits of the escape's width field [spec r01 §10.4; RFC 9639 §9.2.7.1].
const ESCAPE_WIDTH_BITS: u64 = 5;
/// The widest escaped residual allowed [spec r01 §10.4].
const ESCAPE_WIDTH_MAX: u32 = 31;
/// Method (2) and partition order (4) fields [spec r01 §10.5; RFC 9639
/// §9.2.7].
pub const RESIDUAL_HEADER_BITS: u64 = 6;
/// Partition parameter marker for an escaped partition (its width in the
/// low bits); a Rice parameter is below it.
pub const ESCAPED: u8 = 0x80;
/// The most partitions at any order the presets allow (`Pmax ≤ 8`)
/// [spec r01 §11, §4.9].
pub const MAX_PARTS: usize = 256;

/// `fold(e)`, the zigzag map [spec r01 §0.3; RFC 9639 §9.2.7.2], for
/// `|e| < 2^31`.
pub const fn fold(e: i32) -> u32 {
    ((e as u32) << 1) ^ ((e >> 31) as u32)
}

/// §10.1: the finest order `P* ≤ pmax` with `n mod 2^P* = 0` and
/// `(n >> P*) > m`.
pub fn finest_order(n: u32, m: u32, pmax: u32) -> u32 {
    let mut p = pmax;
    loop {
        if p == 0 || (n & ((1 << p) - 1) == 0 && (n >> p) > m) {
            return p;
        }
        p -= 1;
    }
}

/// The residual coding rules of a preset and stream [spec r01 §10.2, §11].
#[derive(Clone, Copy)]
pub struct Rules {
    /// `KM`: 30 if 5-bit parameters are allowed, else 14.
    pub km: u32,
    /// 5-bit parameters allowed (`bps > 16`).
    pub method1: bool,
    /// Escaped partitions allowed (level 2).
    pub escapes: bool,
}

impl Rules {
    /// Words per table row.
    pub const fn stride(&self) -> usize {
        self.km as usize + 3
    }
}

/// The table under construction for one residual.
#[derive(Clone, Copy, Default)]
pub struct Table {
    /// `P*`.
    pub pstar: u32,
    /// `Kc = min(KM, bitlen(max u))`.
    pub kc: u32,
    /// Block size `N` and predictor order `m`.
    pub n: u32,
    pub m: u32,
}

impl Table {
    /// Partition size at the finest order.
    pub const fn part_len(&self) -> u32 {
        self.n >> self.pstar
    }

    /// Zero the rows (`S(0 … Kc)`, `n`, `U`).
    pub fn clear(&self, t: &mut [u64], r: &Rules) {
        let st = r.stride();
        for i in 0..(1usize << self.pstar) {
            let row = &mut t[i * st..(i + 1) * st];
            row[..=self.kc as usize].fill(0);
            row[r.km as usize + 1] = 0;
            row[r.km as usize + 2] = 0;
        }
    }

    /// Add the residuals `res[from … to)` (block positions; `from ≥ m`).
    pub fn add(&self, t: &mut [u64], r: &Rules, res: &[i32], from: u32, to: u32) {
        let st = r.stride();
        let pl = self.part_len();
        let mut i = from;
        while i < to {
            // `pl ≥ 1` (§10.1); checked so that no division-by-zero panic links.
            let part = i.checked_div(pl).unwrap_or(0) as usize;
            let end = ((part as u32 + 1) * pl).min(to);
            let row = &mut t[part * st..(part + 1) * st];
            let mut peak = row[r.km as usize + 2];
            for &e in &res[i as usize..end as usize] {
                let u = fold(e);
                for (k, s) in row[..=self.kc as usize].iter_mut().enumerate() {
                    *s += u64::from(u >> k);
                }
                peak = peak.max(u64::from(u));
            }
            row[r.km as usize + 1] += u64::from(end - i);
            row[r.km as usize + 2] = peak;
            i = end;
        }
    }
}

/// The partition parameter and cost for one method [spec r01 §10.4].
fn part_cost(row: &[u64], r: &Rules, kc: u32, field: u32, kmax: u32) -> (u64, u8) {
    let n = row[r.km as usize + 1];
    let peak = row[r.km as usize + 2];
    let kx = kmax.min(kc);
    let mut best = u64::MAX;
    let mut bk = 0;
    for k in 0..=kx {
        let c = n * u64::from(k + 1) + row[k as usize];
        if c < best {
            best = c;
            bk = k;
        }
    }
    let rice = u64::from(field) + best;
    if r.escapes {
        let ew = if peak == 0 { 0 } else { bitlen(peak >> 1) + 1 };
        if ew <= ESCAPE_WIDTH_MAX {
            let esc = u64::from(field) + ESCAPE_WIDTH_BITS + n * u64::from(ew);
            if esc < rice {
                return (esc, ESCAPED | ew as u8);
            }
        }
    }
    (rice, bk as u8)
}

/// The order and method chosen for a residual, and its cost `Res`.
#[derive(Clone, Copy, Default)]
pub struct Choice {
    /// `Res = 2 + 4 + total` [spec r01 §10.5].
    pub res: u64,
    pub order: u32,
    /// 0: 4-bit parameters; 1: 5-bit.
    pub method: u32,
}

/// §10.5: try every order `P* … 0` and every allowed method; the smallest
/// total wins, then the smaller order, then method 0. Merges the table in
/// place, so it is spent afterwards. `parts` receives the winner's
/// per-partition parameters.
pub fn choose(tb: &Table, t: &mut [u64], r: &Rules, parts: &mut [u8; MAX_PARTS]) -> Choice {
    let st = r.stride();
    let mut best = Choice {
        res: u64::MAX,
        ..Choice::default()
    };
    let mut tmp0 = [0u8; MAX_PARTS];
    let mut tmp1 = [0u8; MAX_PARTS];
    let mut p = tb.pstar;
    loop {
        let np = 1usize << p;
        if p < tb.pstar {
            // Merge order p + 1 into order p, in place.
            for i in 0..np {
                for k in 0..=tb.kc as usize {
                    t[i * st + k] = t[2 * i * st + k] + t[(2 * i + 1) * st + k];
                }
                let n = r.km as usize + 1;
                t[i * st + n] = t[2 * i * st + n] + t[(2 * i + 1) * st + n];
                let u = n + 1;
                t[i * st + u] = t[2 * i * st + u].max(t[(2 * i + 1) * st + u]);
            }
        }
        let mut t0 = 0u64;
        let mut t1 = 0u64;
        for i in 0..np {
            let row = &t[i * st..(i + 1) * st];
            let (c0, k0) = part_cost(row, r, tb.kc, 4, K_MAX_4);
            t0 += c0;
            tmp0[i] = k0;
            if r.method1 {
                let (c1, k1) = part_cost(row, r, tb.kc, 5, K_MAX_5);
                t1 += c1;
                tmp1[i] = k1;
            }
        }
        let (total, method) = if r.method1 && t1 < t0 {
            (t1, 1)
        } else {
            (t0, 0)
        };
        let res = RESIDUAL_HEADER_BITS + total;
        // Descending orders: an equal total at a smaller order wins.
        if res <= best.res {
            best = Choice {
                res,
                order: p,
                method,
            };
            let src = if method == 1 { &tmp1 } else { &tmp0 };
            parts[..np].copy_from_slice(&src[..np]);
        }
        if p == 0 {
            break;
        }
        p -= 1;
    }
    best
}

/// `Kc` for a residual whose largest folded value is `umax` [spec r01
/// §10.3].
pub fn kc_for(umax: u32, r: &Rules) -> u32 {
    r.km.min(bitlen(u64::from(umax)))
}

/// The coded residual of `res[m … n)` with the rules `r` and `P*` from
/// `pmax`: its cost and choice [spec r01 §10]. A convenience over the
/// sliced form the encoder runs, for checking §15.4.7.
pub fn residual_cost(
    res: &[i32],
    m: u32,
    pmax: u32,
    r: &Rules,
    t: &mut [u64],
    parts: &mut [u8; MAX_PARTS],
) -> Choice {
    let n = res.len() as u32;
    let umax = res[m as usize..]
        .iter()
        .map(|&e| fold(e))
        .max()
        .unwrap_or(0);
    let tb = Table {
        pstar: finest_order(n, m, pmax),
        kc: kc_for(umax, r),
        n,
        m,
    };
    tb.clear(t, r);
    tb.add(t, r, res, m, n);
    choose(&tb, t, r, parts)
}
