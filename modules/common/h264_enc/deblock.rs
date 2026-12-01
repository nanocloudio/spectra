//! The deblocking filter (H.264 8.7) for the pictures this encoder writes:
//! frames, one reference, filterOffsetA = filterOffsetB = 0, every edge
//! filtered except picture edges [spec r02 §5.6, §10].

use super::colour::clip1;
use super::mb::Geo;
use super::tables::{ALPHA, BETA, QPC, TC0};
use super::MbState;

/// Whether an MB kind is intra (I_NxN, I_16x16, I_PCM).
#[inline]
fn intra(kind: u8) -> bool {
    super::is_intra(kind)
}

/// bS for the edge between the luma 4x4 blocks at raster positions `rp`
/// of MB `p` and `rq` of MB `q` (8.7.2.1, frame MBs, no mixed edges). The
/// vectors compared are those of the partitions containing the two blocks
/// [spec r02 §10].
fn strength(p: &MbState, rp: usize, q: &MbState, rq: usize, mb_edge: bool) -> u8 {
    if intra(p.kind) || intra(q.kind) {
        return if mb_edge { 4 } else { 3 };
    }
    if p.nz[rb(rp)] != 0 || q.nz[rb(rq)] != 0 {
        return 2;
    }
    // One reference picture and one vector per partition: only the vectors
    // differ.
    let quad = |r: usize| (r / 8) * 2 + (r % 4) / 2;
    let (vp, vq) = (p.mv[quad(rp)], q.mv[quad(rq)]);
    let dx = (vp[0] as i32 - vq[0] as i32).abs();
    let dy = (vp[1] as i32 - vq[1] as i32).abs();
    if dx >= 4 || dy >= 4 {
        1
    } else {
        0
    }
}

/// Filter one line of samples across an edge (8.7.2.3, 8.7.2.4). `s` is
/// the plane, `at` the index of q0, `step` the distance between samples
/// across the edge.
#[allow(
    clippy::too_many_arguments,
    reason = "the filter's own inputs, by name"
)]
#[inline]
fn filter_line(
    s: &mut [u8],
    at: usize,
    step: usize,
    bs: u8,
    alpha: i32,
    beta: i32,
    tc0: i32,
    chroma: bool,
) {
    let p0 = s[at - step] as i32;
    let q0 = s[at] as i32;
    let p1 = s[at - 2 * step] as i32;
    let q1 = s[at + step] as i32;
    if !((p0 - q0).abs() < alpha && (p1 - p0).abs() < beta && (q1 - q0).abs() < beta) {
        return;
    }
    if chroma {
        if bs < 4 {
            let tc = tc0 + 1;
            let d = ((((q0 - p0) << 2) + (p1 - q1) + 4) >> 3).max(-tc).min(tc);
            s[at - step] = clip1(p0 + d);
            s[at] = clip1(q0 - d);
        } else {
            s[at - step] = ((2 * p1 + p0 + q1 + 2) >> 2) as u8;
            s[at] = ((2 * q1 + q0 + p1 + 2) >> 2) as u8;
        }
        return;
    }
    let p2 = s[at - 3 * step] as i32;
    let q2 = s[at + 2 * step] as i32;
    let ap = (p2 - p0).abs();
    let aq = (q2 - q0).abs();
    if bs < 4 {
        let tc = tc0 + (ap < beta) as i32 + (aq < beta) as i32;
        let d = ((((q0 - p0) << 2) + (p1 - q1) + 4) >> 3).max(-tc).min(tc);
        s[at - step] = clip1(p0 + d);
        s[at] = clip1(q0 - d);
        if ap < beta {
            let dp = ((p2 + ((p0 + q0 + 1) >> 1) - (p1 << 1)) >> 1)
                .max(-tc0)
                .min(tc0);
            s[at - 2 * step] = (p1 + dp) as u8;
        }
        if aq < beta {
            let dq = ((q2 + ((p0 + q0 + 1) >> 1) - (q1 << 1)) >> 1)
                .max(-tc0)
                .min(tc0);
            s[at + step] = (q1 + dq) as u8;
        }
    } else {
        let strong = (p0 - q0).abs() < ((alpha >> 2) + 2);
        if ap < beta && strong {
            let p3 = s[at - 4 * step] as i32;
            s[at - step] = ((p2 + 2 * p1 + 2 * p0 + 2 * q0 + q1 + 4) >> 3) as u8;
            s[at - 2 * step] = ((p2 + p1 + p0 + q0 + 2) >> 2) as u8;
            s[at - 3 * step] = ((2 * p3 + 3 * p2 + p1 + p0 + q0 + 4) >> 3) as u8;
        } else {
            s[at - step] = ((2 * p1 + p0 + q1 + 2) >> 2) as u8;
        }
        if aq < beta && strong {
            let q3 = s[at + 3 * step] as i32;
            s[at] = ((p1 + 2 * p0 + 2 * q0 + 2 * q1 + q2 + 4) >> 3) as u8;
            s[at + step] = ((p0 + q0 + q1 + q2 + 2) >> 2) as u8;
            s[at + 2 * step] = ((2 * q3 + 3 * q2 + q1 + q0 + p0 + 4) >> 3) as u8;
        } else {
            s[at] = ((2 * q1 + q0 + p1 + 2) >> 2) as u8;
        }
    }
}

