//! Constant tables of the `hevc_enc` core, each with its citation.
//!
//! Normative tables (H.265's) are restated by the released specification
//! r02 with their clause numbers "as recalled" (spec r03 §0.2); release
//! condition C-1 keeps the goldens built on them provisional until they are
//! checked against an edition of H.265 itself.

/// One level of Table 5-1 [spec r03 §5.2.1] (H.265 Tables A.8, A.9, Main
/// tier; `max_cpb` and `max_br` in units of 1000 bits and 1000 bit/s,
/// before the 1100 NAL factor).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Level {
    pub idc: u8,
    pub max_luma_ps: u32,
    pub max_cpb: u32,
    pub max_luma_sr: u32,
    pub max_br: u32,
    pub min_cr: u32,
    /// MaxSliceSegmentsPerPicture [spec r03 §6.2] (Table A.8 as recalled,
    /// provisional, C-1).
    pub max_slices: u32,
}

const fn lv(
    idc: u8,
    max_luma_ps: u32,
    max_cpb: u32,
    max_luma_sr: u32,
    max_br: u32,
    min_cr: u32,
    max_slices: u32,
) -> Level {
    Level {
        idc,
        max_luma_ps,
        max_cpb,
        max_luma_sr,
        max_br,
        min_cr,
        max_slices,
    }
}

/// Table 5-1 [spec r03 §5.2.1], in table order (provisional, C-1).
pub const LEVELS: [Level; 13] = [
    lv(30, 36_864, 350, 552_960, 128, 2, 16),
    lv(60, 122_880, 1_500, 3_686_400, 1_500, 2, 16),
    lv(63, 245_760, 3_000, 7_372_800, 3_000, 2, 20),
    lv(90, 552_960, 6_000, 16_588_800, 6_000, 2, 30),
    lv(93, 983_040, 10_000, 33_177_600, 10_000, 2, 40),
    lv(120, 2_228_224, 12_000, 66_846_720, 12_000, 4, 75),
    lv(123, 2_228_224, 20_000, 133_693_440, 20_000, 4, 75),
    lv(150, 8_912_896, 25_000, 267_386_880, 25_000, 6, 200),
    lv(153, 8_912_896, 40_000, 534_773_760, 40_000, 8, 200),
    lv(156, 8_912_896, 60_000, 1_069_547_520, 60_000, 8, 200),
    lv(180, 35_651_584, 60_000, 1_069_547_520, 60_000, 8, 600),
    lv(183, 35_651_584, 120_000, 2_139_095_040, 120_000, 8, 600),
    lv(186, 35_651_584, 240_000, 4_278_190_080, 240_000, 6, 600),
];

/// `CpbBrNalFactor` for Main [spec r03 §5.2.1 item 5] (provisional, C-1).
pub const CPB_BR_NAL_FACTOR: u64 = 1100;

/// Q16 RGB → YCbCr coefficients, Table 3-1 [spec r03 §3.4]:
/// `[yr, yg, yb, yoff, cbr, cbg, cbb, crr, crg, crb]`, indexed
/// `[matrix][range]` with matrix 0 = bt601, 1 = bt709 and range 0 =
/// limited, 1 = full.
pub const COLOUR: [[[i32; 10]; 2]; 2] = [
    [
        [
            16829, 33039, 6416, 16, -9714, -19070, 28784, 28784, -24103, -4681,
        ],
        [
            19595, 38470, 7471, 0, -11058, -21710, 32768, 32768, -27439, -5329,
        ],
    ],
    [
        [
            11966, 40254, 4064, 16, -6596, -22188, 28784, 28784, -26145, -2639,
        ],
        [
            13933, 46871, 4732, 0, -7509, -25259, 32768, 32768, -29763, -3005,
        ],
    ],
];

