//! Exact integer rescaling of media timestamps, shared by `codec` and
//! `media_demux`. The 32-bit PIC targets have no 64-bit divide instruction and
//! cannot link the runtime's helper, so division here is shift-and-subtract.

/// `floor(n · mul / div)`, exact over the whole `i64` range of `n` that does
/// not overflow the result (D7). Timestamps are rescaled with it rather than
/// through a truncated fixed-point ratio, which drifts. It divides by
/// shift-and-subtract, so no 64-bit division helper is linked on the 32-bit
/// PIC targets, and `NonZeroU32` leaves no divide-by-zero path.
pub fn mul_div_floor(n: i64, mul: u32, div: core::num::NonZeroU32) -> i64 {
    let d = div.get();
    let mag = n.unsigned_abs();
    // |n| = q·d + r, so |n|·mul/d = q·mul + r·mul/d, and r·mul < 2^64.
    let (q, r) = div_rem_u64(mag, d);
    let (q2, r2) = div_rem_u64(u64::from(r) * u64::from(mul), d);
    let m = q.wrapping_mul(u64::from(mul)).wrapping_add(q2) as i64;
    if n >= 0 {
        m
    } else if r2 == 0 {
        -m
    } else {
        // floor of a negative quotient with a remainder rounds away from 0.
        -m - 1
    }
}

/// `(n / d, n % d)` by restoring long division, one bit at a time with
/// constant shifts only.
fn div_rem_u64(mut n: u64, d: u32) -> (u64, u32) {
    let d = u64::from(d);
    let (mut q, mut r) = (0u64, 0u64);
    let mut i = 0;
    while i < 64 {
        r = (r << 1) | (n >> 63);
        n <<= 1;
        q <<= 1;
        if r >= d {
            r -= d;
            q |= 1;
        }
        i += 1;
    }
    (q, r as u32)
}