/// Deblock MB `(mx, my)` in place (8.7, in MB address order).
/// `pic` is a picture slot: luma `wc × hc`, then Cb, then Cr.
#[allow(
    clippy::needless_range_loop,
    reason = "edge and line indices are geometry, not just positions in `bs`"
)]
pub fn deblock_mb(mbs: &[MbState], g: &Geo, mx: usize, my: usize, pic: &mut [u8]) {
    let (mbw, wc) = (g.mbw, g.wc);
    let cur = &mbs[my * mbw + mx];
    // bS[dir][edge][k]: dir 0 vertical edges (x = 4·edge), 1 horizontal.
    let mut bs = [[[0u8; 4]; 4]; 2];
    for edge in 0..4 {
        for k in 0..4 {
            // Vertical edge at x = 4·edge, rows 4k..4k+4.
            let q = &cur;
            let bq = 4 * k + edge; // raster 4x4 index
            if edge == 0 {
                if mx > 0 {
                    let p = &mbs[my * mbw + mx - 1];
                    bs[0][0][k] = strength(p, 4 * k + 3, q, bq, true);
                }
            } else {
                bs[0][edge][k] = strength(q, bq - 1, q, bq, false);
            }
            // Horizontal edge at y = 4·edge, columns 4k..4k+4.
            let bq = 4 * edge + k;
            if edge == 0 {
                if my > 0 {
                    let p = &mbs[(my - 1) * mbw + mx];
                    bs[1][0][k] = strength(p, 12 + k, q, bq, true);
                }
            } else {
                bs[1][edge][k] = strength(q, bq - 4, q, bq, false);
            }
        }
    }
    let qp_of = |m: &MbState| m.qp as i32;
    let left = if mx > 0 {
        Some(&mbs[my * mbw + mx - 1])
    } else {
        None
    };
    let top = if my > 0 {
        Some(&mbs[(my - 1) * mbw + mx])
    } else {
        None
    };
    let x0 = 16 * mx;
    let y0 = 16 * my;
    // Luma.
    for dir in 0..2 {
        for edge in 0..4 {
            let pmb = if edge > 0 {
                Some(cur)
            } else if dir == 0 {
                left
            } else {
                top
            };
            let Some(pmb) = pmb else { continue };
            let qav = (qp_of(pmb) + qp_of(cur) + 1) >> 1;
            let alpha = ALPHA[qav as usize] as i32;
            let beta = BETA[qav as usize] as i32;
            for i in 0..16 {
                let b = bs[dir][edge][i >> 2];
                if b == 0 {
                    continue;
                }
                let tc0 = if b < 4 {
                    TC0[qav as usize][b as usize - 1] as i32
                } else {
                    0
                };
                let (at, step) = if dir == 0 {
                    ((y0 + i) * wc + x0 + 4 * edge, 1)
                } else {
                    ((y0 + 4 * edge) * wc + x0 + i, wc)
                };
                filter_line(pic, at, step, b, alpha, beta, tc0, false);
            }
        }
    }
    // Chroma: edges at chroma 0 and 4 (luma edges 0 and 2).
    let cw = wc / 2;
    let (cx0, cy0) = (8 * mx, 8 * my);
    for base in [g.ysz(), g.ysz() + g.csz()] {
        for dir in 0..2 {
            for ce in 0..2 {
                let edge = 2 * ce;
                let pmb = if edge > 0 {
                    Some(cur)
                } else if dir == 0 {
                    left
                } else {
                    top
                };
                let Some(pmb) = pmb else { continue };
                let qav =
                    (QPC[qp_of(pmb) as usize] as i32 + QPC[qp_of(cur) as usize] as i32 + 1) >> 1;
                let alpha = ALPHA[qav as usize] as i32;
                let beta = BETA[qav as usize] as i32;
                for i in 0..8 {
                    // Chroma sample i lies beside luma sample 2i.
                    let b = bs[dir][edge][i >> 1];
                    if b == 0 {
                        continue;
                    }
                    let tc0 = if b < 4 {
                        TC0[qav as usize][b as usize - 1] as i32
                    } else {
                        0
                    };
                    let (at, step) = if dir == 0 {
                        (base + (cy0 + i) * cw + cx0 + 4 * ce, 1)
                    } else {
                        (base + (cy0 + 4 * ce) * cw + cx0 + i, cw)
                    };
                    filter_line(pic, at, step, b, alpha, beta, tc0, true);
                }
            }
        }
    }
}

/// luma4x4BlkIdx of raster 4x4 position `r`.
#[inline]
fn rb(r: usize) -> usize {
    super::tables::BLK_OF_RASTER[r]
}