/// `LAMBDA[QP]`, the SATD-scale multiplier [spec r03 §9.1, D-25].
pub const LAMBDA: [u32; 52] = [
    4, 4, 5, 5, 6, 7, 7, 8, 9, 10, 12, 13, 15, 17, 19, 21, 23, 26, 30, 33, 37, 42, 47, 53, 59, 66,
    74, 83, 94, 105, 118, 132, 149, 167, 187, 210, 236, 265, 297, 334, 375, 421, 472, 530, 595,
    668, 749, 841, 944, 1060, 1189, 1335,
];

/// `LAMBDA2[QP]`, the SSE-scale multiplier on half bits [spec r03 §9.1,
/// D-25].
pub const LAMBDA2: [u32; 52] = [
    7, 9, 11, 14, 17, 22, 27, 34, 43, 54, 69, 86, 109, 137, 173, 218, 274, 345, 435, 548, 691, 870,
    1097, 1382, 1741, 2193, 2763, 3482, 4387, 5527, 6963, 8773, 11053, 13926, 17546, 22107, 27853,
    35092, 44214, 55706, 70185, 88427, 111411, 140369, 176854, 222822, 280739, 353709, 445645,
    561477, 707417, 891290,
];

/// `QPC(q)`, the chroma QP of Table 8-10 for `ChromaArrayType = 1`
/// [spec r03 §7.8].
pub const QPC: [u8; 52] = [
    0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25,
    26, 27, 28, 29, 29, 30, 31, 32, 33, 33, 34, 34, 35, 35, 36, 36, 37, 37, 38, 39, 40, 41, 42, 43,
    44, 45,
];

/// `levelScale` [spec r03 §7.8] (H.265 8.6.3).
pub const LEVEL_SCALE: [i32; 6] = [40, 45, 51, 57, 64, 72];

/// The quantiser's `QS` [spec r03 §9.8, D-33].
pub const QS: [i32; 6] = [26214, 23302, 20560, 18396, 16384, 14564];

/// `M[1..32]` of the DCT generator [spec r03 §7.9]; index 0 unused.
pub const DCT_M: [i32; 33] = [
    0, 90, 90, 90, 89, 88, 87, 85, 83, 82, 80, 78, 75, 73, 70, 67, 64, 61, 57, 54, 50, 46, 43, 38,
    36, 31, 25, 22, 18, 13, 9, 4, 0,
];

/// The 4×4 DST of intra luma [spec r03 §7.9].
pub const DST4: [[i32; 4]; 4] = [
    [29, 55, 74, 84],
    [74, 74, 0, -74],
    [84, -29, -74, 55],
    [55, -84, 74, -29],
];

/// `intraPredAngle` (H.265 Table 8-4) by mode [spec r03 §7.7, Table 7-1];
/// modes 0 and 1 unused.
pub const ANGLE: [i32; 35] = [
    0, 0, 32, 26, 21, 17, 13, 9, 5, 2, 0, -2, -5, -9, -13, -17, -21, -26, -32, -26, -21, -17, -13,
    -9, -5, -2, 0, 2, 5, 9, 13, 17, 21, 26, 32,
];

/// `invAngle` (H.265 Table 8-5) by mode [spec r03 §7.7, Table 7-1]; 0
/// where the table has no entry.
pub const INV_ANGLE: [i32; 35] = [
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, -4096, -1638, -910, -630, -482, -390, -315, -256, -315, -390,
    -482, -630, -910, -1638, -4096, 0, 0, 0, 0, 0, 0, 0, 0, 0,
];

/// `β′` by `Q` (H.265 Table 8-12) [spec r03 §7.11].
pub const BETA: [u8; 52] = [
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18,
    20, 22, 24, 26, 28, 30, 32, 34, 36, 38, 40, 42, 44, 46, 48, 50, 52, 54, 56, 58, 60, 62, 64,
];

/// `tC′` by `Q` (H.265 Table 8-12) [spec r03 §7.11].
pub const TC: [u8; 54] = [
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 1, 1, 1, 1, 1, 2, 2, 2, 2, 3,
    3, 3, 3, 4, 4, 4, 5, 5, 6, 6, 7, 8, 9, 10, 11, 13, 14, 16, 18, 20, 22, 24,
];

