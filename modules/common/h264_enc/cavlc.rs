//! residual_block_cavlc (H.264 7.3.5.3.2, 9.2) [spec r01 §9.3].

use super::bits::BitWriter;
use super::tables::{COEFF_TOKEN, RUN_BEFORE, TOTAL_ZEROS, TOTAL_ZEROS_CDC};

#[inline]
fn put_code(w: &mut BitWriter<'_>, packed: u32) {
    w.put(packed & 0xFFFF, packed >> 16);
}

/// The coeff_token table class for `nc` (Table 9-5); `nc = -1` is chroma
/// DC.
#[inline]
fn class(nc: i32) -> usize {
    if nc < 0 {
        4
    } else if nc < 2 {
        0
    } else if nc < 4 {
        1
    } else if nc < 8 {
        2
    } else {
        3
    }
}

/// Write one block. `levels[..max]` are its coefficients in scan order
/// (for an AC block, scan positions 1–15 as indices 0–14). Returns
/// TotalCoeff.
pub fn write_block(w: &mut BitWriter<'_>, levels: &[i32], max: usize, nc: i32) -> u8 {
    let mut nz = [0usize; 16];
    let mut tc = 0usize;
    for (k, &v) in levels[..max].iter().enumerate() {
        if v != 0 {
            nz[tc] = k;
            tc += 1;
        }
    }
    let mut t1 = 0usize;
    let mut i = tc;
    while i > 0 && t1 < 3 {
        i -= 1;
        if levels[nz[i]].abs() == 1 {
            t1 += 1;
        } else {
            break;
        }
    }
    put_code(w, COEFF_TOKEN[class(nc)][tc][t1]);
    if tc == 0 {
        return 0;
    }
    // Levels, highest frequency first (9.2.2).
    let mut sl: u32 = if tc > 10 && t1 < 3 { 1 } else { 0 };
    for idx in 0..tc {
        let v = levels[nz[tc - 1 - idx]];
        if idx < t1 {
            w.put((v < 0) as u32, 1);
            continue;
        }
        let mut code = if v > 0 {
            (2 * v - 2) as u32
        } else {
            (-2 * v - 1) as u32
        };
        if idx == t1 && t1 < 3 {
            code -= 2;
        }
        if sl == 0 {
            if code < 14 {
                w.put(1, code + 1);
            } else if code < 30 {
                w.put(1, 15);
                w.put(code - 14, 4);
            } else {
                w.put(1, 16);
                w.put(code - 30, 12);
            }
        } else if code < (15 << sl) {
            w.put(1, (code >> sl) + 1);
            w.put(code & ((1 << sl) - 1), sl);
        } else {
            w.put(1, 16);
            w.put(code - (15 << sl), 12);
        }
        if sl == 0 {
            sl = 1;
        }
        if v.unsigned_abs() > (3 << (sl - 1)) && sl < 6 {
            sl += 1;
        }
    }
    let last = nz[tc - 1];
    let total_zeros = last + 1 - tc;
    if tc < max {
        if max == 4 {
            put_code(w, TOTAL_ZEROS_CDC[tc - 1][total_zeros]);
        } else {
            put_code(w, TOTAL_ZEROS[tc - 1][total_zeros]);
        }
    }
    let mut zeros_left = total_zeros;
    let mut k = tc - 1;
    while k > 0 && zeros_left > 0 {
        let run = nz[k] - nz[k - 1] - 1;
        let row = if zeros_left > 6 { 6 } else { zeros_left - 1 };
        put_code(w, RUN_BEFORE[row][run]);
        zeros_left -= run;
        k -= 1;
    }
    tc as u8
}