/// The `cbr` controller's QP step by fullness eighth [spec r03 §10.2.4,
/// D-42].
pub const RC_DELTA: [i32; 9] = [3, 2, 1, 1, 0, -1, -1, -2, -2];

/// `rangeTabLPS[s][q]` (H.265 Table 9-52 as recalled) [spec r03 §8.1,
/// Table 8-1].
pub const RLPS: [[u8; 4]; 64] = [
    [128, 176, 208, 240],
    [128, 167, 197, 227],
    [128, 158, 187, 216],
    [123, 150, 178, 205],
    [116, 142, 169, 195],
    [111, 135, 160, 185],
    [105, 128, 152, 175],
    [100, 122, 144, 166],
    [95, 116, 137, 158],
    [90, 110, 130, 150],
    [85, 104, 123, 142],
    [81, 99, 117, 135],
    [77, 94, 111, 128],
    [73, 89, 105, 122],
    [69, 85, 100, 116],
    [66, 80, 95, 110],
    [62, 76, 90, 104],
    [59, 72, 86, 99],
    [56, 69, 81, 94],
    [53, 65, 77, 89],
    [51, 62, 73, 85],
    [48, 59, 69, 80],
    [46, 56, 66, 76],
    [43, 53, 63, 72],
    [41, 50, 59, 69],
    [39, 48, 56, 65],
    [37, 45, 54, 62],
    [35, 43, 51, 59],
    [33, 41, 48, 56],
    [32, 39, 46, 53],
    [30, 37, 43, 50],
    [29, 35, 41, 48],
    [27, 33, 39, 45],
    [26, 31, 37, 43],
    [24, 30, 35, 41],
    [23, 28, 33, 39],
    [22, 27, 32, 37],
    [21, 26, 30, 35],
    [20, 24, 29, 33],
    [19, 23, 27, 31],
    [18, 22, 26, 30],
    [17, 21, 25, 28],
    [16, 20, 23, 27],
    [15, 19, 22, 25],
    [14, 18, 21, 24],
    [14, 17, 20, 23],
    [13, 16, 19, 22],
    [12, 15, 18, 21],
    [12, 14, 17, 20],
    [11, 14, 16, 19],
    [11, 13, 15, 18],
    [10, 12, 15, 17],
    [10, 12, 14, 16],
    [9, 11, 13, 15],
    [9, 11, 12, 14],
    [8, 10, 12, 14],
    [8, 9, 11, 13],
    [7, 9, 11, 12],
    [7, 9, 10, 12],
    [7, 8, 10, 11],
    [6, 8, 9, 11],
    [6, 7, 9, 10],
    [6, 7, 8, 9],
    [2, 2, 2, 2],
];

/// `transIdxLps[s]` (H.265 Table 9-53 as recalled) [spec r03 §8.1,
/// Table 8-2].
pub const TLPS: [u8; 64] = [
    0, 0, 1, 2, 2, 4, 4, 5, 6, 7, 8, 9, 9, 11, 11, 12, 13, 13, 15, 15, 16, 16, 18, 18, 19, 19, 21,
    21, 22, 22, 23, 24, 24, 25, 26, 26, 27, 27, 28, 29, 29, 30, 30, 30, 31, 32, 32, 33, 33, 33, 34,
    34, 35, 35, 35, 36, 36, 36, 37, 37, 37, 38, 38, 63,
];

// ── context layout: one flat array, offsets by syntax element ───────────

/// `sao_merge_left_flag` / `sao_merge_up_flag` (one shared context).
pub const CTX_SAO_MERGE: usize = 0;
/// First bin of `sao_type_idx_luma` / `_chroma` (one shared context).
pub const CTX_SAO_TYPE: usize = 1;
/// `split_cu_flag`, ctxInc 0…2.
pub const CTX_SPLIT: usize = 2;
pub const CTX_PART_MODE: usize = 5;
pub const CTX_PREV_INTRA: usize = 6;
pub const CTX_CHROMA_MODE: usize = 7;
/// `cbf_luma`, ctxInc 0…1.
pub const CTX_CBF_LUMA: usize = 8;
/// `cbf_cb` / `cbf_cr` (one shared set), ctxInc 0…3.
pub const CTX_CBF_CHROMA: usize = 10;
/// `last_sig_coeff_x_prefix`, ctxInc 0…17.
pub const CTX_LAST_X: usize = 14;
/// `last_sig_coeff_y_prefix`, ctxInc 0…17.
pub const CTX_LAST_Y: usize = 32;
/// `coded_sub_block_flag`, ctxInc 0…3.
pub const CTX_CSBF: usize = 50;
/// `sig_coeff_flag`, ctxInc 0…41.
pub const CTX_SIG: usize = 54;
/// `coeff_abs_level_greater1_flag`, ctxInc 0…23.
pub const CTX_GT1: usize = 96;
/// `coeff_abs_level_greater2_flag`, ctxInc 0…5.
pub const CTX_GT2: usize = 120;
/// `cu_skip_flag`, ctxInc 0…2 (P slices) [spec r03 §8.5.1].
pub const CTX_CU_SKIP: usize = 126;
/// `pred_mode_flag` [spec r03 §8.5.1].
pub const CTX_PRED_MODE: usize = 129;
/// `rqt_root_cbf` [spec r03 §8.5.1].
pub const CTX_RQT_ROOT: usize = 130;
/// `merge_flag` [spec r03 §8.5.1].
pub const CTX_MERGE_FLAG: usize = 131;
/// First bin of `merge_idx` [spec r03 §8.5.3].
pub const CTX_MERGE_IDX: usize = 132;
/// `mvp_l0_flag` [spec r03 §8.5.1].
pub const CTX_MVP: usize = 133;
/// `abs_mvd_greater0_flag` [spec r03 §8.5.2].
pub const CTX_MVD_G0: usize = 134;
/// `abs_mvd_greater1_flag` [spec r03 §8.5.2].
pub const CTX_MVD_G1: usize = 135;
/// Contexts in all.
pub const NUM_CTX: usize = 136;

/// `initValue` for initType 0 (I slices) of every context, in the layout
/// above [spec r03 §8.2, Table 8-3] (H.265 Tables 9-5 to 9-37 as recalled,
/// edition-dependent numbers). The P-only contexts (`cu_skip_flag` …
/// `abs_mvd_greater1_flag`) are never coded in an I slice; they hold 154.
pub const INIT_VALUES: [u8; NUM_CTX] = [
    // sao_merge, sao_type
    153, 200, //
    // split_cu_flag
    139, 141, 157, //
    // part_mode, prev_intra_luma_pred_flag, intra_chroma_pred_mode
    184, 184, 63, //
    // cbf_luma
    111, 141, //
    // cbf_cb / cbf_cr
    94, 138, 182, 154, //
    // last_sig_coeff_x_prefix
    110, 110, 124, 125, 140, 153, 125, 127, 140, 109, 111, 143, 127, 111, 79, 108, 123, 63, //
    // last_sig_coeff_y_prefix
    110, 110, 124, 125, 140, 153, 125, 127, 140, 109, 111, 143, 127, 111, 79, 108, 123, 63, //
    // coded_sub_block_flag
    91, 171, 134, 141, //
    // sig_coeff_flag
    111, 111, 125, 110, 110, 94, 124, 108, 124, 107, 125, 141, 179, 153, 125, 107, 125, 141, 179,
    153, 125, 107, 125, 141, 179, 153, 125, 140, 139, 182, 182, 152, 136, 152, 136, 153, 136, 139,
    111, 136, 139, 111, //
    // coeff_abs_level_greater1_flag
    140, 92, 137, 138, 140, 152, 138, 139, 153, 74, 149, 92, 139, 107, 122, 152, 140, 179, 166, 182,
    140, 227, 122, 197, //
    // coeff_abs_level_greater2_flag
    138, 153, 136, 167, 152, 152, //
    // P-only contexts (unused in I slices)
    154, 154, 154, 154, 154, 154, 154, 154, 154, 154,
];

/// `initValue` for initType 1 (P slices) [spec r03 §8.5, Table 8-4] (as
/// recalled, edition-dependent table numbers; every value exercised by the
/// P vectors).
pub const INIT_VALUES_P: [u8; NUM_CTX] = [
    // sao_merge, sao_type
    153, 185, //
    // split_cu_flag
    107, 139, 126, //
    // part_mode, prev_intra_luma_pred_flag, intra_chroma_pred_mode
    154, 154, 152, //
    // cbf_luma
    153, 111, //
    // cbf_cb / cbf_cr
    149, 107, 167, 154, //
    // last_sig_coeff_x_prefix
    125, 110, 94, 110, 95, 79, 125, 111, 110, 78, 110, 111, 111, 95, 94, 108, 123, 108, //
    // last_sig_coeff_y_prefix
    125, 110, 94, 110, 95, 79, 125, 111, 110, 78, 110, 111, 111, 95, 94, 108, 123, 108, //
    // coded_sub_block_flag
    121, 140, 61, 154, //
    // sig_coeff_flag
    155, 154, 139, 153, 139, 123, 123, 63, 153, 166, 183, 140, 136, 153, 154, 166, 183, 140, 136,
    153, 154, 166, 183, 140, 136, 153, 154, 170, 153, 123, 123, 107, 121, 107, 121, 167, 151, 183,
    140, 151, 183, 140, //
    // coeff_abs_level_greater1_flag
    154, 196, 196, 167, 154, 152, 167, 182, 182, 134, 149, 136, 153, 121, 136, 137, 169, 194, 166,
    167, 154, 167, 137, 182, //
    // coeff_abs_level_greater2_flag
    107, 167, 91, 122, 107, 167, //
    // cu_skip_flag ×3, pred_mode_flag, rqt_root_cbf, merge_flag, merge_idx,
    // mvp_l0_flag, abs_mvd_greater0_flag, abs_mvd_greater1_flag
    197, 185, 201, 149, 79, 110, 122, 168, 140, 198,
];

/// Luma interpolation taps for offsets −3 … +4 by quarter-sample fraction
/// [spec r03 §7.13.5] (H.265 8.5.3.3.3.1); row 0 unused.
pub const FL: [[i32; 8]; 4] = [
    [0, 0, 0, 64, 0, 0, 0, 0],
    [-1, 4, -10, 58, 17, -5, 1, 0],
    [-1, 4, -11, 40, 40, -11, 4, -1],
    [0, 1, -5, 17, 58, -10, 4, -1],
];

/// Chroma interpolation taps for offsets −1 … +2 by eighth-sample fraction
/// [spec r03 §7.13.6] (H.265 8.5.3.3.3.2); row 0 unused.
pub const FC: [[i32; 4]; 8] = [
    [0, 64, 0, 0],
    [-2, 58, 10, -2],
    [-4, 54, 16, -2],
    [-6, 46, 28, -4],
    [-4, 36, 36, -4],
    [-4, 28, 46, -6],
    [-2, 16, 54, -4],
    [-2, 10, 58, -2],
];

/// `sigCtx` of a 4×4 TB by `4·yC + xC` [spec r03 §8.4.4].
pub const SIG_MAP_4X4: [u8; 16] = [0, 1, 4, 5, 2, 3, 4, 5, 6, 6, 8, 8, 7, 7, 8, 8];

/// Z-scan rank of the 4×4 unit `(xi, yi)` inside a 32×32 CTB, indexed
/// `yi·8 + xi` [spec r03 §7.1].
pub const ZSCAN: [u8; 64] = {
    let mut t = [0u8; 64];
    let mut yi = 0;
    while yi < 8 {
        let mut xi = 0;
        while xi < 8 {
            let mut z = 0;
            let mut b = 0;
            while b < 3 {
                z |= ((xi >> b) & 1) << (2 * b);
                z |= ((yi >> b) & 1) << (2 * b + 1);
                b += 1;
            }
            t[yi * 8 + xi] = z as u8;
            xi += 1;
        }
        yi += 1;
    }
    t
};
